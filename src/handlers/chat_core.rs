//! Core chat orchestration shared across `/v1/chat/completions`, `/v1/messages`,
//! `/v1/responses` and `/v1beta/models/*`
//! (reference: `open-sse/handlers/chatCore.js`,
//! `open-sse/handlers/chatCore/{streamingHandler,nonStreamingHandler}.js`,
//! `open-sse/utils/toolDeduper.js`).

use crate::db::usage::UsageEntry;
use crate::error::{
    error_response, format_provider_error, json_response, upstream_response_headers,
};
use crate::executor::{
    get_target_format, is_antigravity_prompt_rejection, move_system_instruction_to_contents,
    parse_upstream_error_for_provider, parse_upstream_error_text,
    persist_refreshed_credentials_to_db, refresh_with_retry, resolve_transport, DefaultExecutor,
    ExecuteRequest, ExecutorError, RefreshedCredentials, ANTIGRAVITY_PROMPT_REJECTED_MESSAGE,
};
use crate::formats::{detect_format, needs_translation, Format};
use crate::handlers::bypass::handle_bypass_request;
use crate::handlers::non_stream::translate_non_streaming_response;
use crate::handlers::sse_to_json::parse_sse_to_openai_response;
use crate::registry;
use crate::routing::credentials::clear_account_error;
use crate::state::AppState;
use crate::stream::pipe::{pipe_eventstream_response, pipe_sse_response};
use crate::stream::transform::{SseTransformer, StreamMode, StreamTransformConfig};
use crate::telemetry::{write_translator_stage_log, LiveRequestLog};
use crate::translator::concerns::client::{detect_client_tool, is_native_passthrough};
use crate::translator::concerns::modality::strip_unsupported_modalities;
use crate::translator::concerns::prefetch::prefetch_remote_images;
use crate::translator::concerns::thinking::{apply_thinking, strip_thinking_suffix};
use crate::translator::concerns::tool_call::{
    default_claude_tool_type, should_default_claude_tool_type,
};
use crate::translator::concerns::web_tools::unwrap_cline_envelope;
use crate::translator::formats::claude::{
    anchor_claude_cache, build_thinking_recovery_body, decloak_tool_names,
    normalize_claude_passthrough, remember_claude_signatures, store_claude_thinking,
};
use crate::translator::formats::session::capture_session_id;
use crate::translator::{translate_request, RequestCtx, TranslateError, TranslateRequestArgs};
use crate::types::{Credentials, RawHeaders};
use crate::usage::{add_buffer_to_usage, extract_usage_from_response, filter_usage_for_format};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use indexmap::{IndexMap, IndexSet};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// Outcome of [`handle_chat_core`].
pub enum ChatCoreResult {
    /// Successful HTTP 2xx response (streaming SSE or JSON).
    Success(Response),
    /// Non-2xx or transport error, with metadata for account/combo fallback.
    Error {
        status: u16,
        error: String,
        resets_at_ms: Option<i64>,
        headers: HeaderMap,
        response: Response,
    },
}

/// Inputs to [`handle_chat_core`].
pub struct ChatCoreArgs {
    pub body: Value,
    pub provider: String,
    pub model: String,
    pub credentials: Credentials,
    pub raw_headers: RawHeaders,
    pub endpoint: String,
    pub user_agent: String,
    pub api_key: Option<String>,
    pub cc_filter_naming: bool,
    pub source_format_override: Option<Format>,
    pub provider_thinking: Option<Value>,
    pub provider_overrides: Option<Map<String, Value>>,
    pub enable_observability: bool,
    pub settings: crate::db::Settings,
    pub x_token_saver_off: bool,
}

/// Remove translator-internal continuity fields before dispatching upstream.
pub fn strip_continuity_fields(body: &mut Value) {
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            if let Some(obj) = msg.as_object_mut() {
                obj.remove("encrypted_content");
                obj.remove("reasoning_encrypted_content");
            }
        }
    }
}

/// Tool normalization before dispatch (`dedupeTools` in `open-sse/utils/toolDeduper.js`).
pub fn dedupe_tools(body: &mut Value, client_tool: Option<&str>, model: &str) {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return;
    };
    if tools.is_empty() {
        return;
    }

    let get_name = |t: &Value| -> String {
        t.get("name")
            .or_else(|| t.get("function").and_then(|f| f.get("name")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };

    let names: Vec<String> = tools.iter().map(get_name).collect();
    let mut to_strip: HashSet<String> = HashSet::new();
    let mut to_drop: HashSet<usize> = HashSet::new();

    if client_tool == Some("claude") {
        let has_exa = names
            .iter()
            .any(|n| n == "mcp__exa__web_search_exa" || n == "mcp__exa__web_fetch_exa");
        let has_tavily = names
            .iter()
            .any(|n| n == "mcp__tavily__tavily_search" || n == "mcp__tavily__tavily_extract");
        if has_exa || has_tavily {
            for n in &names {
                if n == "WebSearch" || n == "WebFetch" || n == "mcp__workspace__web_fetch" {
                    to_strip.insert(n.clone());
                }
            }
        }
        if names.iter().any(|n| n.starts_with("mcp__browsermcp__")) {
            for n in &names {
                if n.starts_with("mcp__Claude_in_Chrome__") {
                    to_strip.insert(n.clone());
                }
            }
        }
    }

    if model.to_ascii_lowercase().contains("deepseek") {
        let mut seen: HashSet<String> = HashSet::new();
        for (i, n) in names.iter().enumerate() {
            if !n.is_empty() && !seen.insert(n.clone()) {
                to_drop.insert(i);
            }
        }
    }

    if to_strip.is_empty() && to_drop.is_empty() {
        return;
    }

    // Clean stripped tool_reference blocks in message history.
    if !to_strip.is_empty() {
        if let Some(Value::Array(messages)) = body.get_mut("messages") {
            for msg in messages.iter_mut() {
                let Some(Value::Array(content)) = msg.get_mut("content") else {
                    continue;
                };
                for block in content.iter_mut() {
                    if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                        continue;
                    }
                    let Some(Value::Array(parts)) = block.get_mut("content") else {
                        continue;
                    };
                    let mut removed: Vec<String> = Vec::new();
                    parts.retain(|p| {
                        if p.get("type").and_then(Value::as_str) == Some("tool_reference") {
                            if let Some(tn) = p.get("tool_name").and_then(Value::as_str) {
                                if to_strip.contains(tn) {
                                    removed.push(tn.to_string());
                                    return false;
                                }
                            }
                        }
                        true
                    });
                    if !removed.is_empty() && parts.is_empty() {
                        let note = removed
                            .iter()
                            .map(|n| format!("[Tool {n} is unavailable]"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        parts.push(json!({ "type": "text", "text": note }));
                    }
                }
            }
        }
    }

    if let Some(Value::Array(tools_arr)) = body.get_mut("tools") {
        let mut idx = 0usize;
        tools_arr.retain(|t| {
            let i = idx;
            idx += 1;
            !to_drop.contains(&i) && !to_strip.contains(&get_name(t))
        });
    }
}

fn error_result(
    status: u16,
    message: String,
    resets_at_ms: Option<i64>,
    extra_headers: &[(String, String)],
) -> ChatCoreResult {
    let response = error_response(status, &message, extra_headers);
    let headers = response.headers().clone();
    ChatCoreResult::Error {
        status,
        error: message,
        resets_at_ms,
        headers,
        response,
    }
}

fn sanitize_non_sse_body(body_text: &str, content_type: &str) -> String {
    let lower = body_text.to_ascii_lowercase();
    if let Some(start) = lower.find("<title>") {
        let after = start + 7;
        if let Some(end_rel) = lower[after..].find("</title>") {
            let raw = &body_text[after..after + end_rel];
            let cleaned = strip_html_tags(raw)
                .replace(['\r', '\n'], " ")
                .trim()
                .chars()
                .take(160)
                .collect::<String>();
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    if body_text.len() < 200 {
        let cleaned: String = strip_html_tags(body_text)
            .trim()
            .chars()
            .take(160)
            .collect();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    format!("Upstream returned non-SSE response ({content_type})")
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

fn is_image_gen_model(alias: &str, model: &str) -> bool {
    if registry::models::get_model_type(alias, model).as_deref() == Some("imageGen") {
        return true;
    }
    let lower = model.to_ascii_lowercase();
    lower.contains("image") || lower.contains("imagen") || lower.contains("image-generation")
}

/// Core chat orchestration: format detection, translation, upstream execution,
/// 401/403 token refresh retry, and streaming/non-streaming response handling.
pub async fn handle_chat_core(state: &AppState, args: ChatCoreArgs) -> ChatCoreResult {
    let ChatCoreArgs {
        mut body,
        provider,
        model,
        mut credentials,
        raw_headers,
        endpoint,
        user_agent,
        api_key,
        cc_filter_naming,
        source_format_override,
        provider_thinking,
        provider_overrides,
        enable_observability,
        settings,
        x_token_saver_off,
    } = args;

    let started = std::time::Instant::now();
    let capture_details = enable_observability || state.config.enable_request_logs;
    let max_detail_records: usize = settings
        .get("observabilityMaxRecords")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| n as usize)
        .unwrap_or(state.config.observability_max_records);
    let max_detail_bytes: usize = settings
        .get("observabilityMaxJsonSize")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| n as usize)
        .unwrap_or(state.config.observability_max_json_size);
    let req_headers_snapshot: Map<String, Value> = if capture_details {
        raw_headers
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect()
    } else {
        Map::new()
    };

    let connection_id = credentials.connection_id.clone();
    let pending_guard =
        state
            .live_events
            .track_pending(&provider, &model, connection_id.as_deref(), &endpoint);
    if state.config.enable_request_logs {
        write_translator_stage_log(&state.config.data_dir, "1_req_client.json", &body);
    }
    let source_format = source_format_override.unwrap_or_else(|| detect_format(&body));
    let session_seed = capture_session_id(
        &body,
        Some(&credentials),
        connection_id.as_deref(),
        source_format,
    )
    .or_else(|| connection_id.clone())
    .unwrap_or_default();

    // Check bypass patterns (Claude CLI warmup/skip/naming)
    if let Some(bypass) = handle_bypass_request(&body, &model, &user_agent, cc_filter_naming) {
        return ChatCoreResult::Success(bypass);
    }

    let alias = registry::provider_alias(&provider);
    let model_target_format = registry::models::get_model_target_format(&alias, &model);
    let model_supported_formats = registry::models::get_model_supported_formats(&alias, &model);
    let runtime_transport = resolve_transport(&provider, source_format);
    let model_target_transport = model_target_format.and_then(|f| resolve_transport(&provider, f));
    let use_transport = match &model_supported_formats {
        None => runtime_transport,
        Some(supported) if supported.contains(&source_format) => runtime_transport,
        Some(_) => model_target_transport,
    };

    let target_format = use_transport
        .as_ref()
        .and_then(|t| t.get("format").and_then(Value::as_str))
        .and_then(|s| s.parse::<Format>().ok())
        .or(model_target_format)
        .unwrap_or_else(|| get_target_format(&provider, Some(&credentials)));
    if let Some(rt) = use_transport {
        credentials.runtime_transport = Some(rt);
    }
    let strip_list = registry::models::get_model_strip(&alias, &model);

    // Lazily hydrate SQLite-persisted Gemini thought signatures once per process before translation
    // (`thoughtSignatureStore.js` + `chatCore.js`).
    if source_format.is_gemini_family()
        || target_format.is_gemini_family()
        || matches!(
            provider.as_str(),
            "antigravity" | "gemini" | "gemini-cli" | "vertex" | "google-ai-plan"
        )
    {
        crate::translator::formats::gemini::hydrate_gemini_thought_signatures(&state.db).await;
    }

    // Claude turn replay cache (`thinkingRepo.js` + `claudeThinkingStore.js`): bind SQLite for
    // write-through and hydrate persisted turns once per process.
    if source_format == Format::Claude || target_format == Format::Claude {
        crate::translator::formats::claude::hydrate_claude_thinking(&state.db).await;
    }

    // Provider-level thinking config override (only if client hasn't set)
    if let Some(mode) = provider_thinking
        .as_ref()
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
    {
        if mode != "auto" {
            if let Some(obj) = body.as_object_mut() {
                if mode == "on" && !obj.contains_key("thinking") {
                    obj.insert(
                        "thinking".into(),
                        json!({ "type": "enabled", "budget_tokens": 10000 }),
                    );
                } else if mode == "off" && !obj.contains_key("thinking") {
                    obj.insert("thinking".into(), json!({ "type": "disabled" }));
                } else if mode != "on" && mode != "off" && !obj.contains_key("reasoning_effort") {
                    obj.insert("reasoning_effort".into(), json!(mode));
                }
            }
        }
    }

    let upstream_model = registry::models::get_model_upstream_id(&alias, &model, Some(&body));

    // Preserve continuation check on the original client body before translation (`chatCore.js:326`).
    let has_continuation = body
        .get("previous_response_id")
        .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()))
        || body
            .get("conversation")
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()));

    // Cursor rewrites tool_result into user text, so RTK must run pre-translation ONLY for Cursor (`chatCore.js:140-144`).
    let mut pre_translate_rtk_ran = false;
    if provider == "cursor" && !x_token_saver_off && settings.bool_key("rtkEnabled") {
        crate::rtk::apply_rtk_compression(&mut body);
        pre_translate_rtk_ran = true;
    }

    let client_requested_streaming = match body.get("stream").and_then(Value::as_bool) {
        Some(b) => b,
        None => matches!(
            source_format,
            Format::Antigravity | Format::Gemini | Format::GeminiCli
        ),
    };
    let provider_requires_streaming =
        registry::transport(&provider).is_some_and(|t| t.force_stream);
    let mut stream = if provider_requires_streaming {
        true
    } else {
        body.get("stream").and_then(Value::as_bool) != Some(false)
    };

    if is_image_gen_model(&alias, &model) && (provider == "antigravity" || provider == "gemini-cli")
    {
        stream = false;
    }

    let client_tool = detect_client_tool(&raw_headers, &body);
    if client_tool.as_deref() == Some("deepseek-tui")
        && body.get("stream") != Some(&Value::Bool(true))
    {
        stream = false;
    }

    let accept_header = raw_headers.get("accept").map(String::as_str).unwrap_or("");
    let client_prefers_json = accept_header.contains("application/json");
    let client_prefers_sse = accept_header.contains("text/event-stream");
    if client_prefers_json
        && !client_prefers_sse
        && body.get("stream") != Some(&Value::Bool(true))
        && !provider_requires_streaming
    {
        stream = false;
    }

    credentials.raw_headers = raw_headers;
    let passthrough = is_native_passthrough(client_tool.as_deref(), &provider);

    if !passthrough {
        let caps = registry::capabilities::get_capabilities_for_model(&provider, &upstream_model);
        strip_unsupported_modalities(&mut body, source_format, &caps);
        prefetch_remote_images(&state.http, &mut body, target_format).await;
    }
    if target_format == Format::Claude
        && credentials
            .token()
            .is_some_and(|t| t.contains("sk-ant-oat"))
        && is_official_claude_oauth_provider(&provider, &credentials)
    {
        prefetch_claude_cli_version(&state.http, &mut credentials);
        prefetch_claude_account_uuid(&state.http, &mut credentials).await;
    }
    if state.config.enable_request_logs {
        write_translator_stage_log(&state.config.data_dir, "2_req_source.json", &body);
    }

    let (mut translated_body, mut tool_name_map, custom_tool_names) = if passthrough {
        let mut b = body.clone();
        if let Some(obj) = b.as_object_mut() {
            obj.insert(
                "model".into(),
                json!(strip_thinking_suffix(&upstream_model)),
            );
        }
        if provider == "codex" {
            let mut suffix_thinking = json!({});
            apply_thinking(
                source_format,
                &upstream_model,
                &mut suffix_thinking,
                Some(&provider),
                None,
            );
            if let Some(effort) = suffix_thinking.get("reasoning_effort").cloned() {
                if let Some(obj) = b.as_object_mut() {
                    let mut reasoning = obj
                        .get("reasoning")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    reasoning.insert("effort".into(), effort);
                    obj.insert("reasoning".into(), Value::Object(reasoning));
                    obj.remove("reasoning_effort");
                }
            }
        }
        if client_tool.as_deref() == Some("claude") {
            let m = b
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            normalize_claude_passthrough(&mut b, &m, &provider);
        }
        (b, None, Vec::new())
    } else {
        let mut ctx = RequestCtx::new(Some(&provider));
        ctx.credentials = Some(&mut credentials);
        ctx.connection_id = connection_id.as_deref();
        ctx.client_tool = client_tool.as_deref();
        match translate_request(
            body.clone(),
            TranslateRequestArgs {
                source: source_format,
                target: target_format,
                model: &upstream_model,
                stream,
                strip_list: &strip_list,
                ctx,
            },
        ) {
            Ok(mut res) => {
                if let Some(obj) = res.body.as_object_mut() {
                    obj.insert(
                        "model".into(),
                        json!(strip_thinking_suffix(&upstream_model)),
                    );
                    if matches!(target_format, Format::Gemini | Format::Vertex) {
                        // Google's REST GenerateContentRequest rejects synthetic `stream` keys.
                        obj.remove("stream");
                    }
                }
                if source_format == Format::Gemini {
                    preserve_gemini_source_fields(
                        &body,
                        &mut res.body,
                        target_format,
                        &upstream_model,
                    );
                }
                strip_continuity_fields(&mut res.body);
                (res.body, res.tool_name_map, res.custom_tool_names)
            }
            Err(TranslateError::InlineData(msg)) | Err(TranslateError::Invalid(msg)) => {
                return error_result(400, msg, None, &[]);
            }
        }
    };

    if state.config.enable_request_logs {
        let stage3_body = if source_format == Format::OpenAi {
            body.clone()
        } else if target_format == Format::OpenAi {
            translated_body.clone()
        } else if !passthrough {
            let mut dbg_ctx = RequestCtx::new(Some(&provider));
            dbg_ctx.connection_id = connection_id.as_deref();
            dbg_ctx.client_tool = client_tool.as_deref();
            translate_request(
                body.clone(),
                TranslateRequestArgs {
                    source: source_format,
                    target: Format::OpenAi,
                    model: &upstream_model,
                    stream,
                    strip_list: &strip_list,
                    ctx: dbg_ctx,
                },
            )
            .map(|r| r.body)
            .unwrap_or_else(|_| body.clone())
        } else {
            translated_body.clone()
        };
        write_translator_stage_log(&state.config.data_dir, "3_req_openai.json", &stage3_body);
    }

    dedupe_tools(&mut translated_body, client_tool.as_deref(), &model);

    let final_format = if passthrough {
        source_format
    } else {
        target_format
    };
    if final_format == Format::Claude {
        // `chatCore.js:360` — placeholders only after native/restored thinking landed.
        crate::translator::formats::claude::add_default_thinking(
            &mut translated_body,
            Some(&provider),
        );
    }

    // TTS models don't support tool messages/function calling
    if registry::models::get_model_type(&alias, &model).as_deref() == Some("tts") {
        if let Some(obj) = translated_body.as_object_mut() {
            if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
                msgs.retain(|m| m.get("role").and_then(Value::as_str) != Some("tool"));
            }
            obj.remove("tools");
        }
    }

    if should_default_claude_tool_type(&provider, final_format, translated_body.get("tools")) {
        if let Some(obj) = translated_body.as_object_mut() {
            if let Some(tools) = obj.remove("tools") {
                obj.insert("tools".into(), default_claude_tool_type(tools));
            }
        }
    }

    // Post-translation token savers & prompt modifiers in exact reference order (`chatCore.js:287-340`):
    // RTK → Headroom → REA Allow → Caveman → Ponytail → CustomPrompt (+Pairs) with Codex `prompt_cache_key` preservation.
    crate::rtk::apply_post_translation_modifiers_with_headroom(
        &state.http,
        &mut translated_body,
        crate::rtk::PostTranslationModifierOpts {
            provider: &provider,
            final_format,
            settings: &settings,
            token_saver_off: x_token_saver_off,
            pre_translate_rtk_ran,
            has_continuation,
            session_seed: &session_seed,
            connection_id: connection_id.as_deref(),
        },
        &upstream_model,
    )
    .await;

    if passthrough && client_tool.as_deref() == Some("claude") {
        anchor_claude_cache(&mut translated_body);
    }

    if state.config.enable_request_logs {
        write_translator_stage_log(
            &state.config.data_dir,
            "4_req_target.json",
            &translated_body,
        );
    }

    // Antigravity 429 content-fingerprinted replay guard (`antigravity429Guard.js`):
    // if this exact request content was recently hard-refused with 429, replay the local
    // refusal immediately as 400 (request-scoped) without hitting upstream or burning siblings.
    let (ag_fp_conn, ag_fp_prov) = if provider == "antigravity" {
        let conn_scope = connection_id.as_deref().unwrap_or("unknown");
        let fp_conn = crate::routing::quota_guard::fingerprint_antigravity_request(
            Some(conn_scope),
            &translated_body,
        );
        let fp_prov = crate::routing::quota_guard::fingerprint_antigravity_request(
            Some("antigravity"),
            &translated_body,
        );
        let now_ms = chrono::Utc::now().timestamp_millis();
        let active = fp_conn
            .as_deref()
            .and_then(|k| crate::routing::quota_guard::get_active_antigravity_refusal(k, now_ms))
            .or_else(|| {
                fp_prov.as_deref().and_then(|k| {
                    crate::routing::quota_guard::get_active_antigravity_refusal(k, now_ms)
                })
            });
        if let Some(refusal) = active {
            let (retry_secs, msg) =
                crate::routing::quota_guard::build_antigravity_refusal_replay_message(&refusal);
            tracing::warn!(
                provider = %provider,
                model = %model,
                retry_after_secs = retry_secs,
                strikes = refusal.strikes,
                "antigravity 429 refusal cache hit; replaying locally without upstream call"
            );
            return error_result(
                400,
                msg,
                None,
                &[("retry-after".to_string(), retry_secs.to_string())],
            );
        }
        (fp_conn, fp_prov)
    } else {
        (None, None)
    };
    let mut ag_429_budget = crate::routing::quota_guard::Antigravity429Budget::new();

    let executor = DefaultExecutor::new(&provider);
    let exec_res = executor
        .execute(
            &state.http,
            &state.config,
            ExecuteRequest {
                model: &model,
                body: translated_body.clone(),
                stream,
                credentials: &credentials,
                provider_overrides: provider_overrides.as_ref(),
            },
        )
        .await;

    let mut exec_resp = match exec_res {
        Ok(r) => r,
        Err(ExecutorError::Config(msg)) => {
            return error_result(400, msg, None, &[]);
        }
        Err(ExecutorError::UpstreamStatus { status, message }) => {
            return error_result(status, message, None, &[]);
        }
        Err(err) => {
            let err_msg = format_provider_error(&err.to_string(), "502", None);
            tracing::warn!(provider = %provider, model = %model, error = %err_msg, "upstream execute failed");
            return error_result(502, err_msg, None, &[]);
        }
    };

    if let Some(renamed) = exec_resp.renamed_tool_names.take() {
        let map = tool_name_map.get_or_insert_with(IndexMap::new);
        for (k, v) in renamed {
            map.insert(k, v);
        }
    }

    let mut provider_response_format = exec_resp.response_format.unwrap_or(target_format);

    // Handle 401/403 — try OAuth token refresh and retry once
    let init_status = exec_resp.response.status().as_u16();
    if !executor.no_auth && (init_status == 401 || init_status == 403) {
        if let Some(refreshed) =
            refresh_with_retry(&executor, &state.http, &mut credentials, 3).await
        {
            if refreshed.has_credential_update() {
                tracing::info!(provider = %provider, model = %model, "token refreshed");
                apply_refreshed_credentials(&mut credentials, &refreshed);
                if let Some(cid) = connection_id.as_deref() {
                    let _ = persist_refreshed_credentials_to_db(&state.db, cid, &refreshed).await;
                }
                if let Ok(mut retry_res) = executor
                    .execute(
                        &state.http,
                        &state.config,
                        ExecuteRequest {
                            model: &model,
                            body: translated_body.clone(),
                            stream,
                            credentials: &credentials,
                            provider_overrides: provider_overrides.as_ref(),
                        },
                    )
                    .await
                {
                    if retry_res.response.status().is_success() {
                        if let Some(renamed) = retry_res.renamed_tool_names.take() {
                            let map = tool_name_map.get_or_insert_with(IndexMap::new);
                            for (k, v) in renamed {
                                map.insert(k, v);
                            }
                        }
                        provider_response_format =
                            retry_res.response_format.unwrap_or(target_format);
                        exec_resp = retry_res;
                    }
                }
            }
        }
    }

    // Provider returned error (with Claude thinking recovery & Antigravity prompt-rejection recovery)
    if !exec_resp.response.status().is_success() {
        let err_status = exec_resp.response.status().as_u16();
        let mut forwarded = upstream_response_headers(exec_resp.response.headers());

        // Claude executor safety net: if Anthropic rejected a restored thinking signature (HTTP 400),
        // forget those blocks and retry once without them.
        if provider == "claude" && err_status == 400 {
            let err_text = exec_resp.response.text().await.unwrap_or_default();
            if let Some(recovery_body) = build_thinking_recovery_body(&err_text, &translated_body) {
                tracing::warn!(provider = %provider, model = %model, "claude rejected restored thinking; resending without it");
                match executor
                    .execute(
                        &state.http,
                        &state.config,
                        ExecuteRequest {
                            model: &model,
                            body: recovery_body,
                            stream,
                            credentials: &credentials,
                            provider_overrides: provider_overrides.as_ref(),
                        },
                    )
                    .await
                {
                    Ok(retry_res) if retry_res.response.status().is_success() => {
                        provider_response_format =
                            retry_res.response_format.unwrap_or(target_format);
                        exec_resp = retry_res;
                    }
                    Ok(retry_res) => {
                        forwarded = upstream_response_headers(retry_res.response.headers());
                        let parsed =
                            parse_upstream_error_for_provider(Some(&provider), retry_res.response)
                                .await;
                        let err_msg = format_provider_error(
                            &parsed.message,
                            &parsed.status_code.to_string(),
                            None,
                        );
                        spawn_record_detail(
                            state,
                            capture_details,
                            DetailRecordArgs {
                                provider: provider.clone(),
                                model: model.clone(),
                                connection_id: connection_id.clone(),
                                status: "error".into(),
                                latency_ms: started.elapsed().as_millis() as u64,
                                tokens: json!({}),
                                endpoint: endpoint.clone(),
                                req_headers: req_headers_snapshot,
                                upstream_url: exec_resp.url.clone(),
                                error_message: Some(err_msg.clone()),
                            },
                        );
                        return error_result(
                            parsed.status_code,
                            err_msg,
                            parsed.resets_at_ms,
                            &forwarded,
                        );
                    }
                    Err(err) => {
                        let err_msg = format_provider_error(&err.to_string(), "502", None);
                        return error_result(502, err_msg, None, &forwarded);
                    }
                }
            } else {
                let err_msg = format_provider_error(&err_text, "400", None);
                spawn_record_detail(
                    state,
                    capture_details,
                    DetailRecordArgs {
                        provider: provider.clone(),
                        model: model.clone(),
                        connection_id: connection_id.clone(),
                        status: "error".into(),
                        latency_ms: started.elapsed().as_millis() as u64,
                        tokens: json!({}),
                        endpoint: endpoint.clone(),
                        req_headers: req_headers_snapshot,
                        upstream_url: exec_resp.url.clone(),
                        error_message: Some(err_msg.clone()),
                    },
                );
                return error_result(400, err_msg, None, &forwarded);
            }
        } else if provider == "antigravity" && err_status == 429 {
            // Antigravity bare 429 RESOURCE_EXHAUSTED recovery + 429 content-fingerprint guard
            // (`antigravity.js:325-350`, `antigravity429Guard.js`).
            let err_headers_raw = exec_resp.response.headers().clone();
            let err_text = exec_resp.response.text().await.unwrap_or_default();
            let can_retry_429 = ag_429_budget.record_429_and_can_retry();
            if is_antigravity_prompt_rejection(429, &err_text) {
                let now_ms = chrono::Utc::now().timestamp_millis();
                let hint_ms = crate::routing::quota_guard::parse_antigravity_retry_hint_ms(
                    &err_headers_raw,
                    &err_text,
                );
                if let Some(ref fp) = ag_fp_conn {
                    crate::routing::quota_guard::remember_antigravity_429_refusal(
                        fp, hint_ms, now_ms,
                    );
                }
                if let Some(ref fp) = ag_fp_prov {
                    crate::routing::quota_guard::remember_antigravity_429_refusal(
                        fp, hint_ms, now_ms,
                    );
                }
                if let Some(moved) = can_retry_429
                    .then(|| move_system_instruction_to_contents(&translated_body))
                    .flatten()
                {
                    tracing::warn!(provider = %provider, model = %model, "antigravity prompt rejected; retrying with systemInstruction moved into user turn");
                    match executor
                        .execute(
                            &state.http,
                            &state.config,
                            ExecuteRequest {
                                model: &model,
                                body: moved.clone(),
                                stream,
                                credentials: &credentials,
                                provider_overrides: provider_overrides.as_ref(),
                            },
                        )
                        .await
                    {
                        Ok(retry_res) if retry_res.response.status().is_success() => {
                            provider_response_format =
                                retry_res.response_format.unwrap_or(target_format);
                            exec_resp = retry_res;
                        }
                        Ok(retry_res) => {
                            let retry_status = retry_res.response.status().as_u16();
                            let retry_headers_raw = retry_res.response.headers().clone();
                            forwarded = upstream_response_headers(&retry_headers_raw);
                            let retry_text = retry_res.response.text().await.unwrap_or_default();
                            if retry_status == 429 {
                                let _ = ag_429_budget.record_429_and_can_retry();
                            }
                            if is_antigravity_prompt_rejection(retry_status, &retry_text) {
                                let retry_now = chrono::Utc::now().timestamp_millis();
                                let retry_hint =
                                    crate::routing::quota_guard::parse_antigravity_retry_hint_ms(
                                        &retry_headers_raw,
                                        &retry_text,
                                    );
                                let conn_scope = connection_id.as_deref().unwrap_or("unknown");
                                if let Some(fp) =
                                    crate::routing::quota_guard::fingerprint_antigravity_request(
                                        Some(conn_scope),
                                        &moved,
                                    )
                                {
                                    crate::routing::quota_guard::remember_antigravity_429_refusal(
                                        &fp, retry_hint, retry_now,
                                    );
                                }
                                if let Some(fp) =
                                    crate::routing::quota_guard::fingerprint_antigravity_request(
                                        Some("antigravity"),
                                        &moved,
                                    )
                                {
                                    crate::routing::quota_guard::remember_antigravity_429_refusal(
                                        &fp, retry_hint, retry_now,
                                    );
                                }
                                return error_result(
                                    400,
                                    ANTIGRAVITY_PROMPT_REJECTED_MESSAGE.to_string(),
                                    None,
                                    &forwarded,
                                );
                            }
                            let parsed = parse_upstream_error_text(
                                Some(&provider),
                                retry_status,
                                &retry_text,
                            );
                            let err_msg = format_provider_error(
                                &parsed.message,
                                &parsed.status_code.to_string(),
                                None,
                            );
                            spawn_record_detail(
                                state,
                                capture_details,
                                DetailRecordArgs {
                                    provider: provider.clone(),
                                    model: model.clone(),
                                    connection_id: connection_id.clone(),
                                    status: "error".into(),
                                    latency_ms: started.elapsed().as_millis() as u64,
                                    tokens: json!({}),
                                    endpoint: endpoint.clone(),
                                    req_headers: req_headers_snapshot,
                                    upstream_url: exec_resp.url.clone(),
                                    error_message: Some(err_msg.clone()),
                                },
                            );
                            return error_result(
                                parsed.status_code,
                                err_msg,
                                parsed.resets_at_ms,
                                &forwarded,
                            );
                        }
                        Err(err) => {
                            let err_msg = format_provider_error(&err.to_string(), "502", None);
                            return error_result(502, err_msg, None, &forwarded);
                        }
                    }
                } else {
                    // Request-scoped 400 so account is not locked and combo moves to next model
                    return error_result(
                        400,
                        ANTIGRAVITY_PROMPT_REJECTED_MESSAGE.to_string(),
                        None,
                        &forwarded,
                    );
                }
            } else {
                let parsed = parse_upstream_error_text(Some(&provider), 429, &err_text);
                let err_msg =
                    format_provider_error(&parsed.message, &parsed.status_code.to_string(), None);
                spawn_record_detail(
                    state,
                    capture_details,
                    DetailRecordArgs {
                        provider: provider.clone(),
                        model: model.clone(),
                        connection_id: connection_id.clone(),
                        status: "error".into(),
                        latency_ms: started.elapsed().as_millis() as u64,
                        tokens: json!({}),
                        endpoint: endpoint.clone(),
                        req_headers: req_headers_snapshot,
                        upstream_url: exec_resp.url.clone(),
                        error_message: Some(err_msg.clone()),
                    },
                );
                return error_result(parsed.status_code, err_msg, parsed.resets_at_ms, &forwarded);
            }
        }
    }

    if !exec_resp.response.status().is_success() {
        let forwarded = upstream_response_headers(exec_resp.response.headers());
        let parsed = parse_upstream_error_for_provider(Some(&provider), exec_resp.response).await;
        let err_msg = format_provider_error(&parsed.message, &parsed.status_code.to_string(), None);
        tracing::warn!(
            provider = %provider,
            model = %model,
            status = parsed.status_code,
            error = %err_msg,
            "upstream error"
        );
        spawn_record_detail(
            state,
            capture_details,
            DetailRecordArgs {
                provider: provider.clone(),
                model: model.clone(),
                connection_id: connection_id.clone(),
                status: "error".into(),
                latency_ms: started.elapsed().as_millis() as u64,
                tokens: json!({}),
                endpoint: endpoint.clone(),
                req_headers: req_headers_snapshot,
                upstream_url: exec_resp.url.clone(),
                error_message: Some(err_msg.clone()),
            },
        );
        return error_result(parsed.status_code, err_msg, parsed.resets_at_ms, &forwarded);
    }

    // Gemini 4 multi-hop CONTINUATION long decode (`open-sse/utils/geminiLongDecode.js`).
    exec_resp = crate::executor::rpc_providers::maybe_run_gemini_long_decode(
        exec_resp,
        crate::executor::rpc_providers::GeminiLongDecodeContext {
            provider: provider.clone(),
            model: model.clone(),
            stream,
            base_body: translated_body.clone(),
            clients: state.http.clone(),
            cfg: std::sync::Arc::clone(&state.config),
            credentials: credentials.clone(),
            provider_overrides: provider_overrides.clone(),
        },
    )
    .await;

    // Clear previous error state & Antigravity quota strike state on success
    if provider == "antigravity" {
        if let Some(cid) = connection_id.as_deref() {
            crate::routing::quota_guard::clear_antigravity_strikes(cid, &model);
        }
    }
    if connection_id.is_some() {
        let db = state.db.clone();
        let creds_clone = credentials.clone();
        let m = model.clone();
        tokio::spawn(async move {
            let _ = clear_account_error(&db, &creds_clone, Some(&m)).await;
        });
    }

    let mut upstream_headers = upstream_response_headers(exec_resp.response.headers());
    let mut upstream_ct = exec_resp
        .response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    // CommandCode NDJSON initial-frame error peek & 502/503/504 retry (`commandcode.js:42-238`).
    let mut commandcode_prefeed: Vec<u8> = Vec::new();
    let is_commandcode_wire =
        provider == "commandcode" || provider_response_format == Format::CommandCode;
    if is_commandcode_wire {
        const MAX_CC_RETRIES: usize = 2;
        let mut attempt = 0usize;
        loop {
            match peek_commandcode_ndjson(&mut exec_resp.response).await {
                CommandCodePeek::Ok(bytes) => {
                    commandcode_prefeed = bytes;
                    break;
                }
                CommandCodePeek::Error { status, message } => {
                    if matches!(status, 502..=504) && attempt < MAX_CC_RETRIES {
                        attempt += 1;
                        tracing::debug!(
                            provider = %provider,
                            status,
                            attempt,
                            "CommandCode initial NDJSON error; retrying"
                        );
                        tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                        match executor
                            .execute(
                                &state.http,
                                &state.config,
                                ExecuteRequest {
                                    model: &model,
                                    body: translated_body.clone(),
                                    stream,
                                    credentials: &credentials,
                                    provider_overrides: provider_overrides.as_ref(),
                                },
                            )
                            .await
                        {
                            Ok(retry_res) if retry_res.response.status().is_success() => {
                                upstream_headers =
                                    upstream_response_headers(retry_res.response.headers());
                                upstream_ct = retry_res
                                    .response
                                    .headers()
                                    .get(header::CONTENT_TYPE)
                                    .and_then(|v| v.to_str().ok())
                                    .unwrap_or("")
                                    .to_ascii_lowercase();
                                provider_response_format =
                                    retry_res.response_format.unwrap_or(target_format);
                                exec_resp = retry_res;
                                continue;
                            }
                            Ok(retry_res) => {
                                let forwarded =
                                    upstream_response_headers(retry_res.response.headers());
                                let parsed = parse_upstream_error_for_provider(
                                    Some(&provider),
                                    retry_res.response,
                                )
                                .await;
                                let err_msg = format_provider_error(
                                    &parsed.message,
                                    &parsed.status_code.to_string(),
                                    None,
                                );
                                return error_result(
                                    parsed.status_code,
                                    err_msg,
                                    parsed.resets_at_ms,
                                    &forwarded,
                                );
                            }
                            Err(err) => {
                                let err_msg = format_provider_error(&err.to_string(), "502", None);
                                return error_result(502, err_msg, None, &upstream_headers);
                            }
                        }
                    }
                    return error_result(
                        status,
                        format!("[CommandCode error: {message}]"),
                        None,
                        &upstream_headers,
                    );
                }
            }
        }
    }

    // CommandCode NDJSON non-streaming folding (handles forced-stream and `stream: false` without HTTP 502).
    let wants_ndjson_fold = (is_commandcode_wire
        || (upstream_ct.contains("application/x-ndjson")
            && provider_response_format != Format::Ollama))
        && (!client_requested_streaming || !stream);
    if wants_ndjson_fold {
        let rest_text = match read_text_with_idle_timeout(
            exec_resp.response,
            state.config.responses_json_idle_timeout,
        )
        .await
        {
            Ok(t) => t,
            Err(msg) => return error_result(504, msg, None, &upstream_headers),
        };
        let mut ndjson_full = String::from_utf8_lossy(&commandcode_prefeed).into_owned();
        ndjson_full.push_str(&rest_text);
        if state.config.enable_request_logs {
            write_translator_stage_log(
                &state.config.data_dir,
                "5_res_provider.txt",
                &Value::String(ndjson_full.clone()),
            );
        }
        return match fold_commandcode_ndjson_to_openai(&ndjson_full, &model) {
            Ok(openai_resp) => finalize_non_streaming_body(
                state,
                NonStreamFinalize {
                    response_body: openai_resp,
                    provider,
                    model,
                    source_format,
                    target_format: Format::OpenAi,
                    connection_id,
                    api_key,
                    endpoint,
                    tool_name_map,
                    custom_tool_names,
                    upstream_headers,
                    client_tool,
                    capture_details,
                    latency_ms: started.elapsed().as_millis() as u64,
                    req_headers: req_headers_snapshot,
                    upstream_url: exec_resp.url,
                    skip_usage_buffer: false,
                    provider_stage_logged: true,
                },
            ),
            Err((status, msg)) => error_result(status, msg, None, &upstream_headers),
        };
    }

    let is_responses_upstream = provider_response_format == Format::OpenAiResponses
        || matches!(provider.as_str(), "codex" | "chatgpt" | "grok-cli");
    let looks_like_sse = upstream_ct.contains("text/event-stream")
        || (is_responses_upstream && upstream_ct.is_empty());

    // Provider forced streaming (or Responses wire) while client requested JSON
    if !client_requested_streaming
        && (provider_requires_streaming || provider_response_format == Format::OpenAiResponses)
        && looks_like_sse
    {
        let sse_text = match read_text_with_idle_timeout(
            exec_resp.response,
            state.config.responses_json_idle_timeout,
        )
        .await
        {
            Ok(t) => t,
            Err(msg) => return error_result(504, msg, None, &upstream_headers),
        };
        if state.config.enable_request_logs {
            write_translator_stage_log(
                &state.config.data_dir,
                "5_res_provider.txt",
                &Value::String(sse_text.clone()),
            );
        }
        // Preserve native Responses API payload verbatim when client requested Responses format
        if source_format == Format::OpenAiResponses && is_responses_upstream {
            if let Some(native_resp) =
                crate::handlers::sse_to_json::extract_native_responses_json(&sse_text)
            {
                if let Some(err) = native_resp.get("error") {
                    let status = err
                        .get("status")
                        .and_then(Value::as_u64)
                        .filter(|&s| (400..=599).contains(&s))
                        .map(|s| s as u16)
                        .unwrap_or(502);
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Upstream Responses stream failed")
                        .to_string();
                    return error_result(status, msg, None, &upstream_headers);
                }
                return finalize_non_streaming_body(
                    state,
                    NonStreamFinalize {
                        response_body: native_resp,
                        provider,
                        model,
                        source_format,
                        target_format: Format::OpenAiResponses,
                        connection_id,
                        api_key,
                        endpoint,
                        tool_name_map,
                        custom_tool_names,
                        upstream_headers,
                        client_tool,
                        capture_details,
                        latency_ms: started.elapsed().as_millis() as u64,
                        req_headers: req_headers_snapshot,
                        upstream_url: exec_resp.url,
                        skip_usage_buffer: true,
                        provider_stage_logged: true,
                    },
                );
            }
        }
        return match parse_sse_to_openai_response(&sse_text, &model) {
            Some(parsed) => {
                if let Some(err) = parsed.get("error") {
                    let status = err
                        .get("status")
                        .and_then(Value::as_u64)
                        .filter(|&s| (400..=599).contains(&s))
                        .map(|s| s as u16)
                        .unwrap_or(502);
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("Upstream SSE stream failed")
                        .to_string();
                    return error_result(status, msg, None, &upstream_headers);
                }
                // Gemini / Antigravity / GeminiCli non-streaming client over forced SSE (`sseToJsonHandler.js` L272-280)
                if matches!(
                    source_format,
                    Format::Gemini | Format::Antigravity | Format::GeminiCli
                ) {
                    let message = parsed.pointer("/choices/0/message");
                    let mut parts: Vec<Value> = Vec::new();
                    if let Some(rc) = message
                        .and_then(|m| m.get("reasoning_content"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(json!({ "text": rc, "thought": true }));
                    }
                    if let Some(text) = message
                        .and_then(|m| m.get("content"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        parts.push(json!({ "text": text }));
                    }
                    if let Some(tcs) = message
                        .and_then(|m| m.get("tool_calls"))
                        .and_then(Value::as_array)
                    {
                        for tc in tcs {
                            let func = tc.get("function");
                            let Some(name) = func
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            else {
                                continue;
                            };
                            let args = match func.and_then(|f| f.get("arguments")) {
                                Some(Value::String(raw)) => {
                                    serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!({}))
                                }
                                Some(Value::Object(m)) => Value::Object(m.clone()),
                                _ => json!({}),
                            };
                            let mut fc = Map::new();
                            if let Some(id) = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                fc.insert("id".into(), json!(id));
                            }
                            fc.insert("name".into(), json!(name));
                            fc.insert("args".into(), args);
                            parts.push(json!({ "functionCall": Value::Object(fc) }));
                        }
                    }
                    if parts.is_empty() {
                        parts.push(json!({ "text": "" }));
                    }
                    let in_tokens = parsed
                        .pointer("/usage/prompt_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let out_tokens = parsed
                        .pointer("/usage/completion_tokens")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let resp_id = parsed
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("resp_{}", chrono::Utc::now().timestamp_millis())
                        });
                    let mut usage_meta = json!({
                        "promptTokenCount": in_tokens,
                        "candidatesTokenCount": out_tokens,
                        "totalTokenCount": in_tokens + out_tokens
                    });
                    if let Some(rt) = parsed
                        .pointer("/usage/completion_tokens_details/reasoning_tokens")
                        .and_then(Value::as_i64)
                        .filter(|&v| v > 0)
                    {
                        if let Some(obj) = usage_meta.as_object_mut() {
                            obj.insert("thoughtsTokenCount".into(), json!(rt));
                        }
                    }
                    let finish_reason = match parsed
                        .pointer("/choices/0/finish_reason")
                        .and_then(Value::as_str)
                    {
                        Some("length") => "MAX_TOKENS",
                        Some("content_filter") => "SAFETY",
                        _ => "STOP",
                    };
                    let inner = json!({
                        "candidates": [{
                            "content": { "role": "model", "parts": parts },
                            "finishReason": finish_reason,
                            "index": 0
                        }],
                        "usageMetadata": usage_meta,
                        "modelVersion": model,
                        "responseId": resp_id
                    });
                    let gemini_body = if source_format == Format::Gemini {
                        inner
                    } else {
                        json!({ "response": inner })
                    };
                    return finalize_non_streaming_body(
                        state,
                        NonStreamFinalize {
                            response_body: gemini_body,
                            provider,
                            model,
                            source_format,
                            target_format: source_format,
                            connection_id,
                            api_key,
                            endpoint,
                            tool_name_map,
                            custom_tool_names,
                            upstream_headers,
                            client_tool,
                            capture_details,
                            latency_ms: started.elapsed().as_millis() as u64,
                            req_headers: req_headers_snapshot,
                            upstream_url: exec_resp.url,
                            skip_usage_buffer: true,
                            provider_stage_logged: true,
                        },
                    );
                }
                return finalize_non_streaming_body(
                    state,
                    NonStreamFinalize {
                        response_body: parsed,
                        provider,
                        model,
                        source_format,
                        target_format: Format::OpenAi,
                        connection_id,
                        api_key,
                        endpoint,
                        tool_name_map,
                        custom_tool_names,
                        upstream_headers,
                        client_tool,
                        capture_details,
                        latency_ms: started.elapsed().as_millis() as u64,
                        req_headers: req_headers_snapshot,
                        upstream_url: exec_resp.url,
                        skip_usage_buffer: false,
                        provider_stage_logged: true,
                    },
                );
            }
            None => error_result(
                502,
                "Invalid SSE response for non-streaming request".to_string(),
                None,
                &upstream_headers,
            ),
        };
    }

    // True non-streaming response
    if !stream {
        let mut provider_stage_logged = false;
        let (response_body, effective_target_format) = if looks_like_sse {
            let sse_text = match read_text_with_idle_timeout(
                exec_resp.response,
                state.config.responses_json_idle_timeout,
            )
            .await
            {
                Ok(t) => t,
                Err(msg) => return error_result(504, msg, None, &upstream_headers),
            };
            if state.config.enable_request_logs {
                write_translator_stage_log(
                    &state.config.data_dir,
                    "5_res_provider.txt",
                    &Value::String(sse_text.clone()),
                );
                provider_stage_logged = true;
            }
            match parse_sse_to_openai_response(&sse_text, &model) {
                Some(parsed) => {
                    if let Some(err) = parsed.get("error") {
                        let status = err
                            .get("status")
                            .and_then(Value::as_u64)
                            .filter(|&s| (400..=599).contains(&s))
                            .map(|s| s as u16)
                            .unwrap_or(502);
                        let msg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("Upstream SSE stream failed")
                            .to_string();
                        return error_result(status, msg, None, &upstream_headers);
                    }
                    // `parse_sse_to_openai_response` always produces OpenAI chat completion shape
                    (parsed, Format::OpenAi)
                }
                None => {
                    return error_result(
                        502,
                        "Invalid SSE response for non-streaming request".to_string(),
                        None,
                        &upstream_headers,
                    );
                }
            }
        } else {
            match exec_resp.response.json::<Value>().await {
                Ok(v) => (v, provider_response_format),
                Err(_) => {
                    return error_result(
                        502,
                        format!("Invalid JSON response from {provider}"),
                        None,
                        &upstream_headers,
                    );
                }
            }
        };

        return finalize_non_streaming_body(
            state,
            NonStreamFinalize {
                response_body,
                provider,
                model,
                source_format,
                target_format: effective_target_format,
                connection_id,
                api_key,
                endpoint,
                tool_name_map,
                custom_tool_names,
                upstream_headers,
                client_tool,
                capture_details,
                latency_ms: started.elapsed().as_millis() as u64,
                req_headers: req_headers_snapshot,
                upstream_url: exec_resp.url,
                skip_usage_buffer: false,
                provider_stage_logged,
            },
        );
    }

    // Streaming response — block HTML/text error pages masquerading as 200
    let is_ndjson_wire = upstream_ct.contains("application/x-ndjson")
        && (registry::transport(&provider)
            .is_some_and(|t| matches!(t.wire_format(), Format::Ollama | Format::CommandCode))
            || matches!(
                provider_response_format,
                Format::Ollama | Format::CommandCode
            ));
    let is_aws_eventstream = upstream_ct.contains("application/vnd.amazon.eventstream")
        || (provider_response_format == Format::Kiro && upstream_ct.contains("eventstream"));
    if !upstream_ct.is_empty()
        && !is_ndjson_wire
        && !is_aws_eventstream
        && !upstream_ct.contains("text/event-stream")
        && !upstream_ct.contains("application/json")
    {
        let status = exec_resp.response.status().as_u16();
        let text = exec_resp.response.text().await.unwrap_or_default();
        let short = sanitize_non_sse_body(&text, &upstream_ct);
        let body = json!({ "error": { "message": format!("[{status}]: {short}") } });
        let resp = json_response(
            status,
            &body,
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
        // Reference `streamingHandler.js` omits `status`/`error`, so `chat.js`
        // returns this sanitized JSON response verbatim without locking the account.
        return ChatCoreResult::Success(resp);
    }

    let enable_stage_logs = state.config.enable_request_logs;
    let stage_log_dir = state.config.data_dir.clone();
    let transformer = build_stream_transformer(StreamBuildArgs {
        provider: &provider,
        source_format,
        target_format: provider_response_format,
        user_agent: &user_agent,
        model: &model,
        body,
        tool_name_map,
        custom_tool_names: custom_tool_names.into_iter().collect(),
        session_id: Some(session_seed),
        connection_id: connection_id.clone(),
        prefeed_bytes: commandcode_prefeed,
        capture_stage_logs: enable_stage_logs,
    });

    let stall_timeout = registry::transport(&provider)
        .and_then(|t| t.stall_timeout_ms)
        .map(Duration::from_millis)
        .unwrap_or(state.config.stream_stall_timeout);

    let db = state.db.clone();
    let live_events = state.live_events.clone();
    let p_clone = provider.clone();
    let m_clone = model.clone();
    let cid_clone = connection_id.clone();
    let key_clone = api_key.clone();
    let ep_clone = endpoint.clone();
    let url_clone = exec_resp.url.clone();

    let on_complete = move |summary: crate::stream::transform::StreamSummary| {
        let _active_guard = pending_guard;
        if enable_stage_logs {
            write_translator_stage_log(
                &stage_log_dir,
                "5_res_provider.txt",
                &Value::String(summary.provider_raw_log.clone()),
            );
            write_translator_stage_log(
                &stage_log_dir,
                "6_res_openai.txt",
                &Value::String(summary.openai_log.clone()),
            );
            write_translator_stage_log(
                &stage_log_dir,
                "7_res_client.txt",
                &Value::String(summary.client_log.clone()),
            );
        }
        let total_ms = started.elapsed().as_millis() as u64;
        let usage_json = Value::Object(summary.usage.clone().unwrap_or_default());
        live_events.push_request_log(LiveRequestLog {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp: chrono::Utc::now().to_rfc3339(),
            provider: p_clone.clone(),
            model: m_clone.clone(),
            connection_id: cid_clone.clone(),
            endpoint: ep_clone.clone(),
            status: 200,
            latency_ms: total_ms,
            ttft_ms: summary.ttft_ms,
            tokens: summary.usage.as_ref().map(|u| Value::Object(u.clone())),
            error: None,
        });
        if let Some(usage) = summary
            .usage
            .as_ref()
            .and_then(canonicalize_and_filter_usage)
        {
            let db_u = db.clone();
            let rec = UsageEntry {
                timestamp: None,
                provider: Some(p_clone.clone()),
                model: Some(m_clone.clone()),
                connection_id: cid_clone.clone(),
                api_key: key_clone,
                endpoint: Some(ep_clone.clone()),
                tokens: usage,
                cost: 0.0,
                status: Some("success".to_string()),
            };
            tokio::spawn(async move {
                let _ = db_u.save_request_usage(rec).await;
            });
        }
        if capture_details {
            let mut item = Map::new();
            item.insert("provider".into(), json!(p_clone));
            item.insert("model".into(), json!(m_clone));
            if let Some(cid) = cid_clone {
                item.insert("connectionId".into(), json!(cid));
            }
            item.insert("status".into(), json!("success"));
            let mut lat = Map::new();
            lat.insert("totalMs".into(), json!(total_ms));
            if let Some(ttft) = summary.ttft_ms {
                lat.insert("ttftMs".into(), json!(ttft));
            }
            item.insert("latency".into(), Value::Object(lat));
            item.insert("tokens".into(), usage_json);
            item.insert(
                "request".into(),
                json!({ "endpoint": ep_clone, "headers": req_headers_snapshot }),
            );
            item.insert("providerRequest".into(), json!({ "url": url_clone }));
            tokio::spawn(async move {
                let _ = db
                    .save_request_detail(item, max_detail_records, max_detail_bytes)
                    .await;
            });
        }
    };

    let stream_body = if is_aws_eventstream {
        pipe_eventstream_response(
            exec_resp.response,
            transformer,
            source_format,
            provider_response_format,
            stall_timeout,
            on_complete,
        )
    } else {
        pipe_sse_response(
            exec_resp.response,
            transformer,
            source_format,
            provider_response_format,
            stall_timeout,
            on_complete,
        )
    };

    let mut resp = Response::new(stream_body);
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    for (k, v) in upstream_headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            h.insert(hn, hv);
        }
    }
    ChatCoreResult::Success(resp)
}

struct StreamBuildArgs<'a> {
    provider: &'a str,
    source_format: Format,
    target_format: Format,
    user_agent: &'a str,
    model: &'a str,
    body: Value,
    tool_name_map: Option<IndexMap<String, String>>,
    custom_tool_names: IndexSet<String>,
    session_id: Option<String>,
    connection_id: Option<String>,
    prefeed_bytes: Vec<u8>,
    capture_stage_logs: bool,
}

fn build_stream_transformer(args: StreamBuildArgs<'_>) -> SseTransformer {
    let ua_lower = args.user_agent.to_ascii_lowercase();
    let is_droid_cli = ua_lower.contains("droid") || ua_lower.contains("codex-cli");
    let is_responses_provider = registry::transport(args.provider)
        .is_some_and(|t| t.wire_format() == Format::OpenAiResponses);
    let needs_codex_translation =
        is_responses_provider && args.target_format == Format::OpenAiResponses && !is_droid_cli;

    if needs_codex_translation {
        let codex_target = match args.source_format {
            Format::OpenAiResponses => Format::OpenAiResponses,
            Format::Claude => Format::Claude,
            Format::Antigravity | Format::Gemini | Format::GeminiCli => Format::Antigravity,
            _ => Format::OpenAi,
        };
        return SseTransformer::new(StreamTransformConfig {
            mode: StreamMode::Translate,
            target_format: Format::OpenAiResponses,
            source_format: codex_target,
            provider: args.provider.to_string(),
            model: args.model.to_string(),
            body: args.body,
            tool_name_map: args.tool_name_map,
            custom_tool_names: args.custom_tool_names,
            session_id: args.session_id,
            connection_id: args.connection_id,
            prefeed_bytes: args.prefeed_bytes,
            capture_stage_logs: args.capture_stage_logs,
        });
    }

    if needs_translation(args.target_format, args.source_format) {
        return SseTransformer::new(StreamTransformConfig {
            mode: StreamMode::Translate,
            target_format: args.target_format,
            source_format: args.source_format,
            provider: args.provider.to_string(),
            model: args.model.to_string(),
            body: args.body,
            tool_name_map: args.tool_name_map,
            custom_tool_names: args.custom_tool_names,
            session_id: args.session_id,
            connection_id: args.connection_id,
            prefeed_bytes: args.prefeed_bytes,
            capture_stage_logs: args.capture_stage_logs,
        });
    }

    SseTransformer::new(StreamTransformConfig {
        mode: StreamMode::Passthrough,
        target_format: args.target_format,
        source_format: args.source_format,
        provider: args.provider.to_string(),
        model: args.model.to_string(),
        body: args.body,
        tool_name_map: args.tool_name_map,
        custom_tool_names: args.custom_tool_names,
        session_id: args.session_id,
        connection_id: args.connection_id,
        prefeed_bytes: args.prefeed_bytes,
        capture_stage_logs: args.capture_stage_logs,
    })
}

struct NonStreamFinalize {
    response_body: Value,
    provider: String,
    model: String,
    source_format: Format,
    target_format: Format,
    connection_id: Option<String>,
    api_key: Option<String>,
    endpoint: String,
    tool_name_map: Option<IndexMap<String, String>>,
    custom_tool_names: Vec<String>,
    upstream_headers: Vec<(String, String)>,
    client_tool: Option<String>,
    capture_details: bool,
    latency_ms: u64,
    req_headers: Map<String, Value>,
    upstream_url: String,
    skip_usage_buffer: bool,
    provider_stage_logged: bool,
}

struct DetailRecordArgs {
    provider: String,
    model: String,
    connection_id: Option<String>,
    status: String,
    latency_ms: u64,
    tokens: Value,
    endpoint: String,
    req_headers: Map<String, Value>,
    upstream_url: String,
    error_message: Option<String>,
}

fn spawn_record_detail(state: &AppState, enabled: bool, args: DetailRecordArgs) {
    state.live_events.push_request_log(LiveRequestLog {
        id: uuid::Uuid::new_v4().to_string(),
        timestamp: chrono::Utc::now().to_rfc3339(),
        provider: args.provider.clone(),
        model: args.model.clone(),
        connection_id: args.connection_id.clone(),
        endpoint: args.endpoint.clone(),
        status: if args.status == "success" { 200 } else { 502 },
        latency_ms: args.latency_ms,
        ttft_ms: None,
        tokens: Some(args.tokens.clone()),
        error: args.error_message.clone(),
    });
    if !enabled {
        return;
    }
    let db = state.db.clone();
    let cfg_max_records = state.config.observability_max_records;
    let cfg_max_bytes = state.config.observability_max_json_size;
    let mut item = Map::new();
    item.insert("provider".into(), json!(args.provider));
    item.insert("model".into(), json!(args.model));
    if let Some(cid) = args.connection_id {
        item.insert("connectionId".into(), json!(cid));
    }
    item.insert("status".into(), json!(args.status));
    item.insert("latency".into(), json!({ "totalMs": args.latency_ms }));
    item.insert("tokens".into(), args.tokens);
    item.insert(
        "request".into(),
        json!({ "endpoint": args.endpoint, "headers": args.req_headers }),
    );
    item.insert(
        "providerRequest".into(),
        json!({ "url": args.upstream_url }),
    );
    if let Some(err) = args.error_message {
        item.insert("response".into(), json!({ "error": err }));
    }
    tokio::spawn(async move {
        let settings = db.get_settings().await.unwrap_or_default();
        let max_records = settings
            .get("observabilityMaxRecords")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(cfg_max_records);
        let max_bytes = settings
            .get("observabilityMaxJsonSize")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(cfg_max_bytes);
        let _ = db.save_request_detail(item, max_records, max_bytes).await;
    });
}

fn finalize_non_streaming_body(state: &AppState, args: NonStreamFinalize) -> ChatCoreResult {
    let raw_body = if matches!(args.provider.as_str(), "cline" | "clinepass") {
        unwrap_cline_envelope(args.response_body)
    } else {
        args.response_body
    };
    if state.config.enable_request_logs && !args.provider_stage_logged {
        write_translator_stage_log(&state.config.data_dir, "5_res_provider.txt", &raw_body);
    }
    let decloaked = decloak_tool_names(raw_body, args.tool_name_map.as_ref());

    // Capture signed Claude thinking blocks & signatures for subsequent tool turns
    if args.provider == "claude" {
        if let Some(content) = decloaked.get("content").and_then(Value::as_array) {
            let model_name = decloaked
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or(&args.model);
            remember_claude_signatures(content, Some(&args.provider), Some(model_name));
            if args.client_tool.as_deref() != Some("claude") {
                store_claude_thinking(
                    content,
                    Some(&args.provider),
                    Some(model_name),
                    args.connection_id.as_deref(),
                );
            }
        }
    }

    // Persist Gemini/Antigravity/Vertex thoughtSignature on non-streaming functionCall turns
    if args.target_format.is_gemini_family() {
        persist_gemini_thought_signatures_from_response(&state.db, &decloaked, &args.model);
    }

    // Extract usage, canonicalize, skip empty 0/0 rows, and persist asynchronously (`requestDetail.js` L119-149)
    let extracted_usage = extract_usage_from_response(&decloaked);
    if let Some(usage) = extracted_usage
        .as_ref()
        .and_then(canonicalize_and_filter_usage)
    {
        let db = state.db.clone();
        let rec = UsageEntry {
            timestamp: None,
            provider: Some(args.provider.clone()),
            model: Some(args.model.clone()),
            connection_id: args.connection_id.clone(),
            api_key: args.api_key.clone(),
            endpoint: Some(args.endpoint.clone()),
            tokens: usage,
            cost: 0.0,
            status: Some("success".to_string()),
        };
        tokio::spawn(async move {
            let _ = db.save_request_usage(rec).await;
        });
    }
    spawn_record_detail(
        state,
        args.capture_details,
        DetailRecordArgs {
            provider: args.provider.clone(),
            model: args.model.clone(),
            connection_id: args.connection_id.clone(),
            status: "success".into(),
            latency_ms: args.latency_ms,
            tokens: Value::Object(extracted_usage.unwrap_or_default()),
            endpoint: args.endpoint.clone(),
            req_headers: args.req_headers,
            upstream_url: args.upstream_url,
            error_message: None,
        },
    );

    let stage6_openai = if state.config.enable_request_logs {
        if args.target_format == Format::OpenAi {
            Some(decloaked.clone())
        } else if args.source_format != Format::OpenAi {
            Some(translate_non_streaming_response(
                decloaked.clone(),
                args.target_format,
                Format::OpenAi,
                None,
            ))
        } else {
            None
        }
    } else {
        None
    };

    let mut translated = if needs_translation(args.target_format, args.source_format) {
        translate_non_streaming_response(
            decloaked,
            args.target_format,
            args.source_format,
            if args.custom_tool_names.is_empty() {
                None
            } else {
                Some(&args.custom_tool_names)
            },
        )
    } else {
        decloaked
    };

    // Restore renamed tool names (OpenCode fingerprint / Claude cloaking) on final client shape
    if let Some(ref map) = args.tool_name_map {
        restore_tool_names_in_response(&mut translated, map);
    }

    let is_claude_msg = args.source_format == Format::Claude
        && translated.get("type").and_then(Value::as_str) == Some("message");
    let is_responses_msg = args.source_format == Format::OpenAiResponses
        && translated.get("object").and_then(Value::as_str) == Some("response");
    let is_gemini_msg = args.source_format.is_gemini_family()
        && (translated.get("candidates").is_some()
            || translated.pointer("/response/candidates").is_some());

    // Fix finish_reason when tool_calls are present
    if let Some(choice) = translated
        .get_mut("choices")
        .and_then(Value::as_array_mut)
        .and_then(|a| a.first_mut())
        .and_then(Value::as_object_mut)
    {
        let has_tools = choice
            .get("message")
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if has_tools && choice.get("finish_reason").and_then(Value::as_str) != Some("tool_calls") {
            choice.insert("finish_reason".into(), json!("tool_calls"));
        }
    }

    if !is_claude_msg && !is_responses_msg && !is_gemini_msg {
        if let Some(obj) = translated.as_object_mut() {
            if !obj.contains_key("object") {
                obj.insert("object".into(), json!("chat.completion"));
            }
            if !obj.contains_key("created") {
                obj.insert("created".into(), json!(chrono::Utc::now().timestamp()));
            }
            obj.remove("prompt_filter_results");
            if let Some(Value::Array(choices)) = obj.get_mut("choices") {
                for choice in choices.iter_mut() {
                    if let Some(cobj) = choice.as_object_mut() {
                        cobj.remove("content_filter_results");
                        if let Some(mobj) = cobj.get_mut("message").and_then(Value::as_object_mut) {
                            let has_content = mobj
                                .get("content")
                                .and_then(Value::as_str)
                                .is_some_and(|s| !s.is_empty());
                            if has_content && mobj.contains_key("reasoning_content") {
                                mobj.remove("reasoning_content");
                            }
                        }
                    }
                }
            }
        }
    }

    if !args.skip_usage_buffer {
        if let Some(usage_val) = translated.get("usage").filter(|v| v.is_object()).cloned() {
            let buffered = add_buffer_to_usage(&usage_val);
            let filtered = filter_usage_for_format(&buffered, args.source_format);
            if let Some(obj) = translated.as_object_mut() {
                obj.insert("usage".into(), filtered);
            }
        }
    }

    if state.config.enable_request_logs {
        let openai_dump = stage6_openai.as_ref().unwrap_or(&translated);
        write_translator_stage_log(&state.config.data_dir, "6_res_openai.txt", openai_dump);
        write_translator_stage_log(&state.config.data_dir, "7_res_client.json", &translated);
    }

    let mut headers = vec![("access-control-allow-origin".to_string(), "*".to_string())];
    headers.extend(args.upstream_headers);
    ChatCoreResult::Success(json_response(200, &translated, &headers))
}

/// Parsed CommandCode NDJSON error event (`parseCommandCodeError` in `open-sse/executors/commandcode.js:80-138`).
pub fn parse_commandcode_error(event: &Value) -> (u16, String, &'static str) {
    let Some(obj_event) = event.as_object() else {
        return (
            503,
            "CommandCode upstream error".to_string(),
            "server_error",
        );
    };
    let err_val = obj_event
        .get("error")
        .or_else(|| obj_event.get("message"))
        .unwrap_or(&Value::Null);
    let mut status_code: Option<u16> = None;
    let mut err_type: &'static str = "server_error";
    let message = if let Some(obj) = err_val.as_object() {
        status_code = obj
            .get("statusCode")
            .or_else(|| obj.get("status"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .and_then(|n| u16::try_from(n).ok());
        if let Some(t) = obj.get("type").and_then(Value::as_str) {
            err_type = match t {
                "rate_limit_error" => "rate_limit_error",
                "authentication_error" => "authentication_error",
                "billing_error" => "billing_error",
                "permission_error" => "permission_error",
                "invalid_request_error" => "invalid_request_error",
                _ => "server_error",
            };
        }
        obj.get("message")
            .or_else(|| obj.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| err_val.to_string())
    } else if let Some(s) = err_val.as_str() {
        s.to_string()
    } else if !err_val.is_null() {
        err_val.to_string()
    } else {
        "unknown".to_string()
    };

    if let Some(top) = obj_event
        .get("statusCode")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .and_then(|n| u16::try_from(n).ok())
    {
        status_code = Some(top);
    }

    let final_status = match status_code {
        Some(s) if (400..=599).contains(&s) => s,
        _ => {
            let lower = message.to_ascii_lowercase();
            if lower.contains("rate limit") || lower.contains("too many requests") {
                err_type = "rate_limit_error";
                429
            } else if lower.contains("unauthorized")
                || lower.contains("invalid api key")
                || lower.contains("authentication")
            {
                err_type = "authentication_error";
                401
            } else if lower.contains("payment required") || lower.contains("billing") {
                err_type = "billing_error";
                402
            } else if lower.contains("quota")
                || lower.contains("forbidden")
                || lower.contains("permission")
            {
                err_type = "permission_error";
                403
            } else if lower.contains("not found") {
                err_type = "invalid_request_error";
                404
            } else {
                err_type = "server_error";
                503
            }
        }
    };

    (final_status, message, err_type)
}

enum CommandCodePeek {
    Ok(Vec<u8>),
    Error { status: u16, message: String },
}

/// Peek initial CommandCode NDJSON frames for `{"type":"error"}` before committing to HTTP 200
/// (`inspectAndWrapCommandCodeResponse` in `open-sse/executors/commandcode.js:140-238`).
async fn peek_commandcode_ndjson(response: &mut reqwest::Response) -> CommandCodePeek {
    let mut raw_bytes: Vec<u8> = Vec::new();
    let mut text_buf = String::new();

    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                raw_bytes.extend_from_slice(&chunk);
                text_buf.push_str(&String::from_utf8_lossy(&chunk));
                let mut stop = false;
                while let Some(nl) = text_buf.find('\n') {
                    let line = text_buf[..nl].trim().to_string();
                    text_buf.drain(..=nl);
                    if line.is_empty() {
                        continue;
                    }
                    let json_str = line
                        .strip_prefix("data:")
                        .map(str::trim)
                        .unwrap_or(line.as_str());
                    if json_str.is_empty() || json_str == "[DONE]" {
                        stop = true;
                        break;
                    }
                    let Ok(event) = serde_json::from_str::<Value>(json_str) else {
                        continue;
                    };
                    match event.get("type").and_then(Value::as_str) {
                        Some("error") => {
                            let (status, message, _) = parse_commandcode_error(&event);
                            return CommandCodePeek::Error { status, message };
                        }
                        Some(
                            "text-delta" | "reasoning-delta" | "tool-input-start" | "tool-call"
                            | "finish" | "finish-step",
                        ) => {
                            stop = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if stop {
                    break;
                }
            }
            Ok(None) => {
                let trimmed = text_buf.trim();
                if !trimmed.is_empty() {
                    let json_str = trimmed
                        .strip_prefix("data:")
                        .map(str::trim)
                        .unwrap_or(trimmed);
                    if let Ok(event) = serde_json::from_str::<Value>(json_str) {
                        if event.get("type").and_then(Value::as_str) == Some("error") {
                            let (status, message, _) = parse_commandcode_error(&event);
                            return CommandCodePeek::Error { status, message };
                        }
                    }
                }
                break;
            }
            Err(_) => break,
        }
    }

    CommandCodePeek::Ok(raw_bytes)
}

/// Fold CommandCode NDJSON frames through `translate_response(CommandCode → OpenAi)` into
/// a single OpenAI `chat.completion` JSON payload (non-streaming support without HTTP 502).
pub fn fold_commandcode_ndjson_to_openai(
    ndjson_text: &str,
    model: &str,
) -> Result<Value, (u16, String)> {
    let mut st = crate::translator::StreamState::new(Format::OpenAi);
    st.model = Some(model.to_string());
    st.target_format = Some(Format::CommandCode);

    let mut sse_buf = String::new();
    for line in ndjson_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let json_str = trimmed
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or(trimmed);
        if json_str.is_empty() || json_str == "[DONE]" {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(json_str) else {
            continue;
        };
        if event.get("type").and_then(Value::as_str) == Some("error") {
            let (status, message, _) = parse_commandcode_error(&event);
            return Err((status, format!("[CommandCode error: {message}]")));
        }
        for chunk in crate::translator::translate_response(
            Format::CommandCode,
            Format::OpenAi,
            Some(event),
            &mut st,
        ) {
            if !chunk.is_null() {
                sse_buf.push_str("data: ");
                sse_buf.push_str(&chunk.to_string());
                sse_buf.push_str("\n\n");
            }
        }
    }
    for chunk in
        crate::translator::translate_response(Format::CommandCode, Format::OpenAi, None, &mut st)
    {
        if !chunk.is_null() {
            sse_buf.push_str("data: ");
            sse_buf.push_str(&chunk.to_string());
            sse_buf.push_str("\n\n");
        }
    }
    parse_sse_to_openai_response(&sse_buf, model)
        .ok_or_else(|| (502, "Invalid NDJSON response from commandcode".to_string()))
}

/// Canonicalize usage tokens (`canonicalizeUsage`) and return `None` when both input and output
/// token counts are zero (`requestDetail.js` L122-149).
fn canonicalize_and_filter_usage(raw: &Map<String, Value>) -> Option<Map<String, Value>> {
    let canon = crate::usage::canonicalize_usage(raw);
    let in_tokens = canon
        .get("prompt_tokens")
        .or_else(|| canon.get("input_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let out_tokens = canon
        .get("completion_tokens")
        .or_else(|| canon.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if in_tokens == 0 && out_tokens == 0 {
        return None;
    }
    Some(canon)
}

/// Restore renamed tool names across OpenAI `choices[].message.tool_calls`, Claude `content[].tool_use`,
/// and Responses `output[].function_call` (`restoreToolNames` in `opencodeFingerprint.js`).
fn restore_tool_names_in_response(body: &mut Value, map: &IndexMap<String, String>) {
    if map.is_empty() {
        return;
    }
    if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
        for choice in choices {
            if let Some(calls) = choice
                .get_mut("message")
                .and_then(|m| m.get_mut("tool_calls"))
                .and_then(Value::as_array_mut)
            {
                for tc in calls {
                    if let Some(f) = tc.get_mut("function").and_then(Value::as_object_mut) {
                        if let Some(name) = f.get("name").and_then(Value::as_str) {
                            if let Some(orig) = map.get(name) {
                                f.insert("name".into(), json!(orig));
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(content) = body.get_mut("content").and_then(Value::as_array_mut) {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("tool_use") {
                if let Some(name) = block.get("name").and_then(Value::as_str) {
                    if let Some(orig) = map.get(name) {
                        if let Some(bo) = block.as_object_mut() {
                            bo.insert("name".into(), json!(orig));
                        }
                    }
                }
            }
        }
    }
    if let Some(output) = body.get_mut("output").and_then(Value::as_array_mut) {
        for item in output {
            if matches!(
                item.get("type").and_then(Value::as_str),
                Some("function_call") | Some("custom_tool_call")
            ) {
                if let Some(name) = item.get("name").and_then(Value::as_str) {
                    if let Some(orig) = map.get(name) {
                        if let Some(io) = item.as_object_mut() {
                            io.insert("name".into(), json!(orig));
                        }
                    }
                }
            }
        }
    }
}

async fn read_text_with_idle_timeout(
    mut response: reqwest::Response,
    idle_timeout: std::time::Duration,
) -> Result<String, String> {
    let mut buf = Vec::new();
    loop {
        match tokio::time::timeout(idle_timeout, response.chunk()).await {
            Ok(Ok(Some(chunk))) => buf.extend_from_slice(&chunk),
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(format!("Upstream stream read error: {e}")),
            Err(_) => {
                return Err(format!(
                    "Upstream SSE idle timeout after {}ms",
                    idle_timeout.as_millis()
                ))
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn apply_refreshed_credentials(creds: &mut Credentials, r: &RefreshedCredentials) {
    if let Some(t) = &r.access_token {
        creds.access_token = Some(t.clone());
    }
    if let Some(t) = &r.refresh_token {
        creds.refresh_token = Some(t.clone());
    }
    if let Some(ct) = &r.copilot_token {
        creds.copilot_token = Some(ct.clone());
        creds
            .provider_specific_data
            .insert("copilotToken".into(), json!(ct.expose()));
    }
    if let Some(exp) = &r.copilot_token_expires_at {
        creds
            .provider_specific_data
            .insert("copilotTokenExpiresAt".into(), json!(exp));
    }
    if let Some(ak) = &r.api_key {
        creds.api_key = Some(ak.clone());
    }
    if !r.psd_updates.is_empty() {
        for (k, v) in &r.psd_updates {
            creds.provider_specific_data.insert(k.clone(), v.clone());
        }
    }
    if let Some(secs) = r.expires_in {
        let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
        creds.expires_at = Some(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    }
}

/// Preserve Gemini-native fields (`stopSequences`, `responseSchema`, `responseMimeType`,
/// `toolConfig`, `safetySettings`) when translating a native Gemini request to OpenAI or
/// another Gemini-family format.
fn preserve_gemini_source_fields(
    source_body: &Value,
    target_body: &mut Value,
    target_format: Format,
    upstream_model: &str,
) {
    match target_format {
        Format::OpenAi => {
            let Some(out_obj) = target_body.as_object_mut() else {
                return;
            };
            if let Some(gen_cfg) = source_body.get("generationConfig") {
                if !out_obj.contains_key("stop") {
                    if let Some(stops) = gen_cfg
                        .get("stopSequences")
                        .and_then(Value::as_array)
                        .filter(|a| !a.is_empty())
                    {
                        out_obj.insert("stop".into(), Value::Array(stops.clone()));
                    }
                }
                if !out_obj.contains_key("response_format") {
                    if let Some(schema) = gen_cfg.get("responseSchema").filter(|v| v.is_object()) {
                        out_obj.insert(
                            "response_format".into(),
                            json!({
                                "type": "json_schema",
                                "json_schema": {
                                    "name": "gemini_response_schema",
                                    "schema": schema
                                }
                            }),
                        );
                    } else if gen_cfg
                        .get("responseMimeType")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.eq_ignore_ascii_case("application/json"))
                    {
                        out_obj.insert("response_format".into(), json!({ "type": "json_object" }));
                    }
                }
            }
            if out_obj.contains_key("tools") && !out_obj.contains_key("tool_choice") {
                if let Some(mode) = source_body
                    .pointer("/toolConfig/functionCallingConfig/mode")
                    .and_then(Value::as_str)
                {
                    let mapped = match mode.to_ascii_uppercase().as_str() {
                        "ANY" => Some(json!("required")),
                        "NONE" => Some(json!("none")),
                        "AUTO" => Some(json!("auto")),
                        _ => None,
                    };
                    if let Some(tc) = mapped {
                        out_obj.insert("tool_choice".into(), tc);
                    }
                }
            }
        }
        Format::Vertex | Format::GeminiCli | Format::Antigravity => {
            if target_format == Format::Antigravity
                && upstream_model.to_ascii_lowercase().contains("claude")
            {
                return;
            }
            let target_req = if target_body.get("request").is_some_and(Value::is_object) {
                target_body
                    .get_mut("request")
                    .and_then(Value::as_object_mut)
            } else {
                target_body.as_object_mut()
            };
            let Some(req_obj) = target_req else {
                return;
            };
            if !req_obj.contains_key("toolConfig") {
                if let Some(tc) = source_body.get("toolConfig") {
                    req_obj.insert("toolConfig".into(), tc.clone());
                }
            }
            if let Some(safety) = source_body
                .get("safetySettings")
                .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
            {
                req_obj.insert("safetySettings".into(), safety.clone());
            }
            if let Some(src_gen) = source_body
                .get("generationConfig")
                .and_then(Value::as_object)
            {
                let dst_gen = req_obj
                    .entry("generationConfig".to_string())
                    .or_insert_with(|| json!({}));
                if let Some(dst_obj) = dst_gen.as_object_mut() {
                    for key in ["stopSequences", "responseSchema", "responseMimeType"] {
                        if !dst_obj.contains_key(key) {
                            if let Some(v) = src_gen.get(key) {
                                dst_obj.insert(key.to_string(), v.clone());
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// Extract and asynchronously persist `thoughtSignature` values from non-streaming
/// Gemini / Antigravity / Vertex `functionCall` response parts into SQLite + RAM.
fn persist_gemini_thought_signatures_from_response(
    db: &crate::db::Db,
    response_body: &Value,
    model: &str,
) {
    let candidates = response_body
        .get("candidates")
        .or_else(|| response_body.pointer("/response/candidates"))
        .and_then(Value::as_array);
    let Some(candidates) = candidates else {
        return;
    };
    for cand in candidates {
        let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let Some(sig) = part
                .get("thoughtSignature")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let Some(fc) = part.get("functionCall") else {
                continue;
            };
            let tool_call_id = fc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    fc.get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(|n| format!("call_{n}"))
                });
            if let Some(id) = tool_call_id {
                crate::translator::formats::gemini::persist_gemini_thought_signature_async(
                    db.clone(),
                    id,
                    sig.to_string(),
                    None,
                    Some(model.to_string()),
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Claude OAuth real account UUID & live CLI version prefetch
// (reference: `open-sse/utils/claudeCloaking.js` & `claudeCliVersion.js`)
// ---------------------------------------------------------------------------

const CLAUDE_ACCOUNT_UUID_TTL_MS: i64 = 12 * 60 * 60 * 1000;
const CLAUDE_ACCOUNT_UUID_RETRY_MS: i64 = 5 * 60 * 1000;
const CLAUDE_ACCOUNT_UUID_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_CLAUDE_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";

const CLAUDE_CLI_NPM_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-code/latest";
const CLAUDE_CLI_DEFAULT_VERSION: &str = "2.1.337";
const CLAUDE_CLI_VERSION_TTL_MS: i64 = 6 * 60 * 60 * 1000;
const CLAUDE_CLI_VERSION_RETRY_MS: i64 = 10 * 60 * 1000;
const CLAUDE_CLI_VERSION_TIMEOUT_MS: u64 = 3_000;

struct CachedAccountUuid {
    uuid: Option<String>,
    expires_at_ms: i64,
}

static CLAUDE_ACCOUNT_UUID_CACHE: LazyLock<Mutex<HashMap<String, CachedAccountUuid>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct CachedCliVersion {
    version: String,
    expires_at_ms: i64,
    in_flight: bool,
}

static CLAUDE_CLI_VERSION_STATE: LazyLock<Mutex<CachedCliVersion>> = LazyLock::new(|| {
    Mutex::new(CachedCliVersion {
        version: CLAUDE_CLI_DEFAULT_VERSION.to_string(),
        expires_at_ms: 0,
        in_flight: false,
    })
});

fn is_official_claude_oauth_provider(provider: &str, credentials: &Credentials) -> bool {
    if provider == "claude" {
        return true;
    }
    if !provider.starts_with("anthropic-compatible-") {
        return false;
    }
    let Some(base_url) = credentials.psd_str("baseUrl").map(str::trim) else {
        return true;
    };
    if base_url.is_empty() {
        return true;
    }
    url::Url::parse(base_url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.eq_ignore_ascii_case("api.anthropic.com"))
        })
        .unwrap_or(false)
}

fn claude_account_cache_key(credentials: &Credentials, token: &str) -> String {
    if let Some(cid) = credentials
        .connection_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        return format!("conn:{cid}");
    }
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    let digest = hex::encode(hasher.finalize());
    let prefix = digest.get(..16).unwrap_or(&digest);
    format!("tok:{prefix}")
}

fn is_valid_semver(v: &str) -> bool {
    let mut parts = v.split('.');
    matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(a), Some(b), Some(c), None)
            if !a.is_empty()
                && !b.is_empty()
                && !c.is_empty()
                && a.bytes().all(|x| x.is_ascii_digit())
                && b.bytes().all(|x| x.is_ascii_digit())
                && c.bytes().all(|x| x.is_ascii_digit())
    )
}

fn compare_semver_gt(a: &str, b: &str) -> bool {
    let parse = |s: &str| -> Option<(u64, u64, u64)> {
        let mut it = s.split('.');
        Some((
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
        ))
    };
    matches!((parse(a), parse(b)), (Some(pa), Some(pb)) if pa > pb)
}

fn current_claude_cli_version_for_ua() -> String {
    if let Ok(env_v) = std::env::var("CLAUDE_CLI_VERSION") {
        let trimmed = env_v.trim();
        if is_valid_semver(trimmed) {
            return trimmed.to_string();
        }
    }
    CLAUDE_CLI_VERSION_STATE
        .lock()
        .map(|g| g.version.clone())
        .unwrap_or_else(|_| CLAUDE_CLI_DEFAULT_VERSION.to_string())
}

/// Non-blocking refresh & injection of the latest `@anthropic-ai/claude-code` CLI version
/// into request-scoped `credentials.provider_specific_data["_claudeCliVersion"]`.
fn prefetch_claude_cli_version(http: &crate::executor::HttpClients, credentials: &mut Credentials) {
    if let Ok(env_v) = std::env::var("CLAUDE_CLI_VERSION") {
        let trimmed = env_v.trim();
        if is_valid_semver(trimmed) {
            credentials
                .provider_specific_data
                .insert("_claudeCliVersion".into(), json!(trimmed));
            return;
        }
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let (cached_version, should_fetch) = match CLAUDE_CLI_VERSION_STATE.lock() {
        Ok(mut st) => {
            let v = st.version.clone();
            let fetch = !st.in_flight && now_ms >= st.expires_at_ms;
            if fetch {
                st.in_flight = true;
            }
            (v, fetch)
        }
        Err(_) => (CLAUDE_CLI_DEFAULT_VERSION.to_string(), false),
    };

    credentials
        .provider_specific_data
        .insert("_claudeCliVersion".into(), json!(cached_version));

    if !should_fetch {
        return;
    }

    let client = http.client_for(CLAUDE_CLI_NPM_URL, Some(credentials)).ok();
    tokio::spawn(async move {
        let mut fetched: Option<String> = None;
        if let Some(c) = client {
            let resp = tokio::time::timeout(
                Duration::from_millis(CLAUDE_CLI_VERSION_TIMEOUT_MS),
                c.get(CLAUDE_CLI_NPM_URL)
                    .header("accept", "application/json")
                    .send(),
            )
            .await;
            if let Ok(Ok(r)) = resp {
                if r.status().is_success() {
                    if let Ok(body) = r.json::<Value>().await {
                        if let Some(v) = body
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| is_valid_semver(s))
                        {
                            fetched = Some(v.to_string());
                        }
                    }
                }
            }
        }
        let done_ms = chrono::Utc::now().timestamp_millis();
        if let Ok(mut st) = CLAUDE_CLI_VERSION_STATE.lock() {
            st.in_flight = false;
            if let Some(v) = fetched {
                if compare_semver_gt(&v, CLAUDE_CLI_DEFAULT_VERSION) {
                    st.version = v;
                }
                st.expires_at_ms = done_ms + CLAUDE_CLI_VERSION_TTL_MS;
            } else {
                st.expires_at_ms = done_ms + CLAUDE_CLI_VERSION_RETRY_MS;
            }
        }
    });
}

/// Resolve and cache the real Anthropic OAuth `account.uuid` via
/// `GET https://api.anthropic.com/api/oauth/profile` and attach it to the
/// request-scoped `credentials.provider_specific_data["_claudeAccountUuid"]`
/// so Claude cloaking builds `metadata.user_id` with the real account UUID
/// (falling back cleanly to deterministic UUID derivation on failure).
pub(crate) async fn prefetch_claude_account_uuid(
    http: &crate::executor::HttpClients,
    credentials: &mut Credentials,
) {
    let profile_url = registry::registry()
        .providers
        .get("claude")
        .and_then(|p| p.extra.get("usage"))
        .and_then(|u| u.get("profileUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_CLAUDE_PROFILE_URL);
    prefetch_claude_account_uuid_from(http, credentials, profile_url).await;
}

async fn prefetch_claude_account_uuid_from(
    http: &crate::executor::HttpClients,
    credentials: &mut Credentials,
    profile_url: &str,
) {
    if credentials
        .psd_str("_claudeAccountUuid")
        .is_some_and(|s| !s.trim().is_empty())
    {
        return;
    }
    let Some(token) = credentials
        .token()
        .filter(|t| t.contains("sk-ant-oat"))
        .map(str::to_string)
    else {
        return;
    };

    let cache_key = claude_account_cache_key(credentials, &token);
    let now_ms = chrono::Utc::now().timestamp_millis();

    let cached_hit = CLAUDE_ACCOUNT_UUID_CACHE.lock().ok().and_then(|map| {
        map.get(&cache_key)
            .filter(|entry| entry.expires_at_ms > now_ms)
            .map(|entry| entry.uuid.clone())
    });
    if let Some(hit) = cached_hit {
        if let Some(uuid) = hit {
            credentials
                .provider_specific_data
                .insert("_claudeAccountUuid".into(), json!(uuid));
        }
        return;
    }

    let Ok(client) = http.client_for(profile_url, Some(credentials)) else {
        return;
    };
    let ua = format!(
        "claude-cli/{} (external, cli)",
        current_claude_cli_version_for_ua()
    );
    let resp = tokio::time::timeout(
        Duration::from_millis(CLAUDE_ACCOUNT_UUID_TIMEOUT_MS),
        client
            .get(profile_url)
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header(header::USER_AGENT, ua)
            .header(header::ACCEPT, "application/json")
            .send(),
    )
    .await;

    let mut resolved_uuid: Option<String> = None;
    if let Ok(Ok(r)) = resp {
        if r.status().is_success() {
            if let Ok(payload) = r.json::<Value>().await {
                resolved_uuid = payload
                    .pointer("/account/uuid")
                    .or_else(|| payload.get("account_uuid"))
                    .or_else(|| payload.get("uuid"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
            }
        }
    }

    let done_ms = chrono::Utc::now().timestamp_millis();
    let ttl = if resolved_uuid.is_some() {
        CLAUDE_ACCOUNT_UUID_TTL_MS
    } else {
        CLAUDE_ACCOUNT_UUID_RETRY_MS
    };
    if let Ok(mut map) = CLAUDE_ACCOUNT_UUID_CACHE.lock() {
        if map.len() > 256 {
            map.retain(|_, v| v.expires_at_ms > done_ms);
        }
        map.insert(
            cache_key,
            CachedAccountUuid {
                uuid: resolved_uuid.clone(),
                expires_at_ms: done_ms + ttl,
            },
        );
    }

    if let Some(uuid) = resolved_uuid {
        credentials
            .provider_specific_data
            .insert("_claudeAccountUuid".into(), json!(uuid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commandcode_error_mapping_matches_reference() {
        let (st, msg, _) = parse_commandcode_error(&json!({
            "type": "error",
            "error": "Rate limit exceeded"
        }));
        assert_eq!(st, 429);
        assert_eq!(msg, "Rate limit exceeded");

        let (st2, _, _) = parse_commandcode_error(&json!({
            "type": "error",
            "error": "Invalid API key"
        }));
        assert_eq!(st2, 401);

        let (st3, _, _) = parse_commandcode_error(&json!({
            "type": "error",
            "error": { "message": "Billing required", "statusCode": 402 }
        }));
        assert_eq!(st3, 402);

        let (st4, _, _) = parse_commandcode_error(&json!({
            "type": "error",
            "error": "Quota forbidden"
        }));
        assert_eq!(st4, 403);

        let (st5, _, _) = parse_commandcode_error(&json!({
            "type": "error",
            "error": "Model not found"
        }));
        assert_eq!(st5, 404);
    }

    #[test]
    fn commandcode_ndjson_folds_to_openai_json_and_surfaces_errors() {
        let ndjson = concat!(
            "{\"type\":\"reasoning-delta\",\"text\":\"thinking...\"}\n",
            "{\"type\":\"text-delta\",\"text\":\"Hello \"}\n",
            "{\"type\":\"text-delta\",\"text\":\"world\"}\n",
            "{\"type\":\"finish-step\",\"finishReason\":\"stop\"}\n",
            "{\"type\":\"finish\",\"totalUsage\":{\"inputTokens\":12,\"outputTokens\":5}}\n"
        );
        let folded = fold_commandcode_ndjson_to_openai(ndjson, "deepseek/deepseek-v4-pro").unwrap();
        assert_eq!(folded["object"], json!("chat.completion"));
        assert_eq!(
            folded["choices"][0]["message"]["content"],
            json!("Hello world")
        );
        assert_eq!(
            folded["choices"][0]["message"]["reasoning_content"],
            json!("thinking...")
        );
        assert_eq!(folded["usage"]["prompt_tokens"], json!(12));
        assert_eq!(folded["usage"]["completion_tokens"], json!(5));

        let err_ndjson = "{\"type\":\"error\",\"error\":\"Too many requests\"}\n";
        let err =
            fold_commandcode_ndjson_to_openai(err_ndjson, "deepseek/deepseek-v4-pro").unwrap_err();
        assert_eq!(err.0, 429);
        assert!(err.1.contains("Too many requests"));
    }
}

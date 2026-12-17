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
use std::collections::HashSet;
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
    } = args;

    let started = std::time::Instant::now();
    let capture_details = enable_observability || state.config.enable_request_logs;
    let settings_obs = state.db.get_settings().await.unwrap_or_default();
    let max_detail_records: usize = settings_obs
        .get("observabilityMaxRecords")
        .and_then(Value::as_u64)
        .filter(|&n| n > 0)
        .map(|n| n as usize)
        .unwrap_or(state.config.observability_max_records);
    let max_detail_bytes: usize = settings_obs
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

    let client_requested_streaming = body.get("stream") == Some(&Value::Bool(true))
        || matches!(
            source_format,
            Format::Antigravity | Format::Gemini | Format::GeminiCli
        );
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
                }
                strip_continuity_fields(&mut res.body);
                (res.body, res.tool_name_map, res.custom_tool_names)
            }
            Err(TranslateError::InlineData(msg)) | Err(TranslateError::Invalid(msg)) => {
                return error_result(400, msg, None, &[]);
            }
        }
    };

    dedupe_tools(&mut translated_body, client_tool.as_deref(), &model);

    let final_format = if passthrough {
        source_format
    } else {
        target_format
    };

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
            // Antigravity bare 429 RESOURCE_EXHAUSTED recovery: move systemInstruction into user turn
            let err_text = exec_resp.response.text().await.unwrap_or_default();
            if is_antigravity_prompt_rejection(429, &err_text) {
                if let Some(moved) = move_system_instruction_to_contents(&translated_body) {
                    tracing::warn!(provider = %provider, model = %model, "antigravity prompt rejected; retrying with systemInstruction moved into user turn");
                    match executor
                        .execute(
                            &state.http,
                            &state.config,
                            ExecuteRequest {
                                model: &model,
                                body: moved,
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
                            forwarded = upstream_response_headers(retry_res.response.headers());
                            let retry_text = retry_res.response.text().await.unwrap_or_default();
                            if is_antigravity_prompt_rejection(retry_status, &retry_text) {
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

    // Clear previous error state on success
    if connection_id.is_some() {
        let db = state.db.clone();
        let creds_clone = credentials.clone();
        let m = model.clone();
        tokio::spawn(async move {
            let _ = clear_account_error(&db, &creds_clone, Some(&m)).await;
        });
    }

    let upstream_headers = upstream_response_headers(exec_resp.response.headers());
    let upstream_ct = exec_resp
        .response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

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
                    let text_content = parsed
                        .pointer("/choices/0/message/content")
                        .and_then(Value::as_str)
                        .unwrap_or("");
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
                    let gemini_wrapped = json!({
                        "response": {
                            "candidates": [{
                                "content": { "role": "model", "parts": [{ "text": text_content }] },
                                "finishReason": "STOP",
                                "index": 0
                            }],
                            "usageMetadata": {
                                "promptTokenCount": in_tokens,
                                "candidatesTokenCount": out_tokens,
                                "totalTokenCount": in_tokens + out_tokens
                            },
                            "modelVersion": model,
                            "responseId": resp_id
                        }
                    });
                    return finalize_non_streaming_body(
                        state,
                        NonStreamFinalize {
                            response_body: gemini_wrapped,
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

    if !is_claude_msg && !is_responses_msg {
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

    let mut headers = vec![("access-control-allow-origin".to_string(), "*".to_string())];
    headers.extend(args.upstream_headers);
    ChatCoreResult::Success(json_response(200, &translated, &headers))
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

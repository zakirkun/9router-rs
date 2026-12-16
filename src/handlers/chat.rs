//! Top-level chat entry handler (`POST /v1/chat/completions`, `/v1/messages`, `/v1/responses`)
//! (reference: `src/sse/handlers/chat.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, unavailable_response, upstream_response_headers};
use crate::formats::detect_format_by_endpoint;
use crate::handlers::bypass::handle_bypass_request;
use crate::handlers::chat_core::{handle_chat_core, ChatCoreArgs, ChatCoreResult};
use crate::routing::combo::{handle_combo_chat, normalize_sticky_limit};
use crate::routing::credentials::{mark_account_unavailable, CredentialLookup};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::{get_combo_models, get_model_info};
use crate::state::AppState;
use crate::translator::formats::claude::classify_claude_error;
use crate::types::RawHeaders;
use crate::util::strip_model_context_marker;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;

const MAX_COMBO_DEPTH: usize = 8;

/// Axum handler for OpenAI chat completions, Claude messages, and OpenAI Responses endpoints.
pub async fn handle_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    handle_chat_body(&state, &headers, uri.path(), uri.query(), body).await
}

/// Core entry point accepting an already-parsed JSON body (reused by `/v1beta/models/*`).
pub async fn handle_chat_body(
    state: &AppState,
    headers: &HeaderMap,
    endpoint: &str,
    query: Option<&str>,
    mut body: Value,
) -> Response {
    // Strip Claude Code `[1m]` context marker before model/combo resolution
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (original_model, context_marker) = strip_model_context_marker(&raw_model);
    if context_marker.is_some() {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!(original_model));
        }
    }

    let api_key = extract_client_api_key(headers, query);
    let settings = state.db.get_settings().await.unwrap_or_default();

    if settings.require_api_key() {
        let Some(ref key) = api_key else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    if original_model.is_empty() {
        return error_response(400, "Missing model", &[]);
    }

    // Per-key access control before bypass/combo/credential lookup
    let mut key_ctx = match get_key_access_context(&state.db, headers, query).await {
        Ok(c) => c,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    if let Some(ctx) = key_ctx.as_mut() {
        match ctx.enforce(&state.db, &original_model).await {
            Ok(Some(denied)) => return denied,
            Ok(None) => {}
            Err(e) => return error_response(500, &e.to_string(), &[]),
        }
    }

    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cc_filter_naming = settings.cc_filter_naming();

    // Bypass warmup/skip/naming requests before combo rotation
    if let Some(bypass) =
        handle_bypass_request(&body, &original_model, &user_agent, cc_filter_naming)
    {
        return bypass;
    }

    // Apply global custom prompt from SQLite settings when enabled
    if settings.get("customPromptEnabled") == Some(&Value::Bool(true)) {
        if let Some(prompt) = settings
            .str_key("customPrompt")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            apply_global_custom_prompt(&mut body, prompt);
        }
    }

    let raw_headers = header_map_to_raw(headers);
    let req_ctx = ChatRequestMeta {
        endpoint: endpoint.to_string(),
        user_agent,
        api_key,
        raw_headers,
    };

    if let Ok(Some(combo_models)) = get_combo_models(&state.db, &original_model).await {
        return run_combo(state, &body, &original_model, &combo_models, &req_ctx, 0).await;
    }

    handle_single_model_chat(state, body, original_model, &req_ctx, 0).await
}

struct ChatRequestMeta {
    endpoint: String,
    user_agent: String,
    api_key: Option<String>,
    raw_headers: RawHeaders,
}

fn run_combo<'a>(
    state: &'a AppState,
    body: &'a Value,
    combo_name: &'a str,
    combo_models: &'a [String],
    meta: &'a ChatRequestMeta,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
    Box::pin(async move {
        if depth >= MAX_COMBO_DEPTH {
            return error_response(400, "Combo nesting depth exceeded", &[]);
        }
        let settings = state.db.get_settings().await.unwrap_or_default();
        let combo_strategy = settings
            .get("comboStrategies")
            .and_then(|v| v.get(combo_name))
            .and_then(|v| v.get("fallbackStrategy"))
            .and_then(Value::as_str)
            .or_else(|| settings.get("comboStrategy").and_then(Value::as_str))
            .unwrap_or("fallback")
            .to_string();
        let sticky_limit = normalize_sticky_limit(settings.get("comboStickyRoundRobinLimit"));

        handle_combo_chat(
            &state.combo_rotation,
            combo_name,
            combo_models,
            &combo_strategy,
            sticky_limit,
            move |seat_model| {
                let b = body.clone();
                handle_single_model_chat(state, b, seat_model, meta, depth + 1)
            },
        )
        .await
    })
}

fn handle_single_model_chat<'a>(
    state: &'a AppState,
    body: Value,
    model_str: String,
    meta: &'a ChatRequestMeta,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
    Box::pin(async move {
        let model_info = match get_model_info(&state.db, &model_str).await {
            Ok(i) => i,
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let Some(provider) = model_info.provider else {
            if let Ok(Some(nested_models)) = get_combo_models(&state.db, &model_str).await {
                return run_combo(state, &body, &model_str, &nested_models, meta, depth).await;
            }
            return error_response(400, "Invalid model format", &[]);
        };
        let model = model_info.model;

        let mut excluded: HashSet<String> = HashSet::new();
        let mut last_error: Option<String> = None;
        let mut last_status: Option<u16> = None;
        let mut last_headers: Vec<(String, String)> = Vec::new();

        loop {
            let lookup = match state
                .credentials
                .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
                .await
            {
                Ok(l) => l,
                Err(e) => return error_response(500, &e.to_string(), &[]),
            };

            let creds = match lookup {
                CredentialLookup::Found(c) => *c,
                CredentialLookup::AllRateLimited {
                    retry_after_ms,
                    retry_after_human,
                    last_error: db_err,
                    ..
                } => {
                    let msg = last_error
                        .or(db_err)
                        .unwrap_or_else(|| "Unavailable".to_string());
                    return unavailable_response(
                        503,
                        &format!("[{provider}/{model}] {msg}"),
                        retry_after_ms,
                        &retry_after_human,
                        &last_headers,
                    );
                }
                CredentialLookup::None => {
                    if excluded.is_empty() {
                        return error_response(
                            404,
                            &format!("No active credentials for provider: {provider}"),
                            &[],
                        );
                    }
                    return error_response(
                        last_status.unwrap_or(503),
                        last_error.as_deref().unwrap_or("All accounts unavailable"),
                        &last_headers,
                    );
                }
            };

            let conn_id = creds.connection_id.clone().unwrap_or_default();
            let settings = state.db.get_settings().await.unwrap_or_default();
            let provider_thinking = settings
                .get("providerThinking")
                .and_then(|v| v.get(&provider))
                .cloned();
            let provider_overrides = settings
                .get("providerOverrides")
                .and_then(|v| v.get(&provider))
                .and_then(Value::as_object)
                .cloned();

            let mut call_body = body.clone();
            if let Some(obj) = call_body.as_object_mut() {
                obj.insert("model".into(), json!(format!("{provider}/{model}")));
            }
            let source_override = detect_format_by_endpoint(&meta.endpoint, &call_body);

            let res = handle_chat_core(
                state,
                ChatCoreArgs {
                    body: call_body,
                    provider: provider.clone(),
                    model: model.clone(),
                    credentials: creds,
                    raw_headers: meta.raw_headers.clone(),
                    endpoint: meta.endpoint.clone(),
                    user_agent: meta.user_agent.clone(),
                    api_key: meta.api_key.clone(),
                    cc_filter_naming: settings.cc_filter_naming(),
                    source_format_override: source_override,
                    provider_thinking,
                    provider_overrides,
                },
            )
            .await;

            match res {
                ChatCoreResult::Success(resp) => return resp,
                ChatCoreResult::Error {
                    status,
                    error,
                    resets_at_ms,
                    headers: err_headers,
                    response,
                } => {
                    let claude_err = if provider == "claude" {
                        classify_claude_error(status, &error, Some(&err_headers))
                    } else {
                        None
                    };
                    if claude_err.as_ref().is_some_and(|c| c.request_scoped) {
                        return response;
                    }
                    let effective_reset =
                        resets_at_ms.or_else(|| claude_err.and_then(|c| c.resets_at_ms));
                    let should_fallback = if !conn_id.is_empty() && conn_id != "noauth" {
                        mark_account_unavailable(
                            &state.db,
                            &conn_id,
                            status,
                            &error,
                            Some(&provider),
                            Some(&model),
                            effective_reset,
                        )
                        .await
                        .map(|(fb, _)| fb)
                        .unwrap_or(false)
                    } else {
                        false
                    };
                    if should_fallback {
                        tracing::warn!(
                            provider = %provider,
                            connection_id = %conn_id,
                            status,
                            "account unavailable; falling back to next account"
                        );
                        excluded.insert(conn_id);
                        last_error = Some(error);
                        last_status = Some(status);
                        last_headers = upstream_response_headers(&err_headers);
                        continue;
                    }
                    return response;
                }
            }
        }
    })
}

fn header_map_to_raw(headers: &HeaderMap) -> RawHeaders {
    let mut out = RawHeaders::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    out
}

/// Prepend `settings.customPrompt` into OpenAI `messages`, Claude `system`,
/// Responses `instructions`, or Gemini `systemInstruction` payloads.
fn apply_global_custom_prompt(body: &mut Value, prompt: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if obj.contains_key("contents") {
        // Gemini native format
        let entry = obj
            .entry("systemInstruction".to_string())
            .or_insert_with(|| json!({ "parts": [] }));
        if let Some(parts) = entry.get_mut("parts").and_then(Value::as_array_mut) {
            parts.insert(0, json!({ "text": prompt }));
        }
        return;
    }
    if obj.contains_key("input") && !obj.contains_key("messages") {
        // Responses API format
        let existing = obj
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let next = if existing.is_empty() {
            prompt.to_string()
        } else {
            format!("{prompt}\n\n{existing}")
        };
        obj.insert("instructions".into(), json!(next));
        return;
    }
    if obj.contains_key("system")
        || obj.contains_key("max_tokens") && !obj.contains_key("stream_options")
    {
        if let Some(sys) = obj.get_mut("system") {
            match sys {
                Value::String(s) => {
                    *s = if s.trim().is_empty() {
                        prompt.to_string()
                    } else {
                        format!("{prompt}\n\n{s}")
                    };
                    return;
                }
                Value::Array(arr) => {
                    arr.insert(0, json!({ "type": "text", "text": prompt }));
                    return;
                }
                _ => {}
            }
        }
    }
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        msgs.insert(0, json!({ "role": "system", "content": prompt }));
    }
}

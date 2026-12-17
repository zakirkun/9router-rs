//! Native Gemini `/v1beta/models/*` endpoint adapter
//! (reference: `src/app/api/v1beta/models/[...path]/route.js`).

use crate::error::json_response;
use crate::handlers::chat::handle_chat_body;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "stop" | "tool_calls" => "STOP",
        "length" => "MAX_TOKENS",
        "content_filter" => "SAFETY",
        _ => "STOP",
    }
}

fn parse_model_and_action(path: &str) -> (String, bool) {
    let trimmed = path.trim_start_matches('/');
    let stream = trimmed.contains(":streamGenerateContent");
    let clean = trimmed
        .replace(":streamGenerateContent", "")
        .replace(":generateContent", "");
    (clean, stream)
}

fn convert_gemini_to_internal(gemini_body: &Value, model: &str, stream: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    if let Some(sys_parts) = gemini_body
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)
    {
        let text = sys_parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            messages.push(json!({ "role": "system", "content": text }));
        }
    }
    if let Some(contents) = gemini_body.get("contents").and_then(Value::as_array) {
        for content in contents {
            let role = if content.get("role").and_then(Value::as_str) == Some("model") {
                "assistant"
            } else {
                "user"
            };
            let text = content
                .get("parts")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            messages.push(json!({ "role": role, "content": text }));
        }
    }

    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    out.insert("messages".into(), Value::Array(messages));
    out.insert("stream".into(), json!(stream));
    if let Some(gen_cfg) = gemini_body.get("generationConfig") {
        if let Some(v) = gen_cfg.get("maxOutputTokens") {
            out.insert("max_tokens".into(), v.clone());
        }
        if let Some(v) = gen_cfg.get("temperature") {
            out.insert("temperature".into(), v.clone());
        }
        if let Some(v) = gen_cfg.get("topP") {
            out.insert("top_p".into(), v.clone());
        }
    }
    Value::Object(out)
}

fn transform_openai_sse_to_gemini_sse(upstream: Response, model: String) -> Response {
    if !upstream.status().is_success() {
        return upstream;
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let mut body_stream = upstream.into_body().into_data_stream();

    tokio::spawn(async move {
        let mut buf = String::new();
        while let Some(chunk_res) = body_stream.next().await {
            let Ok(chunk) = chunk_res else { break };
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = buf.find('\n') {
                let line = buf[..nl].trim_end_matches('\r').to_string();
                buf.drain(..=nl);
                if let Some(frame) = convert_openai_sse_line_to_gemini(&line, &model) {
                    if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                        return;
                    }
                }
            }
        }
        if !buf.trim().is_empty() {
            if let Some(frame) = convert_openai_sse_line_to_gemini(buf.trim(), &model) {
                let _ = tx.send(Ok(Bytes::from(frame))).await;
            }
        }
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

fn convert_openai_sse_line_to_gemini(line: &str, model: &str) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let parsed: Value = serde_json::from_str(data).ok()?;
    let choice = parsed.get("choices")?.as_array()?.first()?;
    let delta = choice.get("delta");
    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);

    let mut parts = Vec::new();
    if let Some(rc) = delta
        .and_then(|d| d.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(json!({ "text": rc, "thought": true }));
    }
    if let Some(c) = delta
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(json!({ "text": c }));
    }
    if parts.is_empty() && finish_reason.is_none() {
        return None;
    }
    if parts.is_empty() {
        parts.push(json!({ "text": "" }));
    }

    let mut candidate = Map::new();
    candidate.insert("content".into(), json!({ "role": "model", "parts": parts }));
    candidate.insert("index".into(), json!(0));
    if let Some(fr) = finish_reason {
        candidate.insert("finishReason".into(), json!(map_finish_reason(fr)));
    }

    let mut chunk = Map::new();
    chunk.insert(
        "candidates".into(),
        Value::Array(vec![Value::Object(candidate)]),
    );

    if finish_reason.is_some() {
        if let Some(usage) = parsed.get("usage") {
            let mut um = Map::new();
            um.insert(
                "promptTokenCount".into(),
                json!(usage
                    .get("prompt_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)),
            );
            um.insert(
                "candidatesTokenCount".into(),
                json!(usage
                    .get("completion_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)),
            );
            um.insert(
                "totalTokenCount".into(),
                json!(usage
                    .get("total_tokens")
                    .and_then(Value::as_i64)
                    .unwrap_or(0)),
            );
            if let Some(rt) = usage
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
            {
                um.insert("thoughtsTokenCount".into(), json!(rt));
            }
            chunk.insert("usageMetadata".into(), Value::Object(um));
            chunk.insert(
                "modelVersion".into(),
                json!(parsed.get("model").and_then(Value::as_str).unwrap_or(model)),
            );
        }
    }

    Some(format!("data: {}\r\n\r\n", Value::Object(chunk)))
}

async fn convert_openai_response_to_gemini(upstream: Response, model: &str) -> Response {
    if !upstream.status().is_success() {
        return upstream;
    }
    let status = upstream.status().as_u16();
    let bytes = upstream
        .into_body()
        .collect()
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return json_response(
            status,
            &json!({ "error": { "message": "Invalid response body" } }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    };
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    if body.get("candidates").is_some() {
        return json_response(200, &body, &cors);
    }
    if body.get("error").is_some() {
        return json_response(status, &body, &cors);
    }
    let Some(choice) = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return json_response(200, &body, &cors);
    };
    let message = choice.get("message");
    let mut parts = Vec::new();
    if let Some(rc) = message
        .and_then(|m| m.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(json!({ "text": rc, "thought": true }));
    }
    let text = message
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    parts.push(json!({ "text": text }));

    let finish_reason = map_finish_reason(
        choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop"),
    );

    let mut out = Map::new();
    out.insert(
        "candidates".into(),
        json!([{
            "content": { "role": "model", "parts": parts },
            "finishReason": finish_reason,
            "index": 0,
        }]),
    );
    out.insert(
        "modelVersion".into(),
        json!(body.get("model").and_then(Value::as_str).unwrap_or(model)),
    );
    if let Some(usage) = body.get("usage") {
        let mut um = Map::new();
        um.insert(
            "promptTokenCount".into(),
            json!(usage
                .get("prompt_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0)),
        );
        um.insert(
            "candidatesTokenCount".into(),
            json!(usage
                .get("completion_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0)),
        );
        um.insert(
            "totalTokenCount".into(),
            json!(usage
                .get("total_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(0)),
        );
        if let Some(rt) = usage
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .and_then(Value::as_i64)
            .filter(|&v| v > 0)
        {
            um.insert("thoughtsTokenCount".into(), json!(rt));
        }
        out.insert("usageMetadata".into(), Value::Object(um));
    }

    json_response(200, &Value::Object(out), &cors)
}

fn normalize_gemini_native_model(model: &str) -> String {
    model
        .trim_start_matches("models/")
        .trim_start_matches("gemini/")
        .to_string()
}

fn is_valid_gemini_native_model(model_id: &str) -> bool {
    !model_id.is_empty()
        && model_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-'))
}

fn is_gemini_native_tts_request(model: &str, body: &Value) -> bool {
    if model.contains('/') && !model.starts_with("gemini/") && !model.starts_with("models/") {
        return false;
    }
    let has_audio = body
        .pointer("/generationConfig/responseModalities")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("AUDIO")))
        });
    if has_audio {
        return true;
    }
    let model_id = normalize_gemini_native_model(model);
    let reg = crate::registry::registry();
    let in_gemini = reg.provider_models.get("gemini").is_some_and(|list| {
        list.iter()
            .any(|m| m.id == model_id && m.kind_or_default() == "tts")
    });
    let in_tts_group = reg
        .provider_models
        .get("gemini-tts-models")
        .is_some_and(|list| list.iter().any(|m| m.id == model_id));
    in_gemini || in_tts_group
}

fn extract_gemini_client_key(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(tok) = auth.strip_prefix("Bearer ") {
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    if let Some(k) = headers.get("x-goog-api-key").and_then(|v| v.to_str().ok()) {
        if !k.is_empty() {
            return Some(k.to_string());
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "key" && !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn build_gemini_native_url(query: Option<&str>, model_id: &str, action: &str) -> String {
    let base =
        format!("https://generativelanguage.googleapis.com/v1beta/models/{model_id}{action}");
    let Some(q) = query else { return base };
    let filtered: Vec<&str> = q
        .split('&')
        .filter(|pair| {
            !pair.is_empty()
                && pair
                    .split_once('=')
                    .map(|(k, _)| k != "key")
                    .unwrap_or(true)
        })
        .collect();
    if filtered.is_empty() {
        base
    } else {
        format!("{base}?{}", filtered.join("&"))
    }
}

async fn forward_gemini_native_request(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body: &Value,
    model: &str,
    action: &str,
) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.require_api_key() {
        let Some(api_key) = extract_gemini_client_key(headers, query) else {
            return json_response(
                401,
                &json!({ "error": { "message": "Missing API key" } }),
                &cors,
            );
        };
        if !state.db.validate_api_key(&api_key).await.unwrap_or(false) {
            return json_response(
                401,
                &json!({ "error": { "message": "Invalid API key" } }),
                &cors,
            );
        }
    }

    let model_id = normalize_gemini_native_model(model);
    if !is_valid_gemini_native_model(&model_id) {
        return json_response(
            400,
            &json!({ "error": { "message": "Invalid model" } }),
            &cors,
        );
    }

    if let Ok(Some(mut key_ctx)) =
        crate::routing::key_access::get_key_access_context(&state.db, headers, query).await
    {
        if let Ok(Some(denied)) = key_ctx
            .enforce_resolved(&state.db, model, "gemini", &model_id)
            .await
        {
            return denied;
        }
    }

    let mut excluded = std::collections::HashSet::new();
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    let upstream_url = build_gemini_native_url(query, &model_id, action);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json");
    let body_text = serde_json::to_string(body).unwrap_or_else(|_| "{}".into());

    loop {
        let lookup = state
            .credentials
            .get_provider_credentials(&state.db, "gemini", &excluded, Some(&model_id))
            .await;
        let creds = match lookup {
            Ok(crate::routing::credentials::CredentialLookup::Found(c)) => *c,
            Ok(crate::routing::credentials::CredentialLookup::AllRateLimited {
                last_error: le,
                last_error_code,
                ..
            }) => {
                let status = last_status.or(last_error_code).unwrap_or(503);
                let msg = last_error
                    .or(le)
                    .unwrap_or_else(|| "No active credentials for provider: gemini".into());
                return json_response(status, &json!({ "error": { "message": msg } }), &cors);
            }
            _ => {
                let status = last_status.unwrap_or(503);
                let msg = last_error
                    .unwrap_or_else(|| "No active credentials for provider: gemini".into());
                return json_response(status, &json!({ "error": { "message": msg } }), &cors);
            }
        };

        let auth_hdr = if let Some(k) = creds.api_key_str() {
            ("x-goog-api-key", k.to_string())
        } else if let Some(t) = creds.access_token_str() {
            ("authorization", format!("Bearer {t}"))
        } else {
            return json_response(
                404,
                &json!({ "error": { "message": "No Gemini API key configured" } }),
                &cors,
            );
        };

        let client = match state.http.client_for(&upstream_url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => {
                return json_response(502, &json!({ "error": { "message": e } }), &cors);
            }
        };

        let resp_res = tokio::time::timeout(
            state.config.fetch_connect_timeout,
            client
                .post(&upstream_url)
                .header(header::CONTENT_TYPE, content_type)
                .header(auth_hdr.0, auth_hdr.1)
                .body(body_text.clone())
                .send(),
        )
        .await;

        let upstream = match resp_res {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let status = if e.is_timeout() { 504 } else { 502 };
                let msg = e.to_string();
                let cid = creds.connection_id.as_deref().unwrap_or("");
                let (should_fb, _) = crate::routing::credentials::mark_account_unavailable(
                    &state.db,
                    cid,
                    status,
                    &msg,
                    Some("gemini"),
                    Some(&model_id),
                    None,
                )
                .await
                .unwrap_or((false, 0));
                if should_fb && !cid.is_empty() {
                    excluded.insert(cid.to_string());
                    last_error = Some(msg);
                    last_status = Some(status);
                    continue;
                }
                return json_response(status, &json!({ "error": { "message": msg } }), &cors);
            }
            Err(_) => {
                let status = 504;
                let msg = "Gemini native request timed out".to_string();
                let cid = creds.connection_id.as_deref().unwrap_or("");
                let (should_fb, _) = crate::routing::credentials::mark_account_unavailable(
                    &state.db,
                    cid,
                    status,
                    &msg,
                    Some("gemini"),
                    Some(&model_id),
                    None,
                )
                .await
                .unwrap_or((false, 0));
                if should_fb && !cid.is_empty() {
                    excluded.insert(cid.to_string());
                    last_error = Some(msg);
                    last_status = Some(status);
                    continue;
                }
                return json_response(status, &json!({ "error": { "message": msg } }), &cors);
            }
        };

        let up_status = upstream.status().as_u16();
        let up_headers = upstream.headers().clone();
        if upstream.status().is_success() {
            let _ = crate::routing::credentials::clear_account_error(
                &state.db,
                &creds,
                Some(&model_id),
            )
            .await;
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::from_u16(up_status).unwrap_or(StatusCode::OK);
            for (k, v) in up_headers.iter() {
                let name = k.as_str();
                if matches!(
                    name,
                    "content-encoding" | "content-length" | "transfer-encoding"
                ) {
                    continue;
                }
                resp.headers_mut().append(k.clone(), v.clone());
            }
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            return resp;
        }

        let err_text = upstream.text().await.unwrap_or_default();
        let cid = creds.connection_id.as_deref().unwrap_or("");
        let (should_fb, _) = crate::routing::credentials::mark_account_unavailable(
            &state.db,
            cid,
            up_status,
            &err_text,
            Some("gemini"),
            Some(&model_id),
            None,
        )
        .await
        .unwrap_or((false, 0));
        if should_fb && !cid.is_empty() {
            excluded.insert(cid.to_string());
            last_error = Some(err_text);
            last_status = Some(up_status);
            continue;
        }
        let mut resp = Response::new(Body::from(err_text));
        *resp.status_mut() = StatusCode::from_u16(up_status).unwrap_or(StatusCode::BAD_GATEWAY);
        for (k, v) in up_headers.iter() {
            let name = k.as_str();
            if matches!(
                name,
                "content-encoding" | "content-length" | "transfer-encoding"
            ) {
                continue;
            }
            resp.headers_mut().append(k.clone(), v.clone());
        }
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        return resp;
    }
}

/// `POST /v1beta/models/{*path}` and `/api/v1beta/models/{*path}`.
pub async fn handle_gemini_native(
    State(state): State<AppState>,
    Path(path): Path<String>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let Ok(gemini_body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "error": { "message": "Invalid JSON body", "code": 400 } }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    };
    let (model, stream) = parse_model_and_action(&path);
    let action = if stream {
        ":streamGenerateContent"
    } else {
        ":generateContent"
    };

    if is_gemini_native_tts_request(&model, &gemini_body) {
        return forward_gemini_native_request(
            &state,
            &headers,
            uri.query(),
            &gemini_body,
            &model,
            action,
        )
        .await;
    }

    let internal_body = convert_gemini_to_internal(&gemini_body, &model, stream);
    let resp = handle_chat_body(
        &state,
        &headers,
        "/v1/chat/completions",
        uri.query(),
        internal_body,
    )
    .await;
    if stream {
        transform_openai_sse_to_gemini_sse(resp, model)
    } else {
        convert_openai_response_to_gemini(resp, &model).await
    }
}

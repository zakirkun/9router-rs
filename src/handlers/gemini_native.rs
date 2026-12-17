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

    // Direct Gemini Native TTS/AUDIO passthrough (`responseModalities` includes `"AUDIO"`)
    let wants_audio = gemini_body
        .pointer("/generationConfig/responseModalities")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|m| m.as_str().is_some_and(|s| s.eq_ignore_ascii_case("AUDIO")))
        });
    if wants_audio {
        if let Ok(info) = crate::routing::model::get_model_info(&state.db, &model).await {
            let prov = info.provider.unwrap_or_else(|| "gemini".to_string());
            let clean_model = info.model;
            if let Ok(crate::routing::credentials::CredentialLookup::Found(creds)) = state
                .credentials
                .get_provider_credentials(
                    &state.db,
                    &prov,
                    &std::collections::HashSet::new(),
                    Some(&clean_model),
                )
                .await
            {
                if let Some(tok) = creds.token() {
                    let url = format!(
                        "https://generativelanguage.googleapis.com/v1beta/models/{clean_model}:generateContent?key={tok}"
                    );
                    if let Ok(client) = state.http.client_for(&url, Some(&creds)) {
                        if let Ok(Ok(up)) = tokio::time::timeout(
                            state.config.fetch_connect_timeout,
                            client.post(&url).json(&gemini_body).send(),
                        )
                        .await
                        {
                            let st = up.status().as_u16();
                            let v: Value = up.json().await.unwrap_or_else(|_| json!({}));
                            return json_response(
                                st,
                                &v,
                                &[("access-control-allow-origin".to_string(), "*".to_string())],
                            );
                        }
                    }
                }
            }
        }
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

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
use std::collections::BTreeMap;
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeminiAction {
    GenerateContent,
    StreamGenerateContent,
    CountTokens,
}

impl GeminiAction {
    const fn as_str(self) -> &'static str {
        match self {
            GeminiAction::GenerateContent => ":generateContent",
            GeminiAction::StreamGenerateContent => ":streamGenerateContent",
            GeminiAction::CountTokens => ":countTokens",
        }
    }
}

fn map_finish_reason(reason: &str) -> &'static str {
    match reason {
        "stop" | "tool_calls" => "STOP",
        "length" => "MAX_TOKENS",
        "content_filter" => "SAFETY",
        _ => "STOP",
    }
}

fn parse_model_and_action(path: &str) -> (String, GeminiAction) {
    let trimmed = path.trim_start_matches('/');
    if let Some(model) = trimmed.strip_suffix(":streamGenerateContent") {
        return (model.to_string(), GeminiAction::StreamGenerateContent);
    }
    if let Some(model) = trimmed.strip_suffix(":generateContent") {
        return (model.to_string(), GeminiAction::GenerateContent);
    }
    if let Some(model) = trimmed.strip_suffix(":countTokens") {
        return (model.to_string(), GeminiAction::CountTokens);
    }
    if trimmed.contains(":streamGenerateContent") {
        return (
            trimmed.replace(":streamGenerateContent", ""),
            GeminiAction::StreamGenerateContent,
        );
    }
    if trimmed.contains(":countTokens") {
        return (
            trimmed.replace(":countTokens", ""),
            GeminiAction::CountTokens,
        );
    }
    (
        trimmed.replace(":generateContent", ""),
        GeminiAction::GenerateContent,
    )
}

/// Preserve the full native Gemini payload (`contents` with `inlineData`, `fileData`,
/// `functionCall`, `functionResponse`, `thought`/`thoughtSignature`, `systemInstruction`,
/// `tools`, `toolConfig`, `generationConfig` incl. `thinkingConfig`/`stopSequences`/
/// `responseSchema`, `safetySettings`, etc.) and attach routing metadata (`model`, `stream`)
/// so `handle_chat_body` routes with `Format::Gemini`.
pub(crate) fn prepare_gemini_native_request_body(
    gemini_body: &Value,
    model: &str,
    stream: bool,
) -> Value {
    let mut out = gemini_body.as_object().cloned().unwrap_or_default();
    if !matches!(out.get("contents"), Some(Value::Array(_))) {
        out.insert("contents".into(), Value::Array(Vec::new()));
    }
    out.insert("model".into(), json!(model));
    out.insert("stream".into(), json!(stream));
    Value::Object(out)
}

fn parse_data_uri(uri: &str) -> Option<(String, String)> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    if !meta.ends_with(";base64") {
        return None;
    }
    let mime = meta.strip_suffix(";base64").unwrap_or("image/png");
    let mime = if mime.is_empty() { "image/png" } else { mime };
    Some((mime.to_string(), data.to_string()))
}

fn openai_image_value_to_gemini_part(img: &Value) -> Option<Value> {
    let url = img
        .get("image_url")
        .and_then(|u| u.get("url").or(Some(u)))
        .and_then(Value::as_str)
        .or_else(|| img.get("url").and_then(Value::as_str))?;
    if let Some((mime, data)) = parse_data_uri(url) {
        return Some(json!({
            "inlineData": {
                "mimeType": mime,
                "data": data
            }
        }));
    }
    Some(json!({
        "fileData": {
            "mimeType": "image/png",
            "fileUri": url
        }
    }))
}

fn parse_tool_arguments(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => Value::Object(map),
        Ok(other) => json!({ "value": other }),
        Err(_) => json!({ "raw": raw }),
    }
}

fn build_gemini_usage_metadata(usage: &Value) -> Value {
    let prompt_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total_tokens = usage
        .get("total_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(prompt_tokens + completion_tokens);

    let mut um = Map::new();
    um.insert("promptTokenCount".into(), json!(prompt_tokens));
    um.insert("candidatesTokenCount".into(), json!(completion_tokens));
    um.insert("totalTokenCount".into(), json!(total_tokens));

    if let Some(rt) = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        um.insert("thoughtsTokenCount".into(), json!(rt));
    }
    if let Some(cached) = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        um.insert("cachedContentTokenCount".into(), json!(cached));
    }
    Value::Object(um)
}

#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct GeminiSseAdapterState {
    pending_tool_calls: BTreeMap<usize, PendingToolCall>,
}

impl GeminiSseAdapterState {
    fn drain_tool_call_parts(&mut self) -> Vec<Value> {
        let pending = std::mem::take(&mut self.pending_tool_calls);
        let mut parts = Vec::new();
        for (_, tc) in pending {
            if tc.name.is_empty() && tc.arguments.is_empty() {
                continue;
            }
            let mut fc = Map::new();
            if let Some(id) = tc.id.filter(|s| !s.is_empty()) {
                fc.insert("id".into(), json!(id));
            }
            fc.insert("name".into(), json!(tc.name));
            fc.insert("args".into(), parse_tool_arguments(&tc.arguments));
            parts.push(json!({ "functionCall": Value::Object(fc) }));
        }
        parts
    }
}

fn transform_sse_to_gemini_sse(upstream: Response, model: String) -> Response {
    if !upstream.status().is_success() {
        return upstream;
    }
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let mut body_stream = upstream.into_body().into_data_stream();

    tokio::spawn(async move {
        let mut buf = String::new();
        let mut adapter = GeminiSseAdapterState::default();
        while let Some(chunk_res) = body_stream.next().await {
            let Ok(chunk) = chunk_res else { break };
            buf.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = buf.find('\n') {
                let line = buf
                    .get(..nl)
                    .unwrap_or_default()
                    .trim_end_matches('\r')
                    .to_string();
                buf.drain(..=nl);
                if let Some(frame) = convert_sse_line_to_gemini(&line, &model, &mut adapter) {
                    if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                        return;
                    }
                }
            }
        }
        if !buf.trim().is_empty() {
            if let Some(frame) = convert_sse_line_to_gemini(buf.trim(), &model, &mut adapter) {
                let _ = tx.send(Ok(Bytes::from(frame))).await;
            }
        }
        // Flush any accumulated tool calls if stream closed without an explicit finish_reason chunk.
        let leftover = adapter.drain_tool_call_parts();
        if !leftover.is_empty() {
            let chunk = json!({
                "candidates": [{
                    "content": { "role": "model", "parts": leftover },
                    "finishReason": "STOP",
                    "index": 0
                }],
                "modelVersion": model
            });
            let _ = tx
                .send(Ok(Bytes::from(format!("data: {chunk}\r\n\r\n"))))
                .await;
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

fn convert_sse_line_to_gemini(
    line: &str,
    model: &str,
    state: &mut GeminiSseAdapterState,
) -> Option<String> {
    let data = line.strip_prefix("data:")?.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let parsed: Value = serde_json::from_str(data).ok()?;

    // 1. Native Gemini SSE chunk pass-through (preserves inlineData, functionCall,
    //    thought/thoughtSignature, groundingMetadata, usageMetadata verbatim).
    if parsed.get("candidates").is_some() {
        return Some(format!("data: {parsed}\r\n\r\n"));
    }

    // 2. Cloud Code / Antigravity wrapped Gemini SSE chunk: unwrap `{ "response": { "candidates": ... } }`.
    if let Some(inner) = parsed
        .get("response")
        .filter(|r| r.get("candidates").is_some())
    {
        return Some(format!("data: {inner}\r\n\r\n"));
    }

    // 3. OpenAI SSE chunk → native Gemini SSE chunk.
    let choice = parsed.get("choices")?.as_array()?.first()?;
    let delta = choice.get("delta");
    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);

    // Accumulate incremental OpenAI `delta.tool_calls` fragments until finish_reason.
    if let Some(tcs) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for (pos, tc) in tcs.iter().enumerate() {
            let idx = tc
                .get("index")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(pos);
            let entry = state.pending_tool_calls.entry(idx).or_default();
            if let Some(id) = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                entry.id = Some(id.to_string());
            }
            if let Some(func) = tc.get("function") {
                if let Some(name) = func
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if entry.name.is_empty() || !entry.name.ends_with(name) {
                        entry.name.push_str(name);
                    }
                }
                if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                    entry.arguments.push_str(args);
                }
            }
        }
    }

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
    if let Some(imgs) = delta
        .and_then(|d| d.get("images"))
        .and_then(Value::as_array)
    {
        for img in imgs {
            if let Some(part) = openai_image_value_to_gemini_part(img) {
                parts.push(part);
            }
        }
    }
    if finish_reason.is_some() {
        parts.extend(state.drain_tool_call_parts());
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
            chunk.insert("usageMetadata".into(), build_gemini_usage_metadata(usage));
            chunk.insert(
                "modelVersion".into(),
                json!(parsed.get("model").and_then(Value::as_str).unwrap_or(model)),
            );
        }
    }

    Some(format!("data: {}\r\n\r\n", Value::Object(chunk)))
}

fn convert_json_value_to_gemini(body: Value, model: &str) -> Value {
    // 1. Native Gemini JSON pass-through.
    if body.get("candidates").is_some() {
        return body;
    }
    // 2. Cloud Code / Antigravity envelope unwrap.
    if let Some(inner) = body
        .get("response")
        .filter(|r| r.get("candidates").is_some())
        .cloned()
    {
        return inner;
    }
    if body.get("error").is_some() {
        return body;
    }
    let Some(choice) = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return body;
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
    match message.and_then(|m| m.get("content")) {
        Some(Value::String(s)) if !s.is_empty() => {
            parts.push(json!({ "text": s }));
        }
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Some(t) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    parts.push(json!({ "text": t }));
                } else if let Some(img_part) = openai_image_value_to_gemini_part(item) {
                    parts.push(img_part);
                }
            }
        }
        _ => {}
    }
    if let Some(imgs) = message
        .and_then(|m| m.get("images"))
        .and_then(Value::as_array)
    {
        for img in imgs {
            if let Some(part) = openai_image_value_to_gemini_part(img) {
                parts.push(part);
            }
        }
    }
    if let Some(tcs) = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for tc in tcs {
            let func = tc.get("function");
            let name = func
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.is_empty() {
                continue;
            }
            let args = match func.and_then(|f| f.get("arguments")) {
                Some(Value::String(raw)) => parse_tool_arguments(raw),
                Some(Value::Object(map)) => Value::Object(map.clone()),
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
        out.insert("usageMetadata".into(), build_gemini_usage_metadata(usage));
    }
    Value::Object(out)
}

async fn convert_response_to_gemini(upstream: Response, model: &str) -> Response {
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
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
        return json_response(
            status,
            &json!({ "error": { "message": "Invalid response body" } }),
            &cors,
        );
    };
    if body.get("error").is_some() {
        return json_response(status, &body, &cors);
    }
    let out = convert_json_value_to_gemini(body, model);
    json_response(200, &out, &cors)
}

fn count_gemini_value_chars(value: Option<&Value>) -> (usize, u64) {
    match value {
        None | Some(Value::Null) => (0, 0),
        Some(Value::String(s)) => (s.encode_utf16().count(), 0),
        Some(Value::Number(n)) => (n.to_string().len(), 0),
        Some(Value::Bool(b)) => (if *b { 4 } else { 5 }, 0),
        Some(Value::Array(arr)) => arr.iter().fold((0usize, 0u64), |(c, m), item| {
            let (ic, im) = count_gemini_value_chars(Some(item));
            (c.saturating_add(ic), m.saturating_add(im))
        }),
        Some(Value::Object(obj)) => {
            // Avoid counting raw base64 inlineData strings as 1 token per 4 base64 chars;
            // estimate Gemini media parts conservatively (~258 tokens per inline/file part).
            if obj.contains_key("inlineData") || obj.contains_key("fileData") {
                return (0, 258);
            }
            obj.iter().fold((0usize, 0u64), |(c, m), (k, v)| {
                let (vc, vm) = count_gemini_value_chars(Some(v));
                (
                    c.saturating_add(k.encode_utf16().count())
                        .saturating_add(vc),
                    m.saturating_add(vm),
                )
            })
        }
    }
}

fn estimate_gemini_total_tokens(body: &Value) -> u64 {
    let target = body.get("generateContentRequest").unwrap_or(body);
    let mut total_chars = 0usize;
    let mut media_tokens = 0u64;
    for key in ["systemInstruction", "contents", "tools"] {
        let (c, m) = count_gemini_value_chars(target.get(key));
        total_chars = total_chars.saturating_add(c);
        media_tokens = media_tokens.saturating_add(m);
    }
    (total_chars.div_ceil(4) as u64).saturating_add(media_tokens)
}

async fn handle_gemini_count_tokens(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    model: &str,
    gemini_body: &Value,
) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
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
    if let Ok(Some(mut key_ctx)) =
        crate::routing::key_access::get_key_access_context(&state.db, headers, query).await
    {
        if let Ok(Some(denied)) = key_ctx.enforce(&state.db, model).await {
            return denied;
        }
    }
    let total_tokens = estimate_gemini_total_tokens(gemini_body);
    json_response(200, &json!({ "totalTokens": total_tokens }), &cors)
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
    let (model, action) = parse_model_and_action(&path);

    if action == GeminiAction::CountTokens {
        return handle_gemini_count_tokens(&state, &headers, uri.query(), &model, &gemini_body)
            .await;
    }

    let stream = action == GeminiAction::StreamGenerateContent;

    if is_gemini_native_tts_request(&model, &gemini_body) {
        return forward_gemini_native_request(
            &state,
            &headers,
            uri.query(),
            &gemini_body,
            &model,
            action.as_str(),
        )
        .await;
    }

    let native_body = prepare_gemini_native_request_body(&gemini_body, &model, stream);
    let resp = handle_chat_body(&state, &headers, uri.path(), uri.query(), native_body).await;
    if stream {
        transform_sse_to_gemini_sse(resp, model)
    } else {
        convert_response_to_gemini(resp, &model).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::{detect_format, Format};
    use crate::translator::{translate_request, RequestCtx, TranslateRequestArgs};

    #[test]
    fn native_gemini_request_preserves_multimodal_tools_thinking_and_safety_through_format_gemini()
    {
        let input = json!({
            "systemInstruction": {
                "parts": [{ "text": "You are an image and tool assistant." }]
            },
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        { "text": "Inspect this diagram and check weather." },
                        { "inlineData": { "mimeType": "image/png", "data": "iVBORw0KGgo=" } },
                        { "fileData": { "mimeType": "application/pdf", "fileUri": "gs://bucket/spec.pdf" } }
                    ]
                },
                {
                    "role": "model",
                    "parts": [
                        { "text": "Checking weather...", "thought": true, "thoughtSignature": "sig-abc" },
                        { "functionCall": { "id": "fc_1", "name": "get_weather", "args": { "city": "Tokyo" } } }
                    ]
                },
                {
                    "role": "user",
                    "parts": [
                        { "functionResponse": { "id": "fc_1", "name": "get_weather", "response": { "result": { "tempC": 22 } } } }
                    ]
                }
            ],
            "tools": [{
                "functionDeclarations": [{
                    "name": "get_weather",
                    "description": "Lookup weather",
                    "parameters": {
                        "type": "object",
                        "properties": { "city": { "type": "string" } },
                        "required": ["city"]
                    }
                }]
            }],
            "toolConfig": {
                "functionCallingConfig": { "mode": "AUTO" }
            },
            "generationConfig": {
                "temperature": 0.2,
                "maxOutputTokens": 4096,
                "stopSequences": ["END_TURN"],
                "responseMimeType": "application/json",
                "responseSchema": { "type": "object", "properties": { "summary": { "type": "string" } } },
                "thinkingConfig": { "thinkingBudget": 2048, "includeThoughts": true }
            },
            "safetySettings": [
                { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "BLOCK_NONE" }
            ]
        });

        let prepared = prepare_gemini_native_request_body(&input, "gemini/gemini-2.5-pro", false);
        assert_eq!(detect_format(&prepared), Format::Gemini);
        assert_eq!(prepared["model"], json!("gemini/gemini-2.5-pro"));
        assert_eq!(prepared["stream"], json!(false));

        // 1. Native Gemini target: 100% lossless preservation across Format::Gemini -> Format::Gemini
        let native_translated = translate_request(
            prepared.clone(),
            TranslateRequestArgs {
                source: Format::Gemini,
                target: Format::Gemini,
                model: "gemini-2.5-pro",
                stream: false,
                strip_list: &[],
                ctx: RequestCtx::new(Some("gemini")),
            },
        )
        .unwrap();
        assert_eq!(
            native_translated.body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            json!("image/png")
        );
        assert_eq!(
            native_translated.body["contents"][0]["parts"][2]["fileData"]["fileUri"],
            json!("gs://bucket/spec.pdf")
        );
        assert_eq!(
            native_translated.body["contents"][1]["parts"][0]["thoughtSignature"],
            json!("sig-abc")
        );
        assert_eq!(
            native_translated.body["contents"][1]["parts"][1]["functionCall"]["name"],
            json!("get_weather")
        );
        assert_eq!(
            native_translated.body["contents"][2]["parts"][0]["functionResponse"]["id"],
            json!("fc_1")
        );
        assert_eq!(
            native_translated.body["tools"][0]["functionDeclarations"][0]["name"],
            json!("get_weather")
        );
        assert_eq!(
            native_translated.body["toolConfig"]["functionCallingConfig"]["mode"],
            json!("AUTO")
        );
        assert_eq!(
            native_translated.body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            json!(2048)
        );
        assert_eq!(
            native_translated.body["generationConfig"]["stopSequences"],
            json!(["END_TURN"])
        );
        assert_eq!(
            native_translated.body["generationConfig"]["responseSchema"]["type"],
            json!("object")
        );
        assert_eq!(
            native_translated.body["safetySettings"][0]["threshold"],
            json!("BLOCK_NONE")
        );

        // 2. Translated OpenAI target: preserves inlineData image, functionCall/functionResponse, and tools
        let openai_translated = translate_request(
            prepared,
            TranslateRequestArgs {
                source: Format::Gemini,
                target: Format::OpenAi,
                model: "gpt-4o",
                stream: false,
                strip_list: &[],
                ctx: RequestCtx::new(Some("openai")),
            },
        )
        .unwrap();
        let msgs = openai_translated.body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], json!("system"));
        assert_eq!(
            msgs[1]["content"][1]["image_url"]["url"],
            json!("data:image/png;base64,iVBORw0KGgo=")
        );
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["name"],
            json!("get_weather")
        );
        assert_eq!(msgs[3]["role"], json!("tool"));
        assert_eq!(msgs[3]["tool_call_id"], json!("fc_1"));
        assert_eq!(
            openai_translated.body["tools"][0]["function"]["name"],
            json!("get_weather")
        );
    }

    #[test]
    fn gemini_sse_and_json_adapters_support_native_passthrough_and_openai_tool_calls() {
        let mut state = GeminiSseAdapterState::default();

        // Native Gemini chunk passes through intact (including inlineData / thoughtSignature)
        let native_line = r#"data: {"candidates":[{"content":{"role":"model","parts":[{"inlineData":{"mimeType":"image/png","data":"AA=="},"thoughtSignature":"sig-1"}]},"index":0}]}"#;
        let out = convert_sse_line_to_gemini(native_line, "gemini-2.5-pro", &mut state).unwrap();
        assert!(out.contains("inlineData") && out.contains("sig-1"));

        // Antigravity wrapped chunk unwraps cleanly
        let wrapped_line = r#"data: {"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"index":0}]}}"#;
        let out = convert_sse_line_to_gemini(wrapped_line, "gemini-2.5-pro", &mut state).unwrap();
        assert!(out.starts_with("data: {\"candidates\""));

        // OpenAI streaming tool_calls fragments accumulate and flush on finish_reason
        let tc_part1 = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"lookup","arguments":"{\"q\":"}}]},"finish_reason":null}]}"#;
        assert!(convert_sse_line_to_gemini(tc_part1, "gpt-4o", &mut state).is_none());
        let tc_part2 = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"rust\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15,"completion_tokens_details":{"reasoning_tokens":2}}}"#;
        let out = convert_sse_line_to_gemini(tc_part2, "gpt-4o", &mut state).unwrap();
        let parsed: Value =
            serde_json::from_str(out.trim().strip_prefix("data:").unwrap().trim()).unwrap();
        assert_eq!(
            parsed["candidates"][0]["content"]["parts"][0]["functionCall"],
            json!({"id": "call_1", "name": "lookup", "args": {"q": "rust"}})
        );
        assert_eq!(parsed["usageMetadata"]["thoughtsTokenCount"], json!(2));

        // Non-streaming OpenAI tool_calls JSON converts to Gemini functionCall
        let json_out = convert_json_value_to_gemini(
            json!({
                "model": "gpt-4o",
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "reasoning_content": "thinking...",
                        "tool_calls": [{
                            "id": "call_9",
                            "type": "function",
                            "function": { "name": "sum", "arguments": "{\"a\":1,\"b\":2}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            }),
            "gpt-4o",
        );
        assert_eq!(
            json_out["candidates"][0]["content"]["parts"][0],
            json!({"text": "thinking...", "thought": true})
        );
        assert_eq!(
            json_out["candidates"][0]["content"]["parts"][1]["functionCall"],
            json!({"id": "call_9", "name": "sum", "args": {"a": 1, "b": 2}})
        );

        // Action parsing includes :countTokens
        assert_eq!(
            parse_model_and_action("gemini/gemini-2.5-pro:countTokens"),
            ("gemini/gemini-2.5-pro".into(), GeminiAction::CountTokens)
        );
        assert!(
            estimate_gemini_total_tokens(&json!({
                "contents": [{ "role": "user", "parts": [{ "text": "Hello Gemini" }] }]
            })) > 0
        );
    }
}

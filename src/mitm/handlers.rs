//! MITM IDE interception handlers for Antigravity, Copilot, Kiro (with full
//! AWS EventStream binary framing), and Cursor (with ConnectRPC/protobuf
//! decoding and alias resolution)
//! (reference: `src/mitm/handlers/{base,antigravity,copilot,kiro,cursor}.js`).

use crate::mitm::config::{get_mapped_model_from_cache, MitmTool};
use flate2::read::GzDecoder;
use futures_util::StreamExt;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::header::{HeaderName, HeaderValue};
use hyper::{HeaderMap, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// Boxed HTTP response body used throughout the native MITM server.
pub type MitmBoxBody = BoxBody<Bytes, std::io::Error>;
/// Hyper HTTP response returned by MITM handlers and passthrough.
pub type MitmResponse = Response<MitmBoxBody>;

const INTERNAL_REQUEST_HEADER: &str = "x-request-source";
const INTERNAL_REQUEST_VALUE: &str = "local";
const MAX_CONNECT_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

const STRIP_ROUTER_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "content-type",
    "authorization",
    "keep-alive",
    "upgrade",
    "proxy-connection",
    "te",
];

/// Build a buffered HTTP response with status, content-type, and body bytes.
pub fn full_response(
    status: StatusCode,
    content_type: &str,
    body: impl Into<Bytes>,
) -> MitmResponse {
    let mut resp = Response::new(
        Full::new(body.into())
            .map_err(|never| match never {})
            .boxed(),
    );
    *resp.status_mut() = status;
    if let Ok(hv) = HeaderValue::from_str(content_type) {
        resp.headers_mut().insert(hyper::header::CONTENT_TYPE, hv);
    }
    resp
}

/// Build a JSON HTTP response.
pub fn json_response(status: StatusCode, payload: &Value) -> MitmResponse {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    full_response(status, "application/json", bytes)
}

/// Build a streaming HTTP response backed by an `mpsc` frame channel.
pub fn stream_response(
    status: StatusCode,
    headers: HeaderMap,
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
) -> MitmResponse {
    let body = BodyExt::boxed(StreamBody::new(ReceiverStream::new(rx)));
    let mut resp = Response::new(body);
    *resp.status_mut() = status;
    *resp.headers_mut() = headers;
    resp
}

/// Shared forwarder to the local 9Router gateway (`handlers/base.js`).
#[derive(Clone)]
pub struct RouterForwarder {
    router_base_url: String,
    api_key: String,
    client: reqwest::Client,
}

impl RouterForwarder {
    pub fn new(router_base_url: String, api_key: String) -> Result<Self, String> {
        let base = router_base_url.trim().trim_end_matches('/').to_string();
        let effective_base = if base.is_empty() {
            "http://localhost:20128".to_string()
        } else {
            base
        };
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .build()
            .map_err(|e| format!("failed to build MITM router HTTP client: {e}"))?;
        Ok(Self {
            router_base_url: effective_base,
            api_key,
            client,
        })
    }

    /// Forward a JSON body to `<router_base_url><path>` with `x-request-source: local`
    /// and `Authorization: Bearer <api_key>` (`fetchRouter` in `handlers/base.js`).
    pub async fn fetch_router(
        &self,
        body: &Value,
        path: &str,
        client_headers: &HeaderMap,
    ) -> Result<reqwest::Response, String> {
        let url = format!("{}{}", self.router_base_url, path);
        let mut req = self.client.post(&url);

        for (k, v) in client_headers {
            let name = k.as_str().to_ascii_lowercase();
            if name.starts_with(':') || STRIP_ROUTER_HEADERS.contains(&name.as_str()) {
                continue;
            }
            if let Ok(val_str) = v.to_str() {
                req = req.header(k.as_str(), val_str);
            }
        }

        req = req
            .header("content-type", "application/json")
            .header(INTERNAL_REQUEST_HEADER, INTERNAL_REQUEST_VALUE);

        if !self.api_key.is_empty() {
            req = req.header("authorization", format!("Bearer {}", self.api_key));
        }

        let payload = serde_json::to_vec(body)
            .map_err(|e| format!("failed to serialize router body: {e}"))?;

        req.body(payload)
            .send()
            .await
            .map_err(|e| format!("router request to {url} failed: {e}"))
    }
}

/// Pipe a `reqwest::Response` stream back to the IDE client (`pipeSSE` in `handlers/base.js`).
pub fn pipe_sse_response(router_res: reqwest::Response) -> MitmResponse {
    let status = StatusCode::from_u16(router_res.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let ct = router_res
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let mut headers = HeaderMap::new();
    if let Ok(hv) = HeaderValue::from_str(&ct) {
        headers.insert(hyper::header::CONTENT_TYPE, hv);
    }
    headers.insert(
        hyper::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    if ct.contains("text/event-stream") {
        headers.insert(
            HeaderName::from_static("x-accel-buffering"),
            HeaderValue::from_static("no"),
        );
    }

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    tokio::spawn(async move {
        let mut byte_stream = router_res.bytes_stream();
        while let Some(item) = byte_stream.next().await {
            match item {
                Ok(chunk) => {
                    if !chunk.is_empty() && tx.send(Ok(Frame::data(chunk))).await.is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    break;
                }
            }
        }
    });

    stream_response(status, headers, rx)
}

// ══════════════════════════════════════════════════════════════════════════════
// 1. Antigravity Handler (`handlers/antigravity.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Intercept an Antigravity Gemini/CloudCode request, swap `body.model` if
/// present, forward to `/v1/chat/completions`, and stream back SSE/JSON.
pub async fn intercept_antigravity(
    forwarder: &RouterForwarder,
    req_url: &str,
    client_headers: &HeaderMap,
    body_bytes: &[u8],
    mapped_model: &str,
) -> MitmResponse {
    let is_stream = req_url.contains(":streamGenerateContent");
    let result: Result<MitmResponse, String> = async {
        let mut body: Value = serde_json::from_slice(body_bytes)
            .map_err(|e| format!("invalid antigravity JSON body: {e}"))?;
        if let Some(obj) = body.as_object_mut() {
            if obj
                .get("model")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
            {
                obj.insert("model".to_string(), json!(mapped_model));
            }
        }
        let router_res = forwarder
            .fetch_router(&body, "/v1/chat/completions", client_headers)
            .await?;
        Ok(pipe_sse_response(router_res))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(err_msg) => {
            tracing::warn!(error = %err_msg, "[MITM:antigravity] intercept failed");
            if is_stream {
                let sse_err = format!(
                    "data: {}\r\n\r\n",
                    json!({ "error": { "message": err_msg } })
                );
                full_response(StatusCode::OK, "text/event-stream", sse_err)
            } else {
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": { "message": err_msg, "type": "mitm_error" } }),
                )
            }
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 2. Copilot Handler (`handlers/copilot.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Map Copilot URL paths to matching 9Router endpoints (`URL_MAP` in `copilot.js`).
pub fn resolve_copilot_router_path(req_url: &str) -> &'static str {
    if req_url.contains("/chat/completions") {
        "/v1/chat/completions"
    } else if req_url.contains("/v1/messages") {
        "/v1/messages"
    } else if req_url.contains("/responses") {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    }
}

/// Intercept a GitHub Copilot request, swap `body.model`, and forward to the
/// matching 9Router endpoint.
pub async fn intercept_copilot(
    forwarder: &RouterForwarder,
    req_url: &str,
    client_headers: &HeaderMap,
    body_bytes: &[u8],
    mapped_model: &str,
) -> MitmResponse {
    let result: Result<MitmResponse, String> = async {
        let mut body: Value = serde_json::from_slice(body_bytes)
            .map_err(|e| format!("invalid copilot JSON body: {e}"))?;
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".to_string(), json!(mapped_model));
        }
        let router_path = resolve_copilot_router_path(req_url);
        let router_res = forwarder
            .fetch_router(&body, router_path, client_headers)
            .await?;
        Ok(pipe_sse_response(router_res))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(err_msg) => {
            tracing::warn!(error = %err_msg, "[MITM:copilot] intercept failed");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": { "message": err_msg, "type": "mitm_error" } }),
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 3. Kiro Handler + AWS EventStream Binary Codec (`handlers/kiro.js`)
// ══════════════════════════════════════════════════════════════════════════════

static CRC32_TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
    let mut table = [0u32; 256];
    let mut n = 0usize;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if (c & 1) != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        if let Some(slot) = table.get_mut(n) {
            *slot = c;
        }
        n += 1;
    }
    table
});

/// Standard IEEE CRC32 (polynomial `0xEDB88320`) used by AWS EventStream.
pub fn crc32_ieee(data: &[u8]) -> u32 {
    let table = &*CRC32_TABLE;
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let idx = usize::from((crc as u8) ^ byte);
        let entry = table.get(idx).copied().unwrap_or(0);
        crc = (crc >> 8) ^ entry;
    }
    !crc
}

/// Encode a single string header in AWS EventStream wire format:
/// `[nameLen 1B][name][type=7 1B][valueLen 2B BE][value]`.
pub fn encode_eventstream_header(name: &str, value: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let value_bytes = value.as_bytes();
    let name_len = name_bytes.len().min(u8::MAX as usize);
    let value_len = value_bytes.len().min(u16::MAX as usize);
    let mut out = Vec::with_capacity(1 + name_len + 1 + 2 + value_len);
    out.push(name_len as u8);
    out.extend_from_slice(name_bytes.get(..name_len).unwrap_or(&[]));
    out.push(7u8); // String header value type
    out.extend_from_slice(&(value_len as u16).to_be_bytes());
    out.extend_from_slice(value_bytes.get(..value_len).unwrap_or(&[]));
    out
}

/// Build an AWS EventStream binary frame with Smithy system headers
/// (`:message-type`, `:event-type`, `:content-type`) and valid prelude/message CRC32s.
pub fn build_eventstream_frame(event_type: &str, payload: &Value, content_type: &str) -> Vec<u8> {
    let payload_bytes = match payload {
        Value::String(s) => s.as_bytes().to_vec(),
        other => serde_json::to_vec(other).unwrap_or_else(|_| b"{}".to_vec()),
    };

    let mut headers = Vec::new();
    headers.extend_from_slice(&encode_eventstream_header(":message-type", "event"));
    headers.extend_from_slice(&encode_eventstream_header(":event-type", event_type));
    headers.extend_from_slice(&encode_eventstream_header(":content-type", content_type));

    let headers_len = headers.len() as u32;
    let total_len = (12 + headers.len() + payload_bytes.len() + 4) as u32;

    let mut frame = Vec::with_capacity(total_len as usize);
    frame.extend_from_slice(&total_len.to_be_bytes());
    frame.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32_ieee(&frame);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&headers);
    frame.extend_from_slice(&payload_bytes);
    let msg_crc = crc32_ieee(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

/// Build the initial Kiro Runtime handshake frame (`initial-response`).
pub fn build_initial_response_frame(conversation_id: &str) -> Vec<u8> {
    build_eventstream_frame(
        "initial-response",
        &json!({ "conversationId": conversation_id }),
        "application/x-amz-json-1.0",
    )
}

/// Decoded AWS EventStream binary frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedEventStreamFrame {
    pub headers: BTreeMap<String, String>,
    pub payload: Vec<u8>,
}

/// Decode and CRC-verify a single AWS EventStream binary frame from `buf`,
/// returning `(frame, bytes_consumed)`.
pub fn decode_eventstream_frame(buf: &[u8]) -> Result<(DecodedEventStreamFrame, usize), String> {
    if buf.len() < 16 {
        return Err("EventStream frame shorter than 16 bytes".into());
    }
    let total_len = read_be_u32(buf, 0)? as usize;
    let headers_len = read_be_u32(buf, 4)? as usize;
    let prelude_crc = read_be_u32(buf, 8)?;

    if total_len < 16 || total_len > buf.len() {
        return Err(format!(
            "invalid EventStream total_len={total_len} for buffer len={}",
            buf.len()
        ));
    }
    let prelude = buf.get(0..8).ok_or("missing prelude")?;
    let expected_prelude_crc = crc32_ieee(prelude);
    if prelude_crc != expected_prelude_crc {
        return Err("EventStream prelude CRC32 mismatch".into());
    }
    if 12 + headers_len + 4 > total_len {
        return Err("EventStream headers_len exceeds total_len".into());
    }

    let msg_crc = read_be_u32(buf, total_len - 4)?;
    let body_for_crc = buf.get(0..total_len - 4).ok_or("missing frame body")?;
    if msg_crc != crc32_ieee(body_for_crc) {
        return Err("EventStream message CRC32 mismatch".into());
    }

    let header_slice = buf
        .get(12..12 + headers_len)
        .ok_or("missing headers slice")?;
    let mut headers = BTreeMap::new();
    let mut pos = 0usize;
    while pos < header_slice.len() {
        let name_len = usize::from(*header_slice.get(pos).ok_or("truncated header name len")?);
        pos += 1;
        let name_bytes = header_slice
            .get(pos..pos + name_len)
            .ok_or("truncated header name")?;
        let name = String::from_utf8_lossy(name_bytes).to_string();
        pos += name_len;
        let val_type = *header_slice.get(pos).ok_or("truncated header type")?;
        pos += 1;
        match val_type {
            0 => {
                headers.insert(name, "true".into());
            }
            1 => {
                headers.insert(name, "false".into());
            }
            2 => {
                pos += 1;
            }
            3 => {
                pos += 2;
            }
            4 => {
                pos += 4;
            }
            5 | 8 => {
                pos += 8;
            }
            6 | 7 => {
                let hi = *header_slice.get(pos).ok_or("truncated header val len")?;
                let lo = *header_slice
                    .get(pos + 1)
                    .ok_or("truncated header val len")?;
                let val_len = usize::from(u16::from_be_bytes([hi, lo]));
                pos += 2;
                let val_bytes = header_slice
                    .get(pos..pos + val_len)
                    .ok_or("truncated header value")?;
                if val_type == 7 {
                    headers.insert(name, String::from_utf8_lossy(val_bytes).to_string());
                }
                pos += val_len;
            }
            9 => {
                pos += 16;
            }
            other => {
                return Err(format!("unsupported EventStream header type {other}"));
            }
        }
    }

    let payload = buf
        .get(12 + headers_len..total_len - 4)
        .ok_or("missing payload slice")?
        .to_vec();

    Ok((DecodedEventStreamFrame { headers, payload }, total_len))
}

fn read_be_u32(buf: &[u8], offset: usize) -> Result<u32, String> {
    let bytes = buf
        .get(offset..offset + 4)
        .ok_or_else(|| "unexpected EOF reading u32".to_string())?;
    let arr: [u8; 4] = bytes
        .try_into()
        .map_err(|_| "invalid u32 slice".to_string())?;
    Ok(u32::from_be_bytes(arr))
}

/// Detect AWS EventStream binary payload (`isBinaryEventStream` in `kiro.js`).
pub fn is_binary_eventstream(buf: &[u8]) -> bool {
    if buf.len() < 12 {
        return false;
    }
    let Ok(total_len) = read_be_u32(buf, 0) else {
        return false;
    };
    let Ok(headers_len) = read_be_u32(buf, 4) else {
        return false;
    };
    total_len > 12 && total_len < 1_000_000 && headers_len < total_len - 12
}

/// State tracked across OpenAI SSE chunks while encoding AWS EventStream frames.
#[derive(Debug, Default)]
pub struct KiroStreamState {
    pub model_id: Option<String>,
    pub tool_call_init: BTreeMap<usize, (String, String)>,
    pub has_tool_calls: bool,
    pub finish_sent: bool,
    pub usage: Option<(u64, u64)>,
    pub in_think: bool,
    pub think_buf: String,
    pub initial_sent: bool,
}

impl KiroStreamState {
    pub fn new(model_id: Option<String>) -> Self {
        Self {
            model_id,
            ..Self::default()
        }
    }
}

fn with_initial_frame(state: &mut KiroStreamState, frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if state.initial_sent {
        return frames;
    }
    state.initial_sent = true;
    let mut out = Vec::with_capacity(frames.len() + 1);
    out.push(build_initial_response_frame(""));
    out.extend(frames);
    out
}

fn extract_thinking(text: &str, state: &mut KiroStreamState) -> (Option<String>, Option<String>) {
    if text.is_empty() {
        return (None, None);
    }

    let mut working = String::new();
    if state.in_think && !state.think_buf.is_empty() {
        working.push_str(&state.think_buf);
        state.think_buf.clear();
        state.in_think = false;
    }
    working.push_str(text);

    let lower = working.to_ascii_lowercase();
    let thinking_pos = lower.find("<thinking>");
    let think_pos = lower.find("<think>");
    let start_match = match (thinking_pos, think_pos) {
        (Some(a), Some(b)) => {
            if a <= b {
                Some((a, "<thinking>", "</thinking>"))
            } else {
                Some((b, "<think>", "</think>"))
            }
        }
        (Some(a), None) => Some((a, "<thinking>", "</thinking>")),
        (None, Some(b)) => Some((b, "<think>", "</think>")),
        (None, None) => None,
    };

    let Some((start_idx, open_tag, close_tag)) = start_match else {
        return (None, Some(working));
    };

    let after_open = start_idx + open_tag.len();
    let close_rel = lower.get(after_open..).and_then(|s| s.find(close_tag));
    let Some(rel_end) = close_rel else {
        // Opening tag without closing tag yet: buffer for next chunk
        state.in_think = true;
        state.think_buf = working.get(start_idx..).unwrap_or("").to_string();
        let before = working.get(..start_idx).unwrap_or("").trim();
        let before_opt = if before.is_empty() {
            None
        } else {
            Some(before.to_string())
        };
        return (None, before_opt);
    };

    let end_idx = after_open + rel_end;
    let thinking_part = working.get(after_open..end_idx).unwrap_or("").to_string();
    let before = working.get(..start_idx).unwrap_or("").trim();
    let after = working
        .get(end_idx + close_tag.len()..)
        .unwrap_or("")
        .trim();
    let mut rest = String::new();
    if !before.is_empty() {
        rest.push_str(before);
    }
    if !after.is_empty() {
        rest.push_str(after);
    }

    let mut sub_state = KiroStreamState::default();
    let (_, rest_text) = if rest.is_empty() {
        (None, None)
    } else {
        extract_thinking(&rest, &mut sub_state)
    };

    let thinking_opt = if thinking_part.is_empty() {
        None
    } else {
        Some(thinking_part)
    };
    (thinking_opt, rest_text)
}

fn emit_kiro_finish(state: &mut KiroStreamState) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    if state.has_tool_calls {
        for (id, name) in state.tool_call_init.values() {
            frames.push(build_eventstream_frame(
                "toolUseEvent",
                &json!({
                    "name": name,
                    "stop": true,
                    "toolUseId": id,
                }),
                "application/json",
            ));
        }
    } else {
        frames.push(build_eventstream_frame(
            "messageStopEvent",
            &json!({}),
            "application/json",
        ));
    }
    state.finish_sent = true;

    if let Some((input_tokens, output_tokens)) = state.usage {
        frames.push(build_eventstream_frame(
            "usageEvent",
            &json!({
                "inputTokens": input_tokens,
                "outputTokens": output_tokens,
            }),
            "application/json",
        ));
    }

    state.tool_call_init.clear();
    frames
}

/// Convert an OpenAI chat completion chunk (or `None` on stream EOF flush) into
/// zero or more AWS EventStream binary frames (`convertOpenAIToKiro` in `kiro.js`).
pub fn convert_openai_to_kiro(chunk: Option<&Value>, state: &mut KiroStreamState) -> Vec<Vec<u8>> {
    let Some(chunk) = chunk else {
        if state.finish_sent {
            return Vec::new();
        }
        if state.in_think && !state.think_buf.is_empty() {
            state.in_think = false;
            let thinking = std::mem::take(&mut state.think_buf);
            let model_id = state
                .model_id
                .clone()
                .unwrap_or_else(|| "kiro-unknown".to_string());
            let frame = build_eventstream_frame(
                "reasoningContentEvent",
                &json!({ "content": thinking, "modelId": model_id }),
                "application/json",
            );
            return with_initial_frame(state, vec![frame]);
        }
        let stop = build_eventstream_frame("messageStopEvent", &json!({}), "application/json");
        return with_initial_frame(state, vec![stop]);
    };

    let mut frames = Vec::new();
    let choice = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first());
    let delta = choice.and_then(|c| c.get("delta"));

    if state.model_id.is_none() {
        if let Some(m) = chunk
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            state.model_id = Some(m.to_string());
        }
    }
    let model_id = state
        .model_id
        .clone()
        .unwrap_or_else(|| "unknown".to_string());

    if let Some(usage) = chunk.get("usage").and_then(Value::as_object) {
        let prompt = usage
            .get("prompt_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let completion = usage
            .get("completion_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        state.usage = Some((prompt, completion));
    }

    if let Some(tool_calls) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    {
        state.has_tool_calls = true;
        for tc in tool_calls {
            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let tc_id = tc.get("id").and_then(Value::as_str).unwrap_or("");
            let fn_name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let fn_args = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("");

            if !tc_id.is_empty() && !fn_name.is_empty() && !state.tool_call_init.contains_key(&idx)
            {
                state
                    .tool_call_init
                    .insert(idx, (tc_id.to_string(), fn_name.to_string()));
                frames.push(build_eventstream_frame(
                    "toolUseEvent",
                    &json!({
                        "name": fn_name,
                        "toolUseId": tc_id,
                    }),
                    "application/json",
                ));
            }

            if !fn_args.is_empty() {
                let (eff_id, eff_name) = state
                    .tool_call_init
                    .get(&idx)
                    .map(|(id, name)| (id.as_str(), name.as_str()))
                    .unwrap_or((tc_id, fn_name));
                frames.push(build_eventstream_frame(
                    "toolUseEvent",
                    &json!({
                        "input": fn_args,
                        "name": eff_name,
                        "toolUseId": eff_id,
                    }),
                    "application/json",
                ));
            }
        }
    }

    if let Some(reasoning) = delta
        .and_then(|d| d.get("reasoning_content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        frames.push(build_eventstream_frame(
            "reasoningContentEvent",
            &json!({ "content": reasoning, "modelId": model_id }),
            "application/json",
        ));
    }

    if let Some(content) = delta
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let (thinking, text) = extract_thinking(content, state);
        if let Some(t) = thinking {
            frames.push(build_eventstream_frame(
                "reasoningContentEvent",
                &json!({ "content": t, "modelId": model_id }),
                "application/json",
            ));
        }
        if let Some(t) = text {
            frames.push(build_eventstream_frame(
                "assistantResponseEvent",
                &json!({ "content": t, "modelId": model_id }),
                "application/json",
            ));
        }
    }

    if choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        frames.extend(emit_kiro_finish(state));
    }

    if frames.is_empty() {
        if !state.initial_sent {
            return with_initial_frame(state, Vec::new());
        }
        return Vec::new();
    }

    with_initial_frame(state, frames)
}

fn safe_args_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => "{}".to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

fn inline_image_mime(format: &str) -> Option<&'static str> {
    match format {
        "png" => Some("image/png"),
        "jpeg" | "jpg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn convert_user_input_message(uim: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let tool_results = uim
        .get("userInputMessageContext")
        .and_then(|ctx| ctx.get("toolResults"))
        .and_then(Value::as_array);

    let mut tool_result_count = 0usize;
    if let Some(trs) = tool_results {
        tool_result_count = trs.len();
        for tr in trs {
            let text = tr
                .get("content")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|c| c.get("text").and_then(Value::as_str).unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
                .unwrap_or_default();
            let tool_use_id = tr.get("toolUseId").and_then(Value::as_str).unwrap_or("");
            out.push(json!({
                "role": "tool",
                "tool_call_id": tool_use_id,
                "content": text,
            }));
        }
    }

    let mut image_parts = Vec::new();
    if let Some(images) = uim.get("images").and_then(Value::as_array) {
        for img in images {
            let Some(obj) = img.as_object() else {
                continue;
            };
            let Some(fmt) = obj.get("format").and_then(Value::as_str) else {
                continue;
            };
            let Some(mime) = inline_image_mime(fmt) else {
                continue;
            };
            let Some(bytes_b64) = obj
                .get("source")
                .and_then(|s| s.get("bytes"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            image_parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{bytes_b64}") }
            }));
        }
    }

    let text = uim
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !image_parts.is_empty() {
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(json!({ "type": "text", "text": text }));
        }
        content.extend(image_parts);
        out.push(json!({ "role": "user", "content": content }));
    } else if !text.is_empty() || tool_result_count == 0 {
        out.push(json!({ "role": "user", "content": text }));
    }

    out
}

fn convert_assistant_response_message(arm: &Value) -> Value {
    let tool_uses = arm.get("toolUses").and_then(Value::as_array);
    if let Some(tus) = tool_uses.filter(|a| !a.is_empty()) {
        let tool_calls: Vec<Value> = tus
            .iter()
            .map(|tu| {
                let id = tu
                    .get("toolUseId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{}", chrono::Utc::now().timestamp_millis()));
                let name = tu.get("name").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": safe_args_string(tu.get("input")),
                    }
                })
            })
            .collect();
        let content = arm
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        return json!({
            "role": "assistant",
            "content": content,
            "tool_calls": tool_calls,
        });
    }

    let content = arm.get("content").and_then(Value::as_str).unwrap_or("");
    json!({ "role": "assistant", "content": content })
}

/// Convert AWS CodeWhisperer `conversationState` to OpenAI `messages[]` (`codeWhispererToMessages`).
pub fn codewhisperer_to_messages(body: &Value) -> Vec<Value> {
    let mut messages = Vec::new();
    let Some(cs) = body.get("conversationState") else {
        return messages;
    };

    if let Some(history) = cs.get("history").and_then(Value::as_array) {
        for item in history {
            if let Some(uim) = item.get("userInputMessage") {
                messages.extend(convert_user_input_message(uim));
            } else if let Some(arm) = item.get("assistantResponseMessage") {
                messages.push(convert_assistant_response_message(arm));
            }
        }
    }

    if let Some(uim) = cs
        .get("currentMessage")
        .and_then(|cm| cm.get("userInputMessage"))
    {
        messages.extend(convert_user_input_message(uim));
    }

    messages
}

/// Extract CodeWhisperer tool specifications into OpenAI function tool schema (`extractTools`).
pub fn extract_kiro_tools(body: &Value) -> Vec<Value> {
    let Some(cs) = body.get("conversationState") else {
        return Vec::new();
    };

    let from_current = cs
        .get("currentMessage")
        .and_then(|cm| cm.get("userInputMessage"))
        .and_then(|uim| uim.get("userInputMessageContext"))
        .and_then(|ctx| ctx.get("tools"))
        .and_then(Value::as_array);

    let from_history = cs
        .get("history")
        .and_then(Value::as_array)
        .and_then(|hist| {
            hist.iter().find_map(|h| {
                h.get("userInputMessage")
                    .and_then(|uim| uim.get("userInputMessageContext"))
                    .and_then(|ctx| ctx.get("tools"))
                    .and_then(Value::as_array)
            })
        });

    let cw_tools = from_current
        .filter(|a| !a.is_empty())
        .or(from_history)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    cw_tools
        .iter()
        .map(|item| {
            let spec = item.get("toolSpecification").unwrap_or(item);
            let name = spec.get("name").and_then(Value::as_str).unwrap_or("");
            let desc = spec
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!("Tool: {}", if name.is_empty() { "unknown" } else { name })
                });
            let params = spec
                .get("inputSchema")
                .and_then(|s| s.get("json"))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {}, "required": [] }));
            json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": desc,
                    "parameters": params,
                }
            })
        })
        .collect()
}

/// Intercept a Kiro CodeWhisperer request, forward through 9Router, and emit
/// AWS EventStream binary frames (`application/vnd.amazon.eventstream`).
pub async fn intercept_kiro(
    forwarder: &RouterForwarder,
    client_headers: &HeaderMap,
    body_bytes: &[u8],
    mapped_model: &str,
) -> MitmResponse {
    let result: Result<MitmResponse, String> = async {
        if is_binary_eventstream(body_bytes) {
            return Err(format!(
                "Binary EventStream format detected ({}B) - request should use passthrough instead of intercept",
                body_bytes.len()
            ));
        }

        let body: Value = serde_json::from_slice(body_bytes)
            .map_err(|e| format!("invalid Kiro JSON body: {e}"))?;

        let messages = codewhisperer_to_messages(&body);
        if messages.is_empty() {
            return Err("codeWhispererToMessages produced 0 messages — check request body".into());
        }

        let tools = extract_kiro_tools(&body);
        let mut openai_body = json!({
            "model": mapped_model,
            "messages": messages,
            "stream": true,
        });
        if !tools.is_empty() {
            if let Some(obj) = openai_body.as_object_mut() {
                obj.insert("tools".to_string(), Value::Array(tools));
                obj.insert("tool_choice".to_string(), json!("auto"));
            }
        }

        let router_res = forwarder
            .fetch_router(&openai_body, "/v1/chat/completions", client_headers)
            .await?;

        let mut headers = HeaderMap::new();
        headers.insert(
            hyper::header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.amazon.eventstream"),
        );
        headers.insert(
            hyper::header::CACHE_CONTROL,
            HeaderValue::from_static("no-cache"),
        );

        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
        let initial_model = mapped_model.to_string();

        tokio::spawn(async move {
            let mut state = KiroStreamState::new(Some(initial_model));
            let mut byte_stream = router_res.bytes_stream();
            let mut line_buf = String::new();

            while let Some(item) = byte_stream.next().await {
                match item {
                    Ok(chunk) => {
                        line_buf.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(nl_pos) = line_buf.find('\n') {
                            let line = line_buf.get(..nl_pos).unwrap_or("").trim().to_string();
                            line_buf.drain(..=nl_pos);
                            if !line.starts_with("data:") {
                                continue;
                            }
                            let data = line.get(5..).unwrap_or("").trim();
                            if data.is_empty() || data == "[DONE]" {
                                continue;
                            }
                            if let Ok(parsed) = serde_json::from_str::<Value>(data) {
                                let out_frames = convert_openai_to_kiro(Some(&parsed), &mut state);
                                for frame in out_frames {
                                    if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                                        return;
                                    }
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                        return;
                    }
                }
            }

            // Flush end-of-stream frames
            for frame in convert_openai_to_kiro(None, &mut state) {
                let _ = tx.send(Ok(Frame::data(Bytes::from(frame)))).await;
            }
        });

        Ok(stream_response(StatusCode::OK, headers, rx))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(err_msg) => {
            tracing::warn!(error = %err_msg, "[MITM:kiro] intercept failed");
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({
                    "error": {
                        "message": err_msg,
                        "type": "mitm_error",
                        "handler": "kiro",
                    }
                }),
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 4. Cursor Handler + ConnectRPC / Protobuf Wire Codec
// ══════════════════════════════════════════════════════════════════════════════

/// Decoded ConnectRPC envelope frame (`[flags: 1B][len: 4B BE][payload]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectFrame {
    pub flags: u8,
    pub payload: Vec<u8>,
}

/// Encode a single ConnectRPC envelope frame.
pub fn encode_connect_frame(flags: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + payload.len());
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode ConnectRPC framed payloads (handling optional gzip compression flag `0x01`),
/// or treat unframed unary payloads as a single raw frame.
pub fn decode_connect_frames(body: &[u8]) -> Vec<ConnectFrame> {
    if body.is_empty() {
        return Vec::new();
    }

    // Check if body conforms cleanly to 5-byte ConnectRPC envelope framing
    if body.len() >= 5 {
        let mut frames = Vec::new();
        let mut pos = 0usize;
        let mut valid_envelope = true;
        while pos < body.len() {
            let Some(&flags) = body.get(pos) else {
                valid_envelope = false;
                break;
            };
            // ConnectRPC flags only use bits 0 (compressed) and 1 (end-stream)
            if (flags & !0x03) != 0 {
                valid_envelope = false;
                break;
            }
            let Ok(len) = read_be_u32(body, pos + 1).map(|n| n as usize) else {
                valid_envelope = false;
                break;
            };
            let payload_start = pos + 5;
            let Some(payload_end) = payload_start.checked_add(len) else {
                valid_envelope = false;
                break;
            };
            if payload_end > body.len() {
                valid_envelope = false;
                break;
            }
            let raw = body.get(payload_start..payload_end).unwrap_or(&[]);
            let payload = if (flags & 0x01) != 0 {
                decompress_gzip_bounded(raw).unwrap_or_else(|| raw.to_vec())
            } else {
                raw.to_vec()
            };
            frames.push(ConnectFrame { flags, payload });
            pos = payload_end;
        }
        if valid_envelope && !frames.is_empty() && pos == body.len() {
            return frames;
        }
    }

    vec![ConnectFrame {
        flags: 0,
        payload: body.to_vec(),
    }]
}

fn decompress_gzip_bounded(raw: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = GzDecoder::new(raw).take(MAX_CONNECT_DECOMPRESSED_BYTES as u64);
    let mut out = Vec::new();
    decoder.read_to_end(&mut out).ok()?;
    Some(out)
}

#[derive(Debug, Clone)]
enum ProtoFieldValue<'a> {
    Varint(u64),
    Len(&'a [u8]),
    Fixed,
}

fn read_proto_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while shift < 64 {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

fn parse_proto_fields(buf: &[u8]) -> Vec<(u32, ProtoFieldValue<'_>)> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some(tag) = read_proto_varint(buf, &mut pos) else {
            break;
        };
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x07) as u8;
        if field_num == 0 {
            break;
        }
        match wire_type {
            0 => {
                let Some(val) = read_proto_varint(buf, &mut pos) else {
                    break;
                };
                out.push((field_num, ProtoFieldValue::Varint(val)));
            }
            1 => {
                if pos + 8 > buf.len() {
                    break;
                }
                pos += 8;
                out.push((field_num, ProtoFieldValue::Fixed));
            }
            2 => {
                let Some(len) = read_proto_varint(buf, &mut pos).map(|n| n as usize) else {
                    break;
                };
                let Some(end) = pos.checked_add(len) else {
                    break;
                };
                let Some(slice) = buf.get(pos..end) else {
                    break;
                };
                pos = end;
                out.push((field_num, ProtoFieldValue::Len(slice)));
            }
            5 => {
                if pos + 4 > buf.len() {
                    break;
                }
                pos += 4;
                out.push((field_num, ProtoFieldValue::Fixed));
            }
            _ => break,
        }
    }
    out
}

fn encode_proto_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7F) | 0x80);
        value >>= 7;
    }
    out.push((value as u8) & 0x7F);
}

fn encode_proto_len_field(field_num: u32, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 10);
    encode_proto_varint((u64::from(field_num) << 3) | 2, &mut out);
    encode_proto_varint(data.len() as u64, &mut out);
    out.extend_from_slice(data);
    out
}

fn looks_like_model_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b':'))
}

fn extract_model_from_chat_request_proto(buf: &[u8]) -> Option<String> {
    for (field_num, val) in parse_proto_fields(buf) {
        if field_num == 5 {
            if let ProtoFieldValue::Len(model_msg) = val {
                for (mf, mv) in parse_proto_fields(model_msg) {
                    if mf == 1 {
                        if let ProtoFieldValue::Len(name_bytes) = mv {
                            if let Ok(name) = std::str::from_utf8(name_bytes) {
                                if looks_like_model_id(name) {
                                    return Some(name.to_string());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn extract_messages_from_chat_request_proto(buf: &[u8]) -> Vec<Value> {
    let mut system_parts = Vec::new();
    let mut messages = Vec::new();
    for (field_num, val) in parse_proto_fields(buf) {
        match (field_num, val) {
            (3, ProtoFieldValue::Len(instr_msg)) => {
                for (f, v) in parse_proto_fields(instr_msg) {
                    if f == 1 {
                        if let ProtoFieldValue::Len(b) = v {
                            let text = String::from_utf8_lossy(b).trim().to_string();
                            if !text.is_empty() {
                                system_parts.push(text);
                            }
                        }
                    }
                }
            }
            (1, ProtoFieldValue::Len(msg_buf)) => {
                let mut content = String::new();
                let mut role = 1u64;
                for (f, v) in parse_proto_fields(msg_buf) {
                    match (f, v) {
                        (1, ProtoFieldValue::Len(b)) => {
                            content = String::from_utf8_lossy(b).to_string();
                        }
                        (2, ProtoFieldValue::Varint(r)) => {
                            role = r;
                        }
                        _ => {}
                    }
                }
                if !content.is_empty() {
                    let role_str = if role == 2 { "assistant" } else { "user" };
                    messages.push(json!({ "role": role_str, "content": content }));
                }
            }
            _ => {}
        }
    }
    if !system_parts.is_empty() {
        messages.insert(
            0,
            json!({ "role": "system", "content": system_parts.join("\n") }),
        );
    }
    messages
}

fn locate_cursor_chat_request_bytes(payload: &[u8], depth: u8) -> Option<&[u8]> {
    if extract_model_from_chat_request_proto(payload).is_some() {
        return Some(payload);
    }
    if depth == 0 {
        return None;
    }
    for (field_num, val) in parse_proto_fields(payload) {
        if field_num == 1 {
            if let ProtoFieldValue::Len(inner) = val {
                if let Some(found) = locate_cursor_chat_request_bytes(inner, depth - 1) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Extract the Cursor model name from JSON or ConnectRPC/protobuf payloads.
pub fn extract_cursor_model(body: &[u8]) -> Option<String> {
    if let Ok(parsed) = serde_json::from_slice::<Value>(body) {
        if let Some(m) = parsed
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| {
                parsed
                    .get("modelDetails")
                    .and_then(|d| d.get("modelName"))
                    .and_then(Value::as_str)
            })
            .or_else(|| parsed.get("model_name").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
        {
            return Some(m.to_string());
        }
    }

    for frame in decode_connect_frames(body) {
        if (frame.flags & 0x02) != 0 {
            continue;
        }
        if let Ok(parsed) = serde_json::from_slice::<Value>(&frame.payload) {
            if let Some(m) = parsed
                .get("model")
                .and_then(Value::as_str)
                .or_else(|| {
                    parsed
                        .get("modelDetails")
                        .and_then(|d| d.get("modelName"))
                        .and_then(Value::as_str)
                })
                .filter(|s| !s.is_empty())
            {
                return Some(m.to_string());
            }
        }
        if let Some(req_bytes) = locate_cursor_chat_request_bytes(&frame.payload, 2) {
            if let Some(model) = extract_model_from_chat_request_proto(req_bytes) {
                return Some(model);
            }
        }
    }
    None
}

/// Build a ConnectRPC `StreamUnifiedChatResponseWithTools` text/thinking frame.
fn encode_cursor_response_frame(text: Option<&str>, thinking: Option<&str>) -> Option<Vec<u8>> {
    let mut inner = Vec::new();
    if let Some(t) = text.filter(|s| !s.is_empty()) {
        inner.extend_from_slice(&encode_proto_len_field(1, t.as_bytes()));
    }
    if let Some(th) = thinking.filter(|s| !s.is_empty()) {
        let th_msg = encode_proto_len_field(1, th.as_bytes());
        inner.extend_from_slice(&encode_proto_len_field(25, &th_msg));
    }
    if inner.is_empty() {
        return None;
    }
    let outer = encode_proto_len_field(2, &inner);
    Some(encode_connect_frame(0x00, &outer))
}

/// Decision returned by `intercept_cursor` (either handled directly or delegate to passthrough).
pub enum CursorInterceptOutcome {
    Handled(MitmResponse),
    Passthrough,
}

/// Intercept a Cursor ConnectRPC request (`BidiAppend` / `RunSSE` / `RunPoll` / `Run`):
/// decodes ConnectRPC/protobuf frames, extracts the requested model, resolves
/// the Cursor alias table, and forwards to 9Router when mapped (or falls back
/// to upstream passthrough when unmapped or polling).
pub async fn intercept_cursor(
    forwarder: &RouterForwarder,
    data_dir: &Path,
    req_url: &str,
    client_headers: &HeaderMap,
    body_bytes: &[u8],
) -> CursorInterceptOutcome {
    // RunPoll carries no new user prompt / model selection — always passthrough.
    if req_url.contains("/RunPoll") {
        return CursorInterceptOutcome::Passthrough;
    }

    let Some(raw_model) = extract_cursor_model(body_bytes) else {
        return CursorInterceptOutcome::Passthrough;
    };

    let Some(mapped_model) = get_mapped_model_from_cache(data_dir, MitmTool::Cursor, &raw_model)
    else {
        return CursorInterceptOutcome::Passthrough;
    };

    // JSON ConnectRPC / OpenAI-compatible payload
    if let Ok(mut parsed) = serde_json::from_slice::<Value>(body_bytes) {
        if parsed.get("messages").is_some() {
            if let Some(obj) = parsed.as_object_mut() {
                obj.insert("model".to_string(), json!(mapped_model));
            }
            return match forwarder
                .fetch_router(&parsed, "/v1/chat/completions", client_headers)
                .await
            {
                Ok(router_res) => CursorInterceptOutcome::Handled(pipe_sse_response(router_res)),
                Err(err_msg) => CursorInterceptOutcome::Handled(json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &json!({ "error": { "message": err_msg, "type": "mitm_error" } }),
                )),
            };
        }
    }

    // Binary ConnectRPC protobuf StreamUnifiedChatRequest
    let mut extracted_messages = Vec::new();
    for frame in decode_connect_frames(body_bytes) {
        if (frame.flags & 0x02) != 0 {
            continue;
        }
        if let Some(req_bytes) = locate_cursor_chat_request_bytes(&frame.payload, 2) {
            extracted_messages = extract_messages_from_chat_request_proto(req_bytes);
            if !extracted_messages.is_empty() {
                break;
            }
        }
    }

    if extracted_messages.is_empty() {
        return CursorInterceptOutcome::Passthrough;
    }

    let openai_body = json!({
        "model": mapped_model,
        "messages": extracted_messages,
        "stream": true,
    });

    let router_res = match forwarder
        .fetch_router(&openai_body, "/v1/chat/completions", client_headers)
        .await
    {
        Ok(res) => res,
        Err(err_msg) => {
            tracing::warn!(error = %err_msg, "[MITM:cursor] router forward failed");
            return CursorInterceptOutcome::Handled(json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &json!({ "error": { "message": err_msg, "type": "mitm_error" } }),
            ));
        }
    };

    let mut headers = HeaderMap::new();
    headers.insert(
        hyper::header::CONTENT_TYPE,
        HeaderValue::from_static("application/connect+proto"),
    );
    headers.insert(
        hyper::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );

    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(64);
    tokio::spawn(async move {
        let mut byte_stream = router_res.bytes_stream();
        let mut line_buf = String::new();

        while let Some(item) = byte_stream.next().await {
            match item {
                Ok(chunk) => {
                    line_buf.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(nl_pos) = line_buf.find('\n') {
                        let line = line_buf.get(..nl_pos).unwrap_or("").trim().to_string();
                        line_buf.drain(..=nl_pos);
                        if !line.starts_with("data:") {
                            continue;
                        }
                        let data = line.get(5..).unwrap_or("").trim();
                        if data.is_empty() || data == "[DONE]" {
                            continue;
                        }
                        if let Ok(parsed) = serde_json::from_str::<Value>(data) {
                            let delta = parsed
                                .get("choices")
                                .and_then(Value::as_array)
                                .and_then(|arr| arr.first())
                                .and_then(|c| c.get("delta"));
                            let text = delta.and_then(|d| d.get("content")).and_then(Value::as_str);
                            let thinking = delta
                                .and_then(|d| d.get("reasoning_content"))
                                .and_then(Value::as_str);
                            if let Some(frame) = encode_cursor_response_frame(text, thinking) {
                                if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
            }
        }

        // ConnectRPC EndStream empty JSON envelope
        let end_frame = encode_connect_frame(0x02, b"{}");
        let _ = tx.send(Ok(Frame::data(Bytes::from(end_frame)))).await;
    });

    CursorInterceptOutcome::Handled(stream_response(StatusCode::OK, headers, rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_ieee_matches_standard_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn kiro_eventstream_encode_decode_and_openai_translation() {
        let frame = build_eventstream_frame(
            "assistantResponseEvent",
            &json!({ "content": "Hello Kiro", "modelId": "claude-sonnet" }),
            "application/json",
        );
        assert!(is_binary_eventstream(&frame));
        let (decoded, consumed) = decode_eventstream_frame(&frame).unwrap();
        assert_eq!(consumed, frame.len());
        assert_eq!(
            decoded.headers.get(":message-type").map(String::as_str),
            Some("event")
        );
        assert_eq!(
            decoded.headers.get(":event-type").map(String::as_str),
            Some("assistantResponseEvent")
        );
        assert_eq!(
            decoded.headers.get(":content-type").map(String::as_str),
            Some("application/json")
        );
        let payload: Value = serde_json::from_slice(&decoded.payload).unwrap();
        assert_eq!(payload["content"], "Hello Kiro");

        // Full chunk sequence: thinking + text + tool call + usage + finish
        let mut state = KiroStreamState::new(Some("claude-sonnet".into()));
        let f1 = convert_openai_to_kiro(
            Some(&json!({
                "choices": [{
                    "delta": { "content": "<thinking>plan</thinking>Answer" },
                    "finish_reason": null
                }]
            })),
            &mut state,
        );
        // Should emit: initial-response, reasoningContentEvent, assistantResponseEvent
        assert_eq!(f1.len(), 3);
        let (d0, _) = decode_eventstream_frame(&f1[0]).unwrap();
        let (d1, _) = decode_eventstream_frame(&f1[1]).unwrap();
        let (d2, _) = decode_eventstream_frame(&f1[2]).unwrap();
        assert_eq!(
            d0.headers.get(":event-type").map(String::as_str),
            Some("initial-response")
        );
        assert_eq!(
            d1.headers.get(":event-type").map(String::as_str),
            Some("reasoningContentEvent")
        );
        assert_eq!(
            d2.headers.get(":event-type").map(String::as_str),
            Some("assistantResponseEvent")
        );

        let f2 = convert_openai_to_kiro(
            Some(&json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5 }
            })),
            &mut state,
        );
        // init toolUseEvent + fragment toolUseEvent + stop toolUseEvent + usageEvent
        assert_eq!(f2.len(), 4);
        let (stop_dec, _) = decode_eventstream_frame(&f2[2]).unwrap();
        assert_eq!(
            stop_dec.headers.get(":event-type").map(String::as_str),
            Some("toolUseEvent")
        );
        let stop_json: Value = serde_json::from_slice(&stop_dec.payload).unwrap();
        assert_eq!(stop_json["stop"], true);
        assert_eq!(stop_json["toolUseId"], "call_1");

        let (usage_dec, _) = decode_eventstream_frame(&f2[3]).unwrap();
        assert_eq!(
            usage_dec.headers.get(":event-type").map(String::as_str),
            Some("usageEvent")
        );
        let usage_json: Value = serde_json::from_slice(&usage_dec.payload).unwrap();
        assert_eq!(usage_json["inputTokens"], 10);
        assert_eq!(usage_json["outputTokens"], 5);
    }

    #[test]
    fn cursor_connectrpc_protobuf_model_and_message_extraction() {
        let model_msg = encode_proto_len_field(1, b"claude-4-sonnet");
        let mut msg_user = encode_proto_len_field(1, b"Explain rustls");
        encode_proto_varint(2 << 3, &mut msg_user);
        encode_proto_varint(1, &mut msg_user);

        let mut req_inner = Vec::new();
        req_inner.extend_from_slice(&encode_proto_len_field(1, &msg_user));
        req_inner.extend_from_slice(&encode_proto_len_field(5, &model_msg));

        let top = encode_proto_len_field(1, &req_inner);
        let framed = encode_connect_frame(0x00, &top);

        assert_eq!(
            extract_cursor_model(&framed).as_deref(),
            Some("claude-4-sonnet")
        );
        let frames = decode_connect_frames(&framed);
        assert_eq!(frames.len(), 1);
        let req_bytes = locate_cursor_chat_request_bytes(&frames[0].payload, 2).unwrap();
        let msgs = extract_messages_from_chat_request_proto(req_bytes);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"], "Explain rustls");
    }
}

//! OpenAI SSE / JSON → Ollama native `/api/chat` NDJSON response transformer
//! (reference: `open-sse/utils/ollamaTransform.js`).

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

#[derive(Default)]
struct PendingOllamaToolCall {
    name: String,
    arguments: String,
}

fn decode_utf8_incremental(raw_buf: &mut Vec<u8>, chunk: &[u8]) -> String {
    raw_buf.extend_from_slice(chunk);
    match std::str::from_utf8(raw_buf) {
        Ok(s) => {
            let out = s.to_string();
            raw_buf.clear();
            out
        }
        Err(e) => {
            let valid_len = e.valid_up_to();
            let mut out = String::from_utf8_lossy(&raw_buf[..valid_len]).into_owned();
            if let Some(err_len) = e.error_len() {
                out.push('\u{FFFD}');
                raw_buf.drain(..valid_len + err_len);
                let rest = std::mem::take(raw_buf);
                if !rest.is_empty() {
                    out.push_str(&decode_utf8_incremental(raw_buf, &rest));
                }
            } else {
                raw_buf.drain(..valid_len);
            }
            out
        }
    }
}

fn format_pending_tool_calls(pending: &mut BTreeMap<i64, PendingOllamaToolCall>) -> Option<Value> {
    if pending.is_empty() {
        return None;
    }
    let calls: Vec<Value> = std::mem::take(pending)
        .into_values()
        .map(|tc| {
            let args = if tc.arguments.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str::<Value>(&tc.arguments).unwrap_or_else(|_| json!({}))
            };
            json!({
                "function": {
                    "name": tc.name,
                    "arguments": args
                }
            })
        })
        .collect();
    if calls.is_empty() {
        None
    } else {
        Some(Value::Array(calls))
    }
}

fn ollama_now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn build_ollama_chunk(
    model: &str,
    content: &str,
    thinking: Option<&str>,
    tool_calls: Option<&Value>,
    done: bool,
    done_reason: Option<&str>,
) -> String {
    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    message.insert("content".into(), json!(content));
    if let Some(t) = thinking.filter(|s| !s.is_empty()) {
        message.insert("thinking".into(), json!(t));
    }
    if let Some(tc) = tool_calls {
        message.insert("tool_calls".into(), tc.clone());
    }
    let mut obj = Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("created_at".into(), json!(ollama_now_iso()));
    obj.insert("message".into(), Value::Object(message));
    obj.insert("done".into(), json!(done));
    if done {
        obj.insert("done_reason".into(), json!(done_reason.unwrap_or("stop")));
    }
    format!("{}\n", Value::Object(obj))
}

fn convert_openai_tool_calls_to_ollama(tcs: &[Value]) -> Value {
    let items: Vec<Value> = tcs
        .iter()
        .filter_map(|tc| {
            let func = tc.get("function")?;
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            if name.is_empty() {
                return None;
            }
            let args = match func.get("arguments") {
                Some(Value::String(s)) => {
                    serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                }
                Some(Value::Object(m)) => Value::Object(m.clone()),
                _ => json!({}),
            };
            Some(json!({
                "function": {
                    "name": name,
                    "arguments": args
                }
            }))
        })
        .collect();
    Value::Array(items)
}

/// Convert an OpenAI Chat Completion response (either `text/event-stream` SSE or
/// `application/json`) into Ollama native `/api/chat` NDJSON framing.
pub async fn transform_response_to_ollama(resp: Response, fallback_model: &str) -> Response {
    if !resp.status().is_success() {
        return resp;
    }
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("application/x-ndjson") {
        return resp;
    }

    let model_name = fallback_model.to_string();

    // Non-streaming JSON → single Ollama NDJSON line with `done: true`
    if !ct.contains("text/event-stream") {
        let (parts, body) = resp.into_parts();
        let bytes = body
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
            return Response::from_parts(parts, Body::from(bytes));
        };
        let model = parsed
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&model_name);
        let choice = parsed.get("choices").and_then(|c| c.get(0));
        let msg = choice.and_then(|c| c.get("message"));
        let content = msg
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let thinking = msg.and_then(|m| {
            m.get("reasoning_content")
                .or_else(|| m.get("reasoning"))
                .and_then(Value::as_str)
        });
        let tool_calls = msg
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| convert_openai_tool_calls_to_ollama(a));
        let finish_reason = choice
            .and_then(|c| c.get("finish_reason"))
            .and_then(Value::as_str);

        let line = build_ollama_chunk(
            model,
            content,
            thinking,
            tool_calls.as_ref(),
            true,
            finish_reason,
        );
        let mut out = Response::new(Body::from(line));
        *out.status_mut() = StatusCode::OK;
        out.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        return out;
    }

    // Streaming OpenAI SSE → Ollama NDJSON stream (`open-sse/utils/ollamaTransform.js`)
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let mut stream = resp.into_body().into_data_stream();

    tokio::spawn(async move {
        let mut raw_utf8: Vec<u8> = Vec::new();
        let mut line_buf = String::new();
        let mut done_sent = false;
        let mut active_model = model_name;
        let mut pending_tool_calls: BTreeMap<i64, PendingOllamaToolCall> = BTreeMap::new();

        while let Some(Ok(chunk)) = stream.next().await {
            line_buf.push_str(&decode_utf8_incremental(&mut raw_utf8, &chunk));
            while let Some(nl) = line_buf.find('\n') {
                let raw = line_buf[..nl].trim().to_string();
                line_buf.drain(..=nl);
                let Some(rest) = raw.strip_prefix("data:") else {
                    continue;
                };
                let payload = rest.trim();
                if payload.is_empty() {
                    continue;
                }
                if payload == "[DONE]" {
                    if !done_sent {
                        let formatted_calls = format_pending_tool_calls(&mut pending_tool_calls);
                        let done_reason = if formatted_calls.is_some() {
                            "tool_calls"
                        } else {
                            "stop"
                        };
                        let line = build_ollama_chunk(
                            &active_model,
                            "",
                            None,
                            formatted_calls.as_ref(),
                            true,
                            Some(done_reason),
                        );
                        let _ = tx.send(Ok(Bytes::from(line))).await;
                    }
                    return;
                }
                let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
                    continue;
                };
                if let Some(m) = parsed.get("model").and_then(Value::as_str) {
                    if !m.is_empty() {
                        active_model = m.to_string();
                    }
                }
                let Some(choice) = parsed.get("choices").and_then(|c| c.get(0)) else {
                    continue;
                };
                let delta = choice.get("delta");
                let content = delta
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let thinking = delta.and_then(|d| {
                    d.get("reasoning_content")
                        .or_else(|| d.get("reasoning"))
                        .and_then(Value::as_str)
                });
                if let Some(tcs) = delta
                    .and_then(|d| d.get("tool_calls"))
                    .and_then(Value::as_array)
                {
                    for tc in tcs {
                        let idx = tc.get("index").and_then(Value::as_i64).unwrap_or(0);
                        let entry = pending_tool_calls.entry(idx).or_default();
                        if let Some(func) = tc.get("function") {
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                entry.name.push_str(name);
                            }
                            if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                                entry.arguments.push_str(args);
                            }
                        }
                    }
                }

                if !content.is_empty() || thinking.is_some_and(|s| !s.is_empty()) {
                    let line =
                        build_ollama_chunk(&active_model, content, thinking, None, false, None);
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        return;
                    }
                }

                if let Some(fr) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let formatted_calls = format_pending_tool_calls(&mut pending_tool_calls);
                    if !done_sent {
                        done_sent = true;
                        let line = build_ollama_chunk(
                            &active_model,
                            "",
                            None,
                            formatted_calls.as_ref(),
                            true,
                            Some(fr),
                        );
                        if tx.send(Ok(Bytes::from(line))).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        if !done_sent {
            let formatted_calls = format_pending_tool_calls(&mut pending_tool_calls);
            let done_reason = if formatted_calls.is_some() {
                "tool_calls"
            } else {
                "stop"
            };
            let line = build_ollama_chunk(
                &active_model,
                "",
                None,
                formatted_calls.as_ref(),
                true,
                Some(done_reason),
            );
            let _ = tx.send(Ok(Bytes::from(line))).await;
        }
    });

    let mut out = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    *out.status_mut() = StatusCode::OK;
    out.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    out.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    out.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn transforms_openai_sse_to_ollama_ndjson() {
        let sse = concat!(
            "data: {\"id\":\"1\",\"model\":\"llama3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hi \"}}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"llama3\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"there\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut resp = Response::new(Body::from(sse));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        let out = transform_response_to_ollama(resp, "llama3").await;
        assert_eq!(
            out.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/x-ndjson")
        );
        assert_eq!(
            out.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        let body = out.into_body().collect().await.unwrap().to_bytes();
        let lines: Vec<Value> = String::from_utf8_lossy(&body)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["message"]["content"], json!("Hi "));
        assert_eq!(lines[0]["done"], json!(false));
        assert_eq!(lines[1]["message"]["content"], json!("there"));
        assert_eq!(lines[2]["done"], json!(true));
    }

    #[tokio::test]
    async fn accumulates_streaming_tool_call_deltas() {
        let sse = concat!(
            "data: {\"id\":\"1\",\"model\":\"llama3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"llama3\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Tokyo\\\"}\"}}]}}]}\n\n",
            "data: {\"id\":\"1\",\"model\":\"llama3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut resp = Response::new(Body::from(sse));
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        let out = transform_response_to_ollama(resp, "llama3").await;
        let body = out.into_body().collect().await.unwrap().to_bytes();
        let lines: Vec<Value> = String::from_utf8_lossy(&body)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["done"], json!(true));
        assert_eq!(lines[0]["done_reason"], json!("tool_calls"));
        assert_eq!(
            lines[0]["message"]["tool_calls"],
            json!([{
                "function": {
                    "name": "get_weather",
                    "arguments": { "city": "Tokyo" }
                }
            }])
        );
    }
}

//! OpenAI SSE / JSON → Ollama native `/api/chat` NDJSON response transformer
//! (reference: `open-sse/utils/ollamaTransform.js`).

use axum::body::{Body, Bytes};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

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

    // Streaming OpenAI SSE → Ollama NDJSON stream
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let mut stream = resp.into_body().into_data_stream();

    tokio::spawn(async move {
        let mut line_buf = String::new();
        let mut done_sent = false;
        let mut active_model = model_name;

        while let Some(Ok(chunk)) = stream.next().await {
            line_buf.push_str(&String::from_utf8_lossy(&chunk));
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
                        done_sent = true;
                        let line =
                            build_ollama_chunk(&active_model, "", None, None, true, Some("stop"));
                        let _ = tx.send(Ok(Bytes::from(line))).await;
                    }
                    break;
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
                let tool_calls = delta
                    .and_then(|d| d.get("tool_calls"))
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                    .map(|a| convert_openai_tool_calls_to_ollama(a));

                if !content.is_empty()
                    || thinking.is_some_and(|s| !s.is_empty())
                    || tool_calls.is_some()
                {
                    let line = build_ollama_chunk(
                        &active_model,
                        content,
                        thinking,
                        tool_calls.as_ref(),
                        false,
                        None,
                    );
                    if tx.send(Ok(Bytes::from(line))).await.is_err() {
                        return;
                    }
                }

                if let Some(fr) = choice
                    .get("finish_reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if !done_sent {
                        done_sent = true;
                        let line =
                            build_ollama_chunk(&active_model, "", None, None, true, Some(fr));
                        if tx.send(Ok(Bytes::from(line))).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        if !done_sent {
            let line = build_ollama_chunk(&active_model, "", None, None, true, Some("stop"));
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
}

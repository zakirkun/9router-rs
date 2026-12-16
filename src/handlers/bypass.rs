//! Bypass handler for Claude Code CLI utility requests (warmup, count, title, naming)
//! (reference: `open-sse/utils/bypassHandler.js`).

use crate::formats::{detect_format, Format};
use crate::stream::sse::{format_sse, SSE_DONE};
use crate::translator::{translate_response, StreamState};
use axum::body::Body;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

const DEFAULT_BYPASS_TEXT: &str = "CLI Command Execution: Clear Terminal";

/// Skip patterns from `open-sse/config/runtimeConfig.js` (`SKIP_PATTERNS`).
const SKIP_PATTERNS: &[&str] = &["Please write a 5-10 word title for the following conversation:"];

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Check Claude CLI bypass patterns; returns `Some(Response)` when bypassed.
pub fn handle_bypass_request(
    body: &Value,
    model: &str,
    user_agent: &str,
    cc_filter_naming: bool,
) -> Option<Response> {
    if !user_agent.contains("claude-cli") {
        return None;
    }
    let messages = body.get("messages").and_then(Value::as_array)?;
    if messages.is_empty() {
        return None;
    }

    let mut should_bypass = false;
    let mut naming_bypass = false;

    // Pattern 1: Title extraction (assistant message content[0].text === "{")
    if let Some(last) = messages.last() {
        let is_assistant = last.get("role").and_then(Value::as_str) == Some("assistant");
        let first_text = last
            .get("content")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str);
        if is_assistant && first_text == Some("{") {
            should_bypass = true;
        }
    }

    // Pattern 2: Warmup
    if !should_bypass {
        let first_text = extract_text(messages.first().and_then(|m| m.get("content")));
        if first_text == "Warmup" {
            should_bypass = true;
        }
    }

    // Pattern 3: Count
    if !should_bypass
        && messages.len() == 1
        && messages[0].get("role").and_then(Value::as_str) == Some("user")
        && extract_text(messages[0].get("content")) == "count"
    {
        should_bypass = true;
    }

    // Pattern 4: Skip patterns
    if !should_bypass {
        let user_text = messages
            .iter()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .map(|m| extract_text(m.get("content")))
            .collect::<Vec<_>>()
            .join(" ");
        if SKIP_PATTERNS.iter().any(|p| user_text.contains(p)) {
            should_bypass = true;
        }
    }

    // Pattern 5: CC naming request (topic title extraction by Claude Code CLI)
    if !should_bypass && cc_filter_naming {
        let system_from_messages = messages
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("system"))
            .map(|m| extract_text(m.get("content")))
            .unwrap_or_default();
        let system_from_body = match body.get("system") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter(|s| s.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|s| s.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        let system_text = if !system_from_messages.is_empty() {
            system_from_messages
        } else {
            system_from_body
        };
        if system_text.contains("isNewTopic") {
            should_bypass = true;
            naming_bypass = true;
        }
    }

    if !should_bypass {
        return None;
    }

    let source_format = detect_format(body);
    let stream = body.get("stream").and_then(Value::as_bool) != Some(false);

    let text = if naming_bypass {
        let user_text = messages
            .iter()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .map(|m| extract_text(m.get("content")))
            .unwrap_or_default();
        let title = user_text
            .split_whitespace()
            .take(3)
            .collect::<Vec<_>>()
            .join(" ");
        json!({ "isNewTopic": true, "title": title }).to_string()
    } else {
        DEFAULT_BYPASS_TEXT.to_string()
    };

    Some(if stream {
        create_streaming_response(source_format, model, &text)
    } else {
        create_non_streaming_response(source_format, model, &text)
    })
}

fn create_openai_response(model: &str, text: &str) -> Value {
    let now_ms = chrono::Utc::now().timestamp_millis();
    json!({
        "id": format!("chatcmpl-{now_ms}"),
        "object": "chat.completion",
        "created": now_ms / 1000,
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": text,
            },
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": 1,
            "completion_tokens": 1,
            "total_tokens": 2,
        }
    })
}

fn create_openai_streaming_chunks(complete: &Value) -> [Value; 2] {
    let id = complete.get("id").cloned().unwrap_or(Value::Null);
    let created = complete.get("created").cloned().unwrap_or(Value::Null);
    let model = complete.get("model").cloned().unwrap_or(Value::Null);
    let content = complete
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .cloned()
        .unwrap_or_else(|| json!(""));
    let usage = complete.get("usage").cloned().unwrap_or(Value::Null);

    [
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {
                    "role": "assistant",
                    "content": content,
                },
                "finish_reason": null,
            }]
        }),
        json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop",
            }],
            "usage": usage,
        }),
    ]
}

fn create_streaming_response(source_format: Format, model: &str, text: &str) -> Response {
    let openai_resp = create_openai_response(model, text);
    let chunks = create_openai_streaming_chunks(&openai_resp);
    let mut state = StreamState::new(source_format);
    state.model = Some(model.to_string());

    let mut out = String::new();
    for chunk in chunks {
        for item in translate_response(Format::OpenAi, source_format, Some(chunk), &mut state) {
            out.push_str(&format_sse(item, source_format));
        }
    }
    for item in translate_response(Format::OpenAi, source_format, None, &mut state) {
        out.push_str(&format_sse(item, source_format));
    }
    out.push_str(SSE_DONE);

    let mut resp = Response::new(Body::from(out));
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
    resp
}

fn create_non_streaming_response(source_format: Format, model: &str, text: &str) -> Response {
    let openai_resp = create_openai_response(model, text);
    let body_val = if source_format == Format::OpenAi {
        openai_resp
    } else {
        let mut state = StreamState::new(source_format);
        state.model = Some(model.to_string());
        let mut translated = Vec::new();
        for chunk in create_openai_streaming_chunks(&openai_resp) {
            translated.extend(translate_response(
                Format::OpenAi,
                source_format,
                Some(chunk),
                &mut state,
            ));
        }
        translated.extend(translate_response(
            Format::OpenAi,
            source_format,
            None,
            &mut state,
        ));
        merge_chunks_to_response(translated, source_format)
    };

    let bytes = serde_json::to_vec(&body_val).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::OK;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

fn merge_chunks_to_response(chunks: Vec<Value>, source_format: Format) -> Value {
    if chunks.is_empty() {
        return create_openai_response("unknown", DEFAULT_BYPASS_TEXT);
    }
    if source_format == Format::Claude {
        let has_stop = chunks
            .iter()
            .any(|c| c.get("type").and_then(Value::as_str) == Some("message_stop"));
        if has_stop {
            let msg_start = chunks
                .iter()
                .find(|c| c.get("type").and_then(Value::as_str) == Some("message_start"));
            let msg_delta = chunks
                .iter()
                .find(|c| c.get("type").and_then(Value::as_str) == Some("message_delta"));
            if let Some(mut msg) = msg_start.and_then(|s| s.get("message")).cloned() {
                let start_usage = msg.get("usage").and_then(Value::as_object).cloned();
                let delta_usage = msg_delta
                    .and_then(|d| d.get("usage"))
                    .and_then(Value::as_object)
                    .cloned();
                if start_usage.is_some() || delta_usage.is_some() {
                    let mut merged = start_usage.clone().unwrap_or_default();
                    if let Some(du) = delta_usage {
                        for (k, v) in du {
                            merged.insert(k, v);
                        }
                    }
                    if let Some(su) = start_usage {
                        for k in [
                            "cache_read_input_tokens",
                            "cache_creation_input_tokens",
                            "input_tokens",
                        ] {
                            if let Some(v) = su.get(k) {
                                merged.insert(k.to_string(), v.clone());
                            }
                        }
                    }
                    if let Some(obj) = msg.as_object_mut() {
                        obj.insert("usage".into(), Value::Object(merged));
                    }
                }
                return msg;
            }
        }
    }
    chunks
        .into_iter()
        .last()
        .unwrap_or_else(|| create_openai_response("unknown", DEFAULT_BYPASS_TEXT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[test]
    fn skips_non_claude_cli() {
        let body = json!({"messages": [{"role": "user", "content": "Warmup"}]});
        assert!(handle_bypass_request(&body, "claude-sonnet-4", "curl/8.0", false).is_none());
    }

    #[tokio::test]
    async fn warmup_and_naming_bypass() {
        let body = json!({"stream": false, "messages": [{"role": "user", "content": "Warmup"}]});
        let resp = handle_bypass_request(&body, "claude-sonnet-4", "claude-cli/2.1", false)
            .expect("warmup bypassed");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            val["choices"][0]["message"]["content"],
            json!(DEFAULT_BYPASS_TEXT)
        );

        // OpenAI-format naming bypass (non-streaming)
        let naming_body = json!({
            "stream": false,
            "messages": [
                {"role": "system", "content": "Check isNewTopic and extract title"},
                {"role": "user", "content": "Fix database connection pooling bug now"}
            ]
        });
        let resp = handle_bypass_request(&naming_body, "m", "claude-cli/2.1", true)
            .expect("naming bypassed");
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let val: Value = serde_json::from_slice(&bytes).unwrap();
        let inner: Value =
            serde_json::from_str(val["choices"][0]["message"]["content"].as_str().unwrap())
                .unwrap();
        assert_eq!(inner["isNewTopic"], json!(true));
        assert_eq!(inner["title"], json!("Fix database connection"));

        // Claude-format naming bypass (streaming SSE)
        let claude_naming = json!({
            "stream": true,
            "system": "Check isNewTopic and extract title",
            "messages": [{"role": "user", "content": "Fix database connection pooling bug now"}]
        });
        let resp = handle_bypass_request(&claude_naming, "claude-sonnet-4", "claude-cli/2.1", true)
            .expect("claude naming bypassed");
        let sse = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(sse.contains("event: message_start"));
        assert!(sse.contains("Fix database connection"));
    }
}

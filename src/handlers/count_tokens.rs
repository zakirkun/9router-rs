//! `POST /v1/messages/count_tokens` handler
//! (reference: `src/app/api/v1/messages/count_tokens/route.js`).

use axum::body::Body;
use axum::body::Bytes;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};

fn count_value_chars(value: Option<&Value>) -> usize {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::String(s)) => s.encode_utf16().count(),
        Some(Value::Number(n)) => n.to_string().len(),
        Some(Value::Bool(b)) => {
            if *b {
                4
            } else {
                5
            }
        }
        Some(Value::Array(arr)) => arr.iter().map(|item| count_value_chars(Some(item))).sum(),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| k.encode_utf16().count() + count_value_chars(Some(v)))
            .sum(),
    }
}

fn count_content_block_chars(block: &Value) -> usize {
    match block {
        Value::Null => 0,
        Value::String(s) => s.encode_utf16().count(),
        Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
            Some("text") => count_value_chars(obj.get("text")),
            Some("tool_use") => {
                count_value_chars(obj.get("name")) + count_value_chars(obj.get("input"))
            }
            Some("tool_result") => count_value_chars(obj.get("content")),
            Some("thinking") => count_value_chars(obj.get("thinking")),
            _ => count_value_chars(Some(block)),
        },
        other => count_value_chars(Some(other)),
    }
}

fn count_message_chars(message: &Value) -> usize {
    let Some(obj) = message.as_object() else {
        return 0;
    };
    match obj.get("content") {
        Some(Value::String(s)) => s.encode_utf16().count(),
        Some(Value::Array(arr)) => arr.iter().map(count_content_block_chars).sum(),
        other => count_value_chars(other),
    }
}

/// `estimateAnthropicInputTokens(body)`.
pub fn estimate_anthropic_input_tokens(body: &Value) -> u64 {
    let mut total_chars =
        count_value_chars(body.get("system")) + count_value_chars(body.get("tools"));
    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for msg in messages {
            total_chars += count_message_chars(msg);
        }
    }
    total_chars.div_ceil(4) as u64
}

fn cors_json(status: StatusCode, body: &Value) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = status;
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("*"),
    );
    resp
}

/// `POST /v1/messages/count_tokens`.
pub async fn handle_count_tokens(body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return cors_json(
            StatusCode::BAD_REQUEST,
            &json!({ "error": "Invalid JSON body" }),
        );
    };
    let input_tokens = estimate_anthropic_input_tokens(&body);
    cors_json(StatusCode::OK, &json!({ "input_tokens": input_tokens }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_tokens_like_reference() {
        let body = json!({
            "system": "You are helpful.",
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "Hello world!"}]},
                {"role": "assistant", "content": [{"type": "tool_use", "name": "read", "input": {"path": "a.rs"}}]}
            ]
        });
        // "You are helpful." (16) + "Hello world!" (12) + "read" (4) + "path"(4) + "a.rs"(4) = 40 -> 10 tokens
        assert_eq!(estimate_anthropic_input_tokens(&body), 10);
    }
}

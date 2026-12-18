//! SSE parsing, formatting, validation and terminal error frames
//! (reference: `open-sse/utils/{streamHelpers,sseConstants,responsesStreamHelpers}.js`).

use crate::error::build_error_body;
use crate::formats::Format;
use serde_json::{json, Value};

pub const SSE_DONE: &str = "data: [DONE]\n\n";

/// Result of parsing one SSE or NDJSON line (`parseSSELine`).
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedLine {
    Done,
    Json(Value),
}

/// `parseSSELine(line, format)`.
pub fn parse_sse_line(line: &str, format: Option<Format>) -> Option<ParsedLine> {
    if line.is_empty() {
        return None;
    }
    if matches!(format, Some(Format::Ollama | Format::CommandCode)) {
        let trimmed = line.trim();
        if trimmed.starts_with('{') {
            return serde_json::from_str::<Value>(trimmed)
                .ok()
                .map(ParsedLine::Json);
        }
        if format == Some(Format::Ollama) {
            return None;
        }
    }
    let rest = line.strip_prefix("data:")?;
    let data = rest.trim();
    if data == "[DONE]" {
        return Some(ParsedLine::Done);
    }
    serde_json::from_str::<Value>(data)
        .ok()
        .map(ParsedLine::Json)
}

/// `hasValuableContent(chunk, format)`.
pub fn has_valuable_content(chunk: &Value, format: Format) -> bool {
    if format == Format::OpenAi {
        if let Some(choice) = chunk.get("choices").and_then(|c| c.get(0)) {
            if let Some(delta) = choice.get("delta") {
                let has_content = delta.get("content").is_some_and(|c| {
                    c.as_str().is_some_and(|s| !s.is_empty())
                        || c.as_array().is_some_and(|a| !a.is_empty())
                });
                let has_reasoning = delta
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                let has_tools = delta
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                let has_finish = crate::translator::concerns::truthy(choice.get("finish_reason"));
                let has_role = crate::translator::concerns::truthy(delta.get("role"));
                return has_content || has_reasoning || has_tools || has_finish || has_role;
            }
        }
    }
    if format == Format::Claude
        && chunk.get("type").and_then(Value::as_str) == Some("content_block_delta")
    {
        let delta = chunk.get("delta");
        let has_text = delta
            .and_then(|d| d.get("text"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_thinking = delta
            .and_then(|d| d.get("thinking"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let has_json = delta
            .and_then(|d| d.get("partial_json"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        return has_text || has_thinking || has_json;
    }
    true
}

/// `fixInvalidId(parsed)`: rewrite generic/short ids to `chatcmpl-...`.
pub fn fix_invalid_id(parsed: &mut Value) -> bool {
    let needs_fix = parsed
        .get("id")
        .and_then(Value::as_str)
        .is_some_and(|id| id == "chat" || id == "completion" || id.len() < 8);
    if !needs_fix {
        return false;
    }
    let fallback = parsed
        .get("extend_fields")
        .and_then(|e| e.get("requestId").or_else(|| e.get("traceId")))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("{:x}", chrono::Utc::now().timestamp_millis()));
    if let Some(obj) = parsed.as_object_mut() {
        obj.insert("id".into(), Value::String(format!("chatcmpl-{fallback}")));
    }
    true
}

fn clean_usage_payload(mut payload: Value) -> Value {
    let Some(obj) = payload.as_object_mut() else {
        return payload;
    };
    if let Some(usage) = obj.get("usage") {
        if usage.is_null() {
            obj.remove("usage");
        } else if usage.get("perf_metrics").is_some_and(Value::is_null) {
            if let Some(u) = obj.get_mut("usage").and_then(Value::as_object_mut) {
                u.remove("perf_metrics");
            }
        }
    }
    if let Some(resp) = obj.get_mut("response") {
        if resp.is_object() {
            let taken = std::mem::replace(resp, Value::Null);
            *resp = clean_usage_payload(taken);
        }
    }
    payload
}

/// `formatSSE(data, sourceFormat)`.
pub fn format_sse(data: Value, source_format: Format) -> String {
    if data.is_null() {
        return "data: null\n\n".to_string();
    }
    if data.get("done") == Some(&Value::Bool(true))
        && data.as_object().is_some_and(|m| m.len() == 1)
    {
        return SSE_DONE.to_string();
    }
    if let (Some(event), Some(inner)) = (
        data.get("event")
            .and_then(Value::as_str)
            .map(str::to_string),
        data.get("data").filter(|v| !v.is_null()).cloned(),
    ) {
        let cleaned = clean_usage_payload(inner);
        return format!("event: {event}\ndata: {cleaned}\n\n");
    }
    let cleaned = clean_usage_payload(data);
    if source_format == Format::Claude {
        if let Some(t) = cleaned.get("type").and_then(Value::as_str) {
            return format!("event: {t}\ndata: {cleaned}\n\n");
        }
    }
    format!("data: {cleaned}\n\n")
}

/// `getOpenAIResponsesEventName(eventName, chunk)`.
pub fn get_responses_event_name(event_name: Option<&str>, chunk: &Value) -> Option<String> {
    if let Some(e) = event_name.filter(|s| !s.is_empty()) {
        return Some(e.to_string());
    }
    chunk
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string)
}

/// `isOpenAIResponsesTerminalEvent(eventName, chunk)`.
pub fn is_responses_terminal_event(event_name: Option<&str>, chunk: &Value) -> bool {
    let evt = get_responses_event_name(event_name, chunk);
    if matches!(
        evt.as_deref(),
        Some("response.completed" | "response.done" | "response.failed" | "error")
    ) {
        return true;
    }
    matches!(
        chunk
            .get("response")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str),
        Some("completed" | "failed")
    )
}

/// `formatIncompleteOpenAIResponsesStreamFailure()`.
pub fn format_incomplete_responses_failure() -> String {
    let id = format!("resp_{}", chrono::Utc::now().timestamp_millis());
    format_sse(
        json!({
            "event": "response.failed",
            "data": {
                "type": "response.failed",
                "response": {
                    "id": id,
                    "status": "failed",
                    "error": {
                        "type": "stream_error",
                        "code": "stream_disconnected",
                        "message": "stream closed before response.completed"
                    }
                }
            }
        }),
        Format::OpenAiResponses,
    )
}

/// `buildAbortedResponsesTerminalBytes()`.
pub fn build_aborted_responses_terminal_bytes() -> bytes::Bytes {
    bytes::Bytes::from(format!(
        "{}{SSE_DONE}",
        format_incomplete_responses_failure()
    ))
}

/// `buildStreamErrorBytes(statusCode, message, clientFormat)`.
pub fn build_stream_error_bytes(status: u16, message: &str, client_format: Format) -> bytes::Bytes {
    let body = build_error_body(status, message);
    let error = body
        .get("error")
        .cloned()
        .unwrap_or_else(|| json!({ "message": message }));
    let sse = if client_format == Format::Claude {
        format_sse(json!({ "type": "error", "error": error }), Format::Claude)
    } else {
        format!(
            "{}{SSE_DONE}",
            format_sse(json!({ "error": error }), client_format)
        )
    };
    bytes::Bytes::from(sse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_and_ollama() {
        assert_eq!(parse_sse_line("data: [DONE]", None), Some(ParsedLine::Done));
        assert_eq!(
            parse_sse_line("data: {\"a\":1}", None),
            Some(ParsedLine::Json(json!({"a":1})))
        );
        assert_eq!(parse_sse_line("event: ping", None), None);
        assert_eq!(
            parse_sse_line("{\"done\":true}", Some(Format::Ollama)),
            Some(ParsedLine::Json(json!({"done":true})))
        );
    }

    #[test]
    fn formats_claude_responses_and_openai() {
        assert_eq!(
            format_sse(json!({"type":"message_stop"}), Format::Claude),
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
        );
        assert_eq!(
            format_sse(
                json!({"event":"response.done","data":{"type":"response.done","usage":null}}),
                Format::OpenAiResponses
            ),
            "event: response.done\ndata: {\"type\":\"response.done\"}\n\n"
        );
        assert!(
            String::from_utf8(build_stream_error_bytes(504, "stall", Format::OpenAi).to_vec())
                .unwrap()
                .ends_with(SSE_DONE)
        );
    }
}

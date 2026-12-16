//! OpenAI completion → Claude message (reference: `open-sse/translator/concerns/claudeMessage.js`).
//!
//! OWNER: translator agent "claude".

use crate::translator::concerns::finish_reason::from_openai_finish;
use crate::translator::concerns::{js_string, truthy};
use crate::translator::schema::{claude_block, responses_item, role, MODEL_FALLBACK};
use serde_json::{json, Map, Value};

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn parse_tool_arguments(value: Option<&Value>) -> Value {
    let Some(val) = value else {
        return json!({});
    };
    if !truthy(Some(val)) {
        return json!({});
    }
    match val {
        Value::Object(_) | Value::Array(_) => val.clone(),
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        // In JS, JSON.parse(123) -> 123, JSON.parse(true) -> true.
        Value::Number(_) | Value::Bool(_) => val.clone(),
        Value::Null => json!({}),
    }
}

/// `openAICompletionToClaudeMessage(responseBody)`.
pub fn openai_completion_to_claude_message(body: Value) -> Value {
    let Some(choice) = body
        .get("choices")
        .and_then(|c| c.get(0))
        .filter(|c| truthy(Some(c)))
    else {
        return body;
    };

    let empty_obj = Map::new();
    let message = choice
        .get("message")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);
    let mut content: Vec<Value> = Vec::new();

    // `reasoning` (string) is the vendor alias some OpenAI-compatible upstreams use
    // (SenseNova, OpenRouter).
    let reasoning = message
        .get("reasoning_content")
        .filter(|v| truthy(Some(v)))
        .or_else(|| {
            message
                .get("provider_specific_fields")
                .and_then(|p| p.get("reasoning_content"))
                .filter(|v| truthy(Some(v)))
        })
        .or_else(|| {
            message
                .get("reasoning")
                .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
        });
    if let Some(r) = reasoning {
        let mut block = Map::new();
        block.insert("type".into(), json!(claude_block::THINKING));
        block.insert("thinking".into(), r.clone());
        content.push(Value::Object(block));
    }

    if let Some(Value::String(text)) = message.get("content") {
        if !text.is_empty() {
            let mut block = Map::new();
            block.insert("type".into(), json!(claude_block::TEXT));
            block.insert("text".into(), Value::String(text.clone()));
            content.push(Value::Object(block));
        }
    }

    if let Some(Value::Array(tool_calls)) = message.get("tool_calls") {
        for tool_call in tool_calls {
            let fn_obj = tool_call
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(&empty_obj);
            let id = tool_call
                .get("id")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(format!("toolu_{}_{}", now_ms(), content.len())));
            let name = fn_obj
                .get("name")
                .filter(|v| truthy(Some(v)))
                .or_else(|| tool_call.get("name").filter(|v| truthy(Some(v))))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let raw_args = fn_obj
                .get("arguments")
                .filter(|v| truthy(Some(v)))
                .or_else(|| tool_call.get("arguments").filter(|v| truthy(Some(v))));
            let mut block = Map::new();
            block.insert("type".into(), json!(claude_block::TOOL_USE));
            block.insert("id".into(), id);
            block.insert("name".into(), name);
            block.insert("input".into(), parse_tool_arguments(raw_args));
            content.push(Value::Object(block));
        }
    }

    if content.is_empty() {
        let mut block = Map::new();
        block.insert("type".into(), json!(claude_block::TEXT));
        block.insert("text".into(), Value::String(String::new()));
        content.push(Value::Object(block));
    }

    let usage = body
        .get("usage")
        .and_then(Value::as_object)
        .unwrap_or(&empty_obj);

    let raw_id = match body.get("id").filter(|v| truthy(Some(v))) {
        Some(v) => js_string(v),
        None => format!("msg_{}", now_ms()),
    };
    let id = raw_id
        .strip_prefix("chatcmpl-")
        .unwrap_or(&raw_id)
        .to_string();

    let model = body
        .get("model")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String(MODEL_FALLBACK.to_string()));

    let stop_reason = from_openai_finish(
        choice.get("finish_reason").and_then(Value::as_str),
        "claude",
    )
    .map(Value::String)
    .unwrap_or(Value::Null);

    let input_tokens = usage
        .get("prompt_tokens")
        .filter(|v| truthy(Some(v)))
        .or_else(|| usage.get("input_tokens").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| json!(0));
    let output_tokens = usage
        .get("completion_tokens")
        .filter(|v| truthy(Some(v)))
        .or_else(|| usage.get("output_tokens").filter(|v| truthy(Some(v))))
        .cloned()
        .unwrap_or_else(|| json!(0));

    let mut usage_out = Map::new();
    usage_out.insert("input_tokens".into(), input_tokens);
    usage_out.insert("output_tokens".into(), output_tokens);

    let mut out = Map::new();
    out.insert("id".into(), Value::String(id));
    out.insert("type".into(), json!(responses_item::MESSAGE));
    out.insert("role".into(), json!(role::ASSISTANT));
    out.insert("model".into(), model);
    out.insert("content".into(), Value::Array(content));
    out.insert("stop_reason".into(), stop_reason);
    out.insert("stop_sequence".into(), Value::Null);
    out.insert("usage".into(), Value::Object(usage_out));
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_text_reasoning_and_tool_calls() {
        let body = json!({
            "id": "chatcmpl-abc123",
            "model": "gpt-4o",
            "choices": [{
                "message": {
                    "role": "assistant",
                    "reasoning_content": "Let me think.",
                    "content": "Checking weather.",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": "get_weather",
                            "arguments": "{\"city\":\"Paris\"}"
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 12, "completion_tokens": 8 }
        });
        let out = openai_completion_to_claude_message(body);
        assert_eq!(out["id"], json!("abc123"));
        assert_eq!(out["type"], json!("message"));
        assert_eq!(out["role"], json!("assistant"));
        assert_eq!(out["model"], json!("gpt-4o"));
        assert_eq!(out["stop_reason"], json!("tool_use"));
        assert_eq!(out["stop_sequence"], Value::Null);
        assert_eq!(
            out["content"][0],
            json!({"type": "thinking", "thinking": "Let me think."})
        );
        assert_eq!(
            out["content"][1],
            json!({"type": "text", "text": "Checking weather."})
        );
        assert_eq!(
            out["content"][2],
            json!({"type": "tool_use", "id": "call_1", "name": "get_weather", "input": {"city": "Paris"}})
        );
        assert_eq!(
            out["usage"],
            json!({"input_tokens": 12, "output_tokens": 8})
        );
    }

    #[test]
    fn handles_empty_content_and_invalid_args() {
        let body = json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "function": { "name": "ping", "arguments": "not-json" }
                    }]
                },
                "finish_reason": "stop"
            }]
        });
        let out = openai_completion_to_claude_message(body);
        assert_eq!(out["model"], json!("unknown"));
        assert_eq!(out["content"][0]["type"], json!("tool_use"));
        assert_eq!(out["content"][0]["input"], json!({}));
        assert_eq!(out["stop_reason"], json!("end_turn"));
    }

    #[test]
    fn falls_back_to_empty_text_block() {
        let body = json!({
            "id": "x",
            "choices": [{ "message": { "role": "assistant" }, "finish_reason": "length" }]
        });
        let out = openai_completion_to_claude_message(body);
        assert_eq!(out["content"], json!([{"type": "text", "text": ""}]));
        assert_eq!(out["stop_reason"], json!("max_tokens"));
    }

    #[test]
    fn passes_through_without_choices() {
        let body = json!({"error": "bad"});
        assert_eq!(openai_completion_to_claude_message(body.clone()), body);
    }
}

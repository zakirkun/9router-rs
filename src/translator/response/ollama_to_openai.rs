//! Streaming & non-streaming response translator
//! (reference: `open-sse/translator/response/ollama-to-openai.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::finish_reason::to_openai_finish;
use crate::translator::concerns::tool_call::fallback_tool_call_id;
use crate::translator::concerns::usage::to_openai_usage;
use crate::translator::concerns::{build_chunk, js_string, js_stringify, truthy};
use crate::translator::schema::{openai_block, openai_finish, role};
use crate::translator::StreamState;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// Private per-stream state of this translator.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub initialized: bool,
    pub id: String,
    pub created: i64,
    pub model: Option<String>,
    pub had_tool_calls: bool,
    pub accumulated_content: String,
    pub accumulated_thinking: String,
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn convert_tool_calls(tool_calls: &[Value]) -> Value {
    let out: Vec<Value> = tool_calls
        .iter()
        .enumerate()
        .map(|(i, tc)| {
            let index = tc
                .get("function")
                .and_then(|f| f.get("index"))
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| json!(i));
            let id = tc
                .get("id")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(fallback_tool_call_id(Some(&json!(i)))));
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let arguments = match tc.get("function").and_then(|f| f.get("arguments")) {
                Some(Value::String(s)) => Value::String(s.clone()),
                Some(v) if truthy(Some(v)) => Value::String(js_stringify(v)),
                _ => Value::String("{}".to_string()),
            };
            json!({
                "index": index,
                "id": id,
                "type": openai_block::FUNCTION,
                "function": {
                    "name": name,
                    "arguments": arguments
                }
            })
        })
        .collect();
    Value::Array(out)
}

/// Convert Ollama NDJSON chunk to OpenAI SSE chunk.
pub fn ollama_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return Vec::new();
    };
    if !chunk.is_object() {
        return Vec::new();
    }

    if !state.ollama_to_openai.initialized {
        state.ollama_to_openai.initialized = true;
        state.ollama_to_openai.id = format!("chatcmpl-{}", now_millis());
        state.ollama_to_openai.created = now_secs();
        state.ollama_to_openai.model = chunk
            .get("model")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .or_else(|| state.model.clone());
    }

    let id = Value::String(state.ollama_to_openai.id.clone());
    let created = json!(state.ollama_to_openai.created);
    let model = state
        .ollama_to_openai
        .model
        .as_deref()
        .map(|m| Value::String(m.to_string()))
        .unwrap_or(Value::Null);

    if truthy(chunk.get("done")) {
        let usage = to_openai_usage(&chunk, "ollama").unwrap_or(Value::Null);
        let done_reason = chunk.get("done_reason").and_then(Value::as_str);
        let mut finish_reason = to_openai_finish(done_reason, "ollama");
        if done_reason == Some(openai_finish::TOOL_CALLS) || state.ollama_to_openai.had_tool_calls {
            finish_reason = openai_finish::TOOL_CALLS.to_string();
        }
        let mut done_chunk = build_chunk(&id, &created, &model, json!({}), Some(&finish_reason));
        if let Some(obj) = done_chunk.as_object_mut() {
            obj.insert("usage".into(), usage);
        }
        return vec![done_chunk];
    }

    let Some(message) = chunk.get("message").filter(|v| truthy(Some(v))) else {
        return Vec::new();
    };

    let content = message.get("content").and_then(Value::as_str).unwrap_or("");
    let thinking = message
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_calls = message.get("tool_calls").and_then(Value::as_array);

    if content.is_empty() && thinking.is_empty() && tool_calls.is_none() {
        return Vec::new();
    }

    if !content.is_empty() {
        state.ollama_to_openai.accumulated_content.push_str(content);
    }
    if !thinking.is_empty() {
        state
            .ollama_to_openai
            .accumulated_thinking
            .push_str(thinking);
    }

    let mut delta = Map::new();
    if !content.is_empty() {
        delta.insert("content".into(), Value::String(content.to_string()));
    }
    if !thinking.is_empty() {
        delta.insert(
            "reasoning_content".into(),
            Value::String(thinking.to_string()),
        );
    }
    if let Some(tcs) = tool_calls {
        state.ollama_to_openai.had_tool_calls = true;
        delta.insert("tool_calls".into(), convert_tool_calls(tcs));
    }

    vec![build_chunk(
        &id,
        &created,
        &model,
        Value::Object(delta),
        None,
    )]
}

/// `ollamaBodyToOpenAI(body)` for non-streaming Ollama responses.
pub fn ollama_body_to_openai(body: Value) -> Value {
    let msg = body.get("message").filter(|v| truthy(Some(v)));
    let content = msg
        .and_then(|m| m.get("content"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let thinking = msg
        .and_then(|m| m.get("thinking"))
        .filter(|v| truthy(Some(v)))
        .cloned();
    let tool_calls = msg
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array);

    let mut message = Map::new();
    message.insert("role".into(), json!(role::ASSISTANT));
    if let Some(c) = content {
        message.insert("content".into(), c);
    }
    if let Some(t) = thinking {
        message.insert("reasoning_content".into(), t);
    }
    let has_tools = tool_calls.is_some_and(|tcs| !tcs.is_empty());
    if let Some(tcs) = tool_calls {
        if !tcs.is_empty() {
            message.insert("tool_calls".into(), convert_tool_calls(tcs));
        }
    }
    if !message.contains_key("content") && !message.contains_key("tool_calls") {
        message.insert("content".into(), Value::String(String::new()));
    }

    let done_reason = body.get("done_reason").and_then(Value::as_str);
    let mut finish_reason = to_openai_finish(done_reason, "ollama");
    if has_tools {
        finish_reason = openai_finish::TOOL_CALLS.to_string();
    }

    let model = body
        .get("model")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String("ollama".to_string()));
    let usage = to_openai_usage(&body, "ollama").unwrap_or(Value::Null);

    json!({
        "id": format!("chatcmpl-{}", now_millis()),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason
        }],
        "usage": usage
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;

    #[test]
    fn streams_thinking_content_tools_and_done_usage() {
        let mut state = StreamState::new(Format::OpenAi);
        let c1 = ollama_to_openai_response(
            Some(json!({
                "model": "qwen3:8b",
                "message": { "role": "assistant", "thinking": "hmm", "content": "" },
                "done": false
            })),
            &mut state,
        );
        assert_eq!(c1.len(), 1);
        assert_eq!(
            c1[0]["choices"][0]["delta"],
            json!({ "reasoning_content": "hmm" })
        );

        let c2 = ollama_to_openai_response(
            Some(json!({
                "model": "qwen3:8b",
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "function": { "index": 0, "name": "ping", "arguments": { "host": "1.1.1.1" } }
                    }]
                },
                "done": false
            })),
            &mut state,
        );
        assert_eq!(
            c2[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            json!("ping")
        );

        let c3 = ollama_to_openai_response(
            Some(json!({
                "model": "qwen3:8b",
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 12,
                "eval_count": 8
            })),
            &mut state,
        );
        assert_eq!(c3[0]["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(
            c3[0]["usage"],
            json!({ "prompt_tokens": 12, "completion_tokens": 8, "total_tokens": 20 })
        );
    }

    #[test]
    fn converts_nonstream_body() {
        let out = ollama_body_to_openai(json!({
            "model": "llama3.2",
            "message": { "role": "assistant", "content": "Hello!" },
            "done": true,
            "done_reason": "stop",
            "prompt_eval_count": 5,
            "eval_count": 3
        }));
        assert_eq!(out["object"], json!("chat.completion"));
        assert_eq!(out["choices"][0]["message"]["content"], json!("Hello!"));
        assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
        assert_eq!(out["usage"]["total_tokens"], json!(8));
    }
}

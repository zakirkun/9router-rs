//! CommandCode (AI SDK v5 NDJSON) → OpenAI streaming response translator
//! (reference: `open-sse/translator/response/commandcode-to-openai.js`).

use crate::translator::StreamState;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct State {
    pub response_id: Option<String>,
    pub created: i64,
    pub chunk_index: usize,
    pub tool_index: usize,
    pub tool_index_by_id: HashMap<String, usize>,
    pub finish_reason: Option<String>,
}

fn ensure_meta(state: &mut StreamState, event_model: Option<&str>) -> (String, i64, String) {
    if state.commandcode_to_openai.response_id.is_none() {
        let now = chrono::Utc::now();
        state.commandcode_to_openai.response_id =
            Some(format!("chatcmpl-{}", now.timestamp_millis()));
        state.commandcode_to_openai.created = now.timestamp();
        if state.model.is_none() {
            state.model = event_model
                .map(str::to_string)
                .or_else(|| Some("commandcode".to_string()));
        }
    }
    (
        state
            .commandcode_to_openai
            .response_id
            .clone()
            .unwrap_or_else(|| "chatcmpl-cc".to_string()),
        state.commandcode_to_openai.created,
        state
            .model
            .clone()
            .unwrap_or_else(|| "commandcode".to_string()),
    )
}

fn map_finish(raw: &str) -> &'static str {
    match raw {
        "tool-calls" | "tool_calls" | "tool_use" => "tool_calls",
        "length" | "max_tokens" => "length",
        "content-filter" | "content_filter" => "content_filter",
        _ => "stop",
    }
}

fn make_chunk(
    id: &str,
    created: i64,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    })
}

/// Convert one CommandCode AI SDK v5 NDJSON event into OpenAI SSE chunk(s).
pub fn commandcode_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(event) = chunk else {
        return Vec::new();
    };
    if event.get("object").and_then(Value::as_str) == Some("chat.completion.chunk") {
        return vec![event];
    }
    let Some(ev_type) = event.get("type").and_then(Value::as_str) else {
        return Vec::new();
    };
    let (id, created, model) = ensure_meta(state, event.get("model").and_then(Value::as_str));

    match ev_type {
        "text-delta" => {
            let text = event
                .get("text")
                .or_else(|| event.get("delta"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.is_empty() {
                return Vec::new();
            }
            let mut delta = Map::new();
            if state.commandcode_to_openai.chunk_index == 0 {
                delta.insert("role".into(), json!("assistant"));
            }
            delta.insert("content".into(), json!(text));
            state.commandcode_to_openai.chunk_index += 1;
            vec![make_chunk(&id, created, &model, Value::Object(delta), None)]
        }
        "reasoning-delta" => {
            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() {
                return Vec::new();
            }
            let mut delta = Map::new();
            if state.commandcode_to_openai.chunk_index == 0 {
                delta.insert("role".into(), json!("assistant"));
            }
            delta.insert("reasoning_content".into(), json!(text));
            state.commandcode_to_openai.chunk_index += 1;
            vec![make_chunk(&id, created, &model, Value::Object(delta), None)]
        }
        "tool-input-start" => {
            let tcid = event
                .get("id")
                .or_else(|| event.get("toolCallId"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("call_{}", state.commandcode_to_openai.tool_index));
            let idx = *state
                .commandcode_to_openai
                .tool_index_by_id
                .entry(tcid.clone())
                .or_insert_with(|| {
                    let i = state.commandcode_to_openai.tool_index;
                    state.commandcode_to_openai.tool_index += 1;
                    i
                });
            let mut delta = Map::new();
            if state.commandcode_to_openai.chunk_index == 0 {
                delta.insert("role".into(), json!("assistant"));
            }
            delta.insert(
                "tool_calls".into(),
                json!([{
                    "index": idx,
                    "id": tcid,
                    "type": "function",
                    "function": {
                        "name": event.get("toolName").and_then(Value::as_str).unwrap_or(""),
                        "arguments": ""
                    }
                }]),
            );
            state.commandcode_to_openai.chunk_index += 1;
            vec![make_chunk(&id, created, &model, Value::Object(delta), None)]
        }
        "tool-input-delta" => {
            let tcid = event
                .get("id")
                .or_else(|| event.get("toolCallId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(&idx) = state.commandcode_to_openai.tool_index_by_id.get(tcid) else {
                return Vec::new();
            };
            let frag = event
                .get("delta")
                .or_else(|| event.get("inputTextDelta"))
                .and_then(Value::as_str)
                .unwrap_or("");
            vec![make_chunk(
                &id,
                created,
                &model,
                json!({
                    "tool_calls": [{
                        "index": idx,
                        "function": { "arguments": frag }
                    }]
                }),
                None,
            )]
        }
        "tool-call" => {
            let tcid = event
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or("");
            if tcid.is_empty()
                || state
                    .commandcode_to_openai
                    .tool_index_by_id
                    .contains_key(tcid)
            {
                return Vec::new();
            }
            let idx = state.commandcode_to_openai.tool_index;
            state.commandcode_to_openai.tool_index += 1;
            state
                .commandcode_to_openai
                .tool_index_by_id
                .insert(tcid.to_string(), idx);
            let args = match event.get("input") {
                Some(Value::String(s)) => s.clone(),
                Some(other) => other.to_string(),
                None => "{}".to_string(),
            };
            let mut delta = Map::new();
            if state.commandcode_to_openai.chunk_index == 0 {
                delta.insert("role".into(), json!("assistant"));
            }
            delta.insert(
                "tool_calls".into(),
                json!([{
                    "index": idx,
                    "id": tcid,
                    "type": "function",
                    "function": {
                        "name": event.get("toolName").and_then(Value::as_str).unwrap_or(""),
                        "arguments": args
                    }
                }]),
            );
            state.commandcode_to_openai.chunk_index += 1;
            vec![make_chunk(&id, created, &model, Value::Object(delta), None)]
        }
        "finish-step" => {
            if let Some(fr) = event.get("finishReason").and_then(Value::as_str) {
                state.commandcode_to_openai.finish_reason = Some(map_finish(fr).to_string());
            }
            if let Some(u) = event.get("usage") {
                state.usage = Some(u.clone());
            }
            Vec::new()
        }
        "finish" => {
            let fr = state
                .commandcode_to_openai
                .finish_reason
                .as_deref()
                .unwrap_or_else(|| {
                    map_finish(
                        event
                            .get("finishReason")
                            .and_then(Value::as_str)
                            .unwrap_or("stop"),
                    )
                })
                .to_string();
            state.finish_reason = Some(fr.clone());
            let mut final_chunk = make_chunk(&id, created, &model, json!({}), Some(&fr));
            let usage_src = event.get("totalUsage").or(state.usage.as_ref());
            if let Some(u) = usage_src {
                let prompt = u
                    .get("inputTokens")
                    .or_else(|| u.get("promptTokens"))
                    .or_else(|| u.get("prompt_tokens"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let comp = u
                    .get("outputTokens")
                    .or_else(|| u.get("completionTokens"))
                    .or_else(|| u.get("completion_tokens"))
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                if let Some(obj) = final_chunk.as_object_mut() {
                    obj.insert(
                        "usage".into(),
                        json!({
                            "prompt_tokens": prompt,
                            "completion_tokens": comp,
                            "total_tokens": prompt + comp,
                        }),
                    );
                }
            }
            vec![final_chunk]
        }
        _ => Vec::new(),
    }
}

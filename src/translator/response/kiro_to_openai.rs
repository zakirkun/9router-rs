//! Kiro / AWS CodeWhisperer → OpenAI (and direct Kiro → Claude) streaming response translator
//! (reference: `open-sse/translator/response/kiro-to-openai.js`,
//! `open-sse/translator/response/kiro-to-claude.js`).

use crate::translator::StreamState;
use serde_json::{json, Map, Value};

#[derive(Debug, Default)]
pub struct State {
    pub response_id: Option<String>,
    pub created: i64,
    pub chunk_index: usize,
    pub tool_index: usize,
    pub had_tool_use: bool,
}

fn ensure_meta(state: &mut StreamState) -> (String, i64, String) {
    if state.kiro_to_openai.response_id.is_none() {
        let now = chrono::Utc::now();
        state.kiro_to_openai.response_id = Some(format!("chatcmpl-{}", now.timestamp_millis()));
        state.kiro_to_openai.created = now.timestamp();
    }
    (
        state
            .kiro_to_openai
            .response_id
            .clone()
            .unwrap_or_else(|| "chatcmpl-kiro".to_string()),
        state.kiro_to_openai.created,
        state.model.clone().unwrap_or_else(|| "kiro".to_string()),
    )
}

fn build_chunk(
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

fn restore_name(state: &StreamState, raw: &str) -> String {
    state
        .tool_name_map
        .as_ref()
        .and_then(|m| m.get(raw))
        .cloned()
        .unwrap_or_else(|| raw.to_string())
}

/// Translate one Kiro / CodeWhisperer event into zero or more OpenAI SSE chunks.
pub fn kiro_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(data) = chunk else {
        return Vec::new();
    };

    // Already OpenAI chunk (from executor transform): restore sanitized tool names
    if data.get("object").and_then(Value::as_str) == Some("chat.completion.chunk")
        && data.get("choices").is_some()
    {
        let mut out = data;
        if let Some(map) = state.tool_name_map.as_ref().filter(|m| !m.is_empty()) {
            if let Some(choices) = out.get_mut("choices").and_then(Value::as_array_mut) {
                for choice in choices {
                    if let Some(tcs) = choice
                        .get_mut("delta")
                        .and_then(|d| d.get_mut("tool_calls"))
                        .and_then(Value::as_array_mut)
                    {
                        for tc in tcs {
                            if let Some(func) =
                                tc.get_mut("function").and_then(Value::as_object_mut)
                            {
                                if let Some(name) = func.get("name").and_then(Value::as_str) {
                                    if let Some(orig) = map.get(name) {
                                        func.insert("name".into(), json!(orig));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return vec![out];
    }

    let (id, created, model) = ensure_meta(state);
    let event_type = data
        .get("_eventType")
        .or_else(|| data.get("event"))
        .and_then(Value::as_str)
        .unwrap_or("");

    // assistantResponseEvent
    if event_type == "assistantResponseEvent" || data.get("assistantResponseEvent").is_some() {
        let content = data
            .get("assistantResponseEvent")
            .and_then(|e| e.get("content"))
            .or_else(|| data.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if content.is_empty() {
            return Vec::new();
        }
        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert("content".into(), json!(content));
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // reasoningContentEvent
    if event_type == "reasoningContentEvent" || data.get("reasoningContentEvent").is_some() {
        let rc = data.get("reasoningContentEvent").unwrap_or(&data);
        let text = rc
            .as_str()
            .or_else(|| rc.get("text").and_then(Value::as_str))
            .or_else(|| rc.get("content").and_then(Value::as_str))
            .or_else(|| data.get("content").and_then(Value::as_str))
            .unwrap_or("");
        if text.is_empty() {
            return Vec::new();
        }
        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert("reasoning_content".into(), json!(text));
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // toolUseEvent
    if event_type == "toolUseEvent" || data.get("toolUseEvent").is_some() {
        state.kiro_to_openai.had_tool_use = true;
        let tu = data.get("toolUseEvent").unwrap_or(&data);
        let tcid = tu
            .get("toolUseId")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("call_kiro_{}", state.kiro_to_openai.tool_index));
        let raw_name = tu.get("name").and_then(Value::as_str).unwrap_or("");
        let name = restore_name(state, raw_name);
        let args = match tu.get("input") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => "{}".to_string(),
        };
        let idx = state.kiro_to_openai.tool_index;
        state.kiro_to_openai.tool_index += 1;

        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert(
            "tool_calls".into(),
            json!([{
                "index": idx,
                "id": tcid,
                "type": "function",
                "function": { "name": name, "arguments": args }
            }]),
        );
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // usageEvent
    if event_type == "usageEvent" || data.get("usageEvent").is_some() {
        let u = data.get("usageEvent").unwrap_or(&data);
        let prompt = u
            .get("inputTokens")
            .or_else(|| u.get("prompt_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let comp = u
            .get("outputTokens")
            .or_else(|| u.get("completion_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        state.usage = Some(json!({
            "prompt_tokens": prompt,
            "completion_tokens": comp,
            "total_tokens": prompt + comp,
        }));
        return Vec::new();
    }

    // messageStopEvent / done
    if event_type == "messageStopEvent"
        || event_type == "done"
        || data.get("messageStopEvent").is_some()
    {
        let fr = if state.kiro_to_openai.had_tool_use {
            "tool_calls"
        } else {
            "stop"
        };
        state.finish_reason = Some(fr.to_string());
        let mut final_chunk = build_chunk(&id, created, &model, json!({}), Some(fr));
        if let Some(u) = state.usage.as_ref() {
            if let Some(obj) = final_chunk.as_object_mut() {
                obj.insert("usage".into(), u.clone());
            }
        }
        return vec![final_chunk];
    }

    Vec::new()
}

/// Direct `kiro -> claude` route pivoting through `kiro_to_openai` + `openai_to_claude`.
pub fn kiro_to_claude_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let openai_chunks = kiro_to_openai_response(chunk, state);
    let mut out = Vec::new();
    for c in openai_chunks {
        out.extend(
            crate::translator::response::openai_to_claude::openai_to_claude_response(
                Some(c),
                state,
            ),
        );
    }
    out
}

//! Streaming response translator (reference: `open-sse/translator/response/openai-to-antigravity.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::reasoning::extract_reasoning_text;
use crate::translator::concerns::{js_string, truthy};
use crate::translator::schema::{gemini_finish, gemini_role, openai_finish};
use crate::translator::StreamState;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// Accumulated incremental tool call across OpenAI streaming chunks.
#[derive(Debug, Clone, Default)]
pub struct ToolCallAccum {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// Private per-stream state of this translator.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub tool_call_accum: IndexMap<String, ToolCallAccum>,
    pub response_id: Option<String>,
    pub model_version: Option<String>,
    pub usage: Option<Value>,
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Parse canonical JS array-index key (`0` or non-zero-padded decimal `< 2^32 - 1`).
fn parse_js_array_index(key: &str) -> Option<u32> {
    if key == "0" {
        return Some(0);
    }
    if key.is_empty() || key.starts_with('0') || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = key.parse::<u32>().ok()?;
    if n == u32::MAX {
        None
    } else {
        Some(n)
    }
}

/// Keys of `tool_call_accum` in JS `Object.keys` order (array indices ascending, then insertion).
fn ordered_accum_keys(map: &IndexMap<String, ToolCallAccum>) -> Vec<String> {
    let mut numeric: Vec<(u32, String)> = Vec::new();
    let mut other: Vec<String> = Vec::new();
    for k in map.keys() {
        if let Some(n) = parse_js_array_index(k) {
            numeric.push((n, k.clone()));
        } else {
            other.push(k.clone());
        }
    }
    numeric.sort_by_key(|(n, _)| *n);
    let mut out: Vec<String> = numeric.into_iter().map(|(_, k)| k).collect();
    out.extend(other);
    out
}

/// Convert OpenAI SSE chunk to Antigravity SSE response chunk.
pub fn openai_to_antigravity_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return Vec::new();
    };

    let choice = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .filter(|c| truthy(Some(c)));
    let Some(choice) = choice else {
        if let Some(u) = chunk.get("usage").filter(|v| truthy(Some(v))) {
            state.openai_to_antigravity.usage = Some(u.clone());
        }
        return Vec::new();
    };

    let empty_obj = json!({});
    let delta = choice
        .get("delta")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&empty_obj);
    let finish_reason = choice
        .get("finish_reason")
        .filter(|v| truthy(Some(v)))
        .map(js_string);

    if state
        .openai_to_antigravity
        .response_id
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        let resp_id = chunk
            .get("id")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .unwrap_or_else(|| format!("resp_{}", now_millis()));
        state.openai_to_antigravity.response_id = Some(resp_id);
    }
    if state
        .openai_to_antigravity
        .model_version
        .as_deref()
        .unwrap_or("")
        .is_empty()
    {
        let mv = chunk
            .get("model")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .unwrap_or_default();
        state.openai_to_antigravity.model_version = Some(mv);
    }

    let mut parts: Vec<Value> = Vec::new();

    let reasoning_text = extract_reasoning_text(delta);
    if !reasoning_text.is_empty() {
        parts.push(json!({ "thought": true, "text": reasoning_text }));
    }

    if let Some(content) = delta.get("content").filter(|v| truthy(Some(v))) {
        parts.push(json!({ "text": content }));
    }

    if let Some(Value::Array(tool_calls)) = delta.get("tool_calls") {
        for tc in tool_calls {
            let idx_key = match tc.get("index") {
                None | Some(Value::Null) => "0".to_string(),
                Some(v) => js_string(v),
            };
            let accum = state
                .openai_to_antigravity
                .tool_call_accum
                .entry(idx_key)
                .or_default();
            if let Some(id) = tc.get("id").filter(|v| truthy(Some(v))) {
                accum.id = js_string(id);
            }
            if let Some(name) = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .filter(|v| truthy(Some(v)))
            {
                accum.name.push_str(&js_string(name));
            }
            if let Some(args) = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .filter(|v| truthy(Some(v)))
            {
                accum.arguments.push_str(&js_string(args));
            }
        }
        if parts.is_empty() && finish_reason.is_none() {
            return Vec::new();
        }
    }

    if finish_reason.is_some() {
        let keys = ordered_accum_keys(&state.openai_to_antigravity.tool_call_accum);
        for k in keys {
            if let Some(accum) = state.openai_to_antigravity.tool_call_accum.get(&k) {
                let args =
                    serde_json::from_str::<Value>(&accum.arguments).unwrap_or_else(|_| json!({}));
                let original_name = state
                    .tool_name_map
                    .as_ref()
                    .and_then(|m| m.get(&accum.name))
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| accum.name.clone());
                parts.push(json!({
                    "functionCall": {
                        "name": original_name,
                        "args": args
                    }
                }));
            }
        }
    }

    if parts.is_empty() && finish_reason.is_none() {
        return Vec::new();
    }

    if parts.is_empty() && finish_reason.is_some() {
        parts.push(json!({ "text": "" }));
    }

    let mut candidate = Map::new();
    candidate.insert(
        "content".into(),
        json!({ "role": gemini_role::MODEL, "parts": parts }),
    );

    if let Some(ref fr) = finish_reason {
        let mapped = match fr.as_str() {
            openai_finish::STOP | openai_finish::TOOL_CALLS => gemini_finish::STOP,
            openai_finish::LENGTH => gemini_finish::MAX_TOKENS,
            openai_finish::CONTENT_FILTER => gemini_finish::SAFETY,
            _ => gemini_finish::STOP,
        };
        candidate.insert("finishReason".into(), Value::String(mapped.to_string()));
    }

    let mut response = Map::new();
    response.insert(
        "candidates".into(),
        Value::Array(vec![Value::Object(candidate)]),
    );
    response.insert(
        "modelVersion".into(),
        Value::String(
            state
                .openai_to_antigravity
                .model_version
                .clone()
                .unwrap_or_default(),
        ),
    );
    response.insert(
        "responseId".into(),
        Value::String(
            state
                .openai_to_antigravity
                .response_id
                .clone()
                .unwrap_or_default(),
        ),
    );

    let usage = chunk
        .get("usage")
        .filter(|v| truthy(Some(v)))
        .or(state.openai_to_antigravity.usage.as_ref());
    if let Some(u) = usage {
        let mut usage_meta = Map::new();
        usage_meta.insert(
            "promptTokenCount".into(),
            u.get("prompt_tokens")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!(0)),
        );
        usage_meta.insert(
            "candidatesTokenCount".into(),
            u.get("completion_tokens")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!(0)),
        );
        usage_meta.insert(
            "totalTokenCount".into(),
            u.get("total_tokens")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!(0)),
        );
        if let Some(rt) = u
            .get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .filter(|v| truthy(Some(v)))
        {
            usage_meta.insert("thoughtsTokenCount".into(), rt.clone());
        }
        if let Some(ct) = u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .filter(|v| truthy(Some(v)))
        {
            usage_meta.insert("cachedContentTokenCount".into(), ct.clone());
        }
        response.insert("usageMetadata".into(), Value::Object(usage_meta));
    }

    vec![json!({ "response": Value::Object(response) })]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;

    #[test]
    fn accumulates_tool_calls_and_emits_on_finish() {
        let mut state = StreamState::new(Format::Antigravity);
        assert!(openai_to_antigravity_response(
            Some(json!({
                "id": "chatcmpl-1",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "function": { "name": "get_weather", "arguments": "{\"city\":" }
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            &mut state
        )
        .is_empty());

        assert!(openai_to_antigravity_response(
            Some(json!({
                "id": "chatcmpl-1",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "\"Paris\"}" }
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            &mut state
        )
        .is_empty());

        let out = openai_to_antigravity_response(
            Some(json!({
                "id": "chatcmpl-1",
                "model": "gpt-4o",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 5,
                    "total_tokens": 15,
                    "completion_tokens_details": { "reasoning_tokens": 2 },
                    "prompt_tokens_details": { "cached_tokens": 4 }
                }
            })),
            &mut state,
        );
        assert_eq!(out.len(), 1);
        let resp = &out[0]["response"];
        assert_eq!(
            resp["candidates"][0]["content"]["parts"][0],
            json!({ "functionCall": { "name": "get_weather", "args": { "city": "Paris" } } })
        );
        assert_eq!(resp["candidates"][0]["finishReason"], json!("STOP"));
        assert_eq!(resp["usageMetadata"]["thoughtsTokenCount"], json!(2));
        assert_eq!(resp["usageMetadata"]["cachedContentTokenCount"], json!(4));
    }
}

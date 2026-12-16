//! Responses API helpers (reference: `open-sse/translator/formats/responsesApi.js`).
//!
//! OWNER: translator agent "responses".

use crate::translator::concerns::{js_string, js_stringify, truthy};
use crate::translator::schema::{openai_block, responses_item, role};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Strict Responses upstreams reject overlong call_ids with InputValidationError (#393).
pub const MAX_RESPONSES_CALL_ID_LEN: usize = 64;

static RESPONSES_CALL_ID_SEQ: AtomicU64 = AtomicU64::new(0);

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `normalizeResponsesInput(input)`: normalize Responses API `input` to an array of items.
///
/// Accepts string or array, returns `Some(items)` or `None` if invalid.
/// An empty string or empty array injects a `"..."` user message placeholder so
/// downstream providers never receive an empty `messages: []`.
pub fn normalize_responses_input(input: &Value) -> Option<Vec<Value>> {
    match input {
        Value::String(s) => {
            let text = if s.trim().is_empty() {
                "..."
            } else {
                s.as_str()
            };
            Some(vec![json!({
                "type": responses_item::MESSAGE,
                "role": role::USER,
                "content": [{ "type": responses_item::INPUT_TEXT, "text": text }]
            })])
        }
        Value::Array(items) => {
            if items.is_empty() {
                Some(vec![json!({
                    "type": responses_item::MESSAGE,
                    "role": role::USER,
                    "content": [{ "type": responses_item::INPUT_TEXT, "text": "..." }]
                })])
            } else {
                Some(items.clone())
            }
        }
        _ => None,
    }
}

/// `clampResponsesCallId(id)`: ensure a non-empty call_id of at most
/// [`MAX_RESPONSES_CALL_ID_LEN`] characters.
///
/// Fallback ids include a per-process monotonic sequence so tight-loop batches
/// within the same millisecond never collide.
pub fn clamp_responses_call_id(id: Option<&Value>) -> String {
    if let Some(Value::String(s)) = id {
        if !s.is_empty() {
            if s.chars().count() > MAX_RESPONSES_CALL_ID_LEN {
                return s.chars().take(MAX_RESPONSES_CALL_ID_LEN).collect();
            }
            return s.clone();
        }
    }
    let seq = RESPONSES_CALL_ID_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    format!("call_{}_{seq}", now_millis())
}

/// `coerceResponsesArguments(value)`: single-stringify arguments to valid JSON.
///
/// Objects/non-strings → JSON once; valid JSON strings pass through untouched;
/// empty/null/invalid fragments fall back to `"{}"`.
pub fn coerce_responses_arguments(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::String(s)) if s.is_empty() => "{}".to_string(),
        Some(Value::String(s)) => {
            if serde_json::from_str::<Value>(s).is_ok() {
                s.clone()
            } else {
                "{}".to_string()
            }
        }
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "{}".to_string()),
    }
}

/// `coerceResponsesOutput(value)`: `function_call_output.output` must always be a string.
pub fn coerce_responses_output(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|c| {
                if let Some(t) = c.get("text").filter(|v| !v.is_null()) {
                    js_string(t)
                } else {
                    js_stringify(c)
                }
            })
            .collect::<String>(),
        Some(other) => js_stringify(other),
    }
}

/// Convert a Responses message content array (`input_text` / `output_text` / `input_image`)
/// to Chat Completions content parts.
pub(crate) fn convert_responses_message_content(content: &Value) -> Value {
    let Some(parts) = content.as_array() else {
        return content.clone();
    };
    let mapped = parts
        .iter()
        .map(|c| {
            let ctype = c.get("type").and_then(Value::as_str);
            if ctype == Some(responses_item::INPUT_TEXT)
                || ctype == Some(responses_item::OUTPUT_TEXT)
            {
                let mut part = Map::new();
                part.insert("type".into(), Value::String(openai_block::TEXT.into()));
                if let Some(t) = c.get("text") {
                    part.insert("text".into(), t.clone());
                }
                return Value::Object(part);
            }
            if ctype == Some(responses_item::INPUT_IMAGE) {
                let url = c
                    .get("image_url")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| c.get("file_id").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                let detail = c
                    .get("detail")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String("auto".into()));
                let mut img = Map::new();
                img.insert("url".into(), url);
                img.insert("detail".into(), detail);
                let mut part = Map::new();
                part.insert("type".into(), Value::String(openai_block::IMAGE_URL.into()));
                part.insert("image_url".into(), Value::Object(img));
                return Value::Object(part);
            }
            c.clone()
        })
        .collect();
    Value::Array(mapped)
}

/// `convertResponsesApiFormat(body)`: convert OpenAI Responses API body to standard
/// Chat Completions format (`{ input, instructions }` → `{ messages }`).
pub fn convert_responses_api_format(body: Value) -> Value {
    if !truthy(body.get("input")) {
        return body;
    }
    let Some(body_obj) = body.as_object() else {
        return body;
    };
    let Some(input_items) = body_obj.get("input").and_then(normalize_responses_input) else {
        return body;
    };

    let mut result = body_obj.clone();
    let mut messages: Vec<Value> = Vec::new();

    if let Some(instr) = body_obj.get("instructions").filter(|v| truthy(Some(v))) {
        messages.push(json!({ "role": role::SYSTEM, "content": instr }));
    }

    let mut current_assistant_msg: Option<Map<String, Value>> = None;
    let mut pending_tool_results: Vec<Value> = Vec::new();

    for item in input_items {
        let item_type = item
            .get("type")
            .filter(|v| truthy(Some(v)))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                if truthy(item.get("role")) {
                    Some(responses_item::MESSAGE.to_string())
                } else {
                    None
                }
            });

        match item_type.as_deref() {
            Some(responses_item::MESSAGE) => {
                if let Some(msg) = current_assistant_msg.take() {
                    messages.push(Value::Object(msg));
                }
                if !pending_tool_results.is_empty() {
                    messages.append(&mut pending_tool_results);
                }
                let mut msg = Map::new();
                if let Some(r) = item.get("role") {
                    msg.insert("role".into(), r.clone());
                }
                if let Some(c) = item.get("content") {
                    msg.insert("content".into(), convert_responses_message_content(c));
                }
                messages.push(Value::Object(msg));
            }
            Some(responses_item::FUNCTION_CALL) => {
                let assistant = current_assistant_msg.get_or_insert_with(|| {
                    let mut m = Map::new();
                    m.insert("role".into(), Value::String(role::ASSISTANT.into()));
                    m.insert("content".into(), Value::Null);
                    m.insert("tool_calls".into(), Value::Array(Vec::new()));
                    m
                });
                let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                let mut func = Map::new();
                func.insert("name".into(), Value::String(name.to_string()));
                if let Some(args) = item.get("arguments") {
                    func.insert("arguments".into(), args.clone());
                }
                let mut tc = Map::new();
                if let Some(cid) = item.get("call_id") {
                    tc.insert("id".into(), cid.clone());
                }
                tc.insert("type".into(), Value::String(openai_block::FUNCTION.into()));
                tc.insert("function".into(), Value::Object(func));
                if let Some(Value::Array(tcs)) = assistant.get_mut("tool_calls") {
                    tcs.push(Value::Object(tc));
                }
            }
            Some(responses_item::FUNCTION_CALL_OUTPUT) => {
                if let Some(msg) = current_assistant_msg.take() {
                    messages.push(Value::Object(msg));
                }
                let mut tr = Map::new();
                tr.insert("role".into(), Value::String(role::TOOL.into()));
                if let Some(cid) = item.get("call_id") {
                    tr.insert("tool_call_id".into(), cid.clone());
                }
                if let Some(out) = item.get("output") {
                    let content = match out {
                        Value::String(s) => s.clone(),
                        other => js_stringify(other),
                    };
                    tr.insert("content".into(), Value::String(content));
                }
                pending_tool_results.push(Value::Object(tr));
            }
            Some(responses_item::REASONING) => continue,
            _ => {}
        }
    }

    if let Some(msg) = current_assistant_msg.take() {
        messages.push(Value::Object(msg));
    }
    if !pending_tool_results.is_empty() {
        messages.append(&mut pending_tool_results);
    }

    result.insert("messages".into(), Value::Array(messages));
    result.shift_remove("input");
    result.shift_remove("instructions");
    result.shift_remove("include");
    result.shift_remove("prompt_cache_key");
    result.shift_remove("store");
    result.shift_remove("reasoning");

    Value::Object(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn normalize_input_variants() {
        assert_eq!(
            normalize_responses_input(&json!("hi")).unwrap(),
            vec![
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]})
            ]
        );
        assert_eq!(
            normalize_responses_input(&json!("   ")).unwrap(),
            vec![
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "..."}]})
            ]
        );
        assert_eq!(
            normalize_responses_input(&json!([])).unwrap(),
            vec![
                json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "..."}]})
            ]
        );
        assert!(normalize_responses_input(&json!(123)).is_none());
    }

    #[test]
    fn clamp_call_id_unique_and_bounded() {
        let ids: HashSet<String> = (0..50).map(|_| clamp_responses_call_id(None)).collect();
        assert_eq!(ids.len(), 50);
        for id in &ids {
            assert!(id.starts_with("call_"));
            assert!(id.len() <= MAX_RESPONSES_CALL_ID_LEN);
        }
        let long = format!("call_{}", "x".repeat(80));
        let clamped = clamp_responses_call_id(Some(&json!(long)));
        assert_eq!(clamped.len(), MAX_RESPONSES_CALL_ID_LEN);
        assert_eq!(
            clamp_responses_call_id(Some(&json!("call_short"))),
            "call_short"
        );
    }

    #[test]
    fn coerce_arguments_and_output() {
        assert_eq!(coerce_responses_arguments(None), "{}");
        assert_eq!(coerce_responses_arguments(Some(&json!(""))), "{}");
        assert_eq!(coerce_responses_arguments(Some(&json!("{bad"))), "{}");
        assert_eq!(
            coerce_responses_arguments(Some(&json!("{\"a\":1}"))),
            "{\"a\":1}"
        );
        assert_eq!(
            coerce_responses_arguments(Some(&json!({"a": 1}))),
            "{\"a\":1}"
        );

        assert_eq!(coerce_responses_output(None), "");
        assert_eq!(coerce_responses_output(Some(&Value::Null)), "");
        assert_eq!(coerce_responses_output(Some(&json!("ok"))), "ok");
        assert_eq!(
            coerce_responses_output(Some(&json!([{"text": "a"}, {"x": 1}]))),
            "a{\"x\":1}"
        );
        assert_eq!(coerce_responses_output(Some(&json!({"k": 2}))), "{\"k\":2}");
    }
}

//! Tool-call id repair (reference: `open-sse/translator/concerns/toolCall.js`,
//! `open-sse/utils/streamHelpers.js`).
//!
//! OWNER: translator agent "pipeline" (except `ensure_stream_tool_call_ids`).

use crate::formats::Format;
use crate::registry::transport;
use crate::translator::concerns::{js_string, js_stringify, truthy};
use crate::translator::schema::{claude_block, role};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Anthropic `tool_use.id` pattern: `^[a-zA-Z0-9_-]+$`.
fn is_valid_tool_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn strip_invalid_id_chars(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect()
}

fn sanitize_tool_id(id: Option<&Value>) -> Option<String> {
    let s = id.and_then(Value::as_str)?;
    if s.is_empty() {
        return None;
    }
    let sanitized = strip_invalid_id_chars(s);
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// `fallbackToolCallId(index)`: `call_${Date.now()}` or `call_${index}_${Date.now()}`.
pub fn fallback_tool_call_id(index: Option<&Value>) -> String {
    let ts = now_millis();
    match index {
        None => format!("call_{ts}"),
        Some(v) => format!("call_{}_{ts}", js_string(v)),
    }
}

/// `generateToolCallId(msgIndex, tcIndex, toolName)`: deterministic, cache-friendly id.
pub fn generate_tool_call_id(msg_index: usize, tc_index: usize, tool_name: &str) -> String {
    if tool_name.is_empty() {
        format!("call_msg{msg_index}_tc{tc_index}")
    } else {
        format!(
            "call_msg{msg_index}_tc{tc_index}_{}",
            strip_invalid_id_chars(tool_name)
        )
    }
}

/// `ensureToolCallIds(body)`: validate/regenerate tool_call/tool_use/tool_result ids
/// and stringify object `function.arguments`.
pub fn ensure_tool_call_ids(body: &mut Value) {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };

    for (i, msg) in messages.iter_mut().enumerate() {
        let Some(msg_obj) = msg.as_object_mut() else {
            continue;
        };
        let msg_role = msg_obj
            .get("role")
            .and_then(Value::as_str)
            .map(str::to_string);

        // 1. OpenAI assistant.tool_calls
        if msg_role.as_deref() == Some(role::ASSISTANT) {
            if let Some(Value::Array(tool_calls)) = msg_obj.get_mut("tool_calls") {
                for (j, tc) in tool_calls.iter_mut().enumerate() {
                    let Some(tc_obj) = tc.as_object_mut() else {
                        continue;
                    };
                    let id_valid = tc_obj
                        .get("id")
                        .filter(|v| truthy(Some(v)))
                        .is_some_and(|v| is_valid_tool_id(&js_string(v)));
                    if !id_valid {
                        let tool_name = tc_obj
                            .get("function")
                            .and_then(Value::as_object)
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let new_id = sanitize_tool_id(tc_obj.get("id"))
                            .unwrap_or_else(|| generate_tool_call_id(i, j, tool_name));
                        tc_obj.insert("id".to_string(), Value::String(new_id));
                    }
                    if !truthy(tc_obj.get("type")) {
                        tc_obj.insert("type".to_string(), Value::String("function".to_string()));
                    }
                    if let Some(Value::Object(func)) = tc_obj.get_mut("function") {
                        if let Some(args) = func.get("arguments") {
                            if truthy(Some(args)) && !args.is_string() {
                                let s = js_stringify(args);
                                func.insert("arguments".to_string(), Value::String(s));
                            }
                        }
                    }
                }
            }
        }

        // 2. OpenAI tool message `tool_call_id`
        if msg_role.as_deref() == Some(role::TOOL) {
            let needs_fix = msg_obj
                .get("tool_call_id")
                .filter(|v| truthy(Some(v)))
                .is_some_and(|v| !is_valid_tool_id(&js_string(v)));
            if needs_fix {
                let new_id = sanitize_tool_id(msg_obj.get("tool_call_id"))
                    .unwrap_or_else(|| generate_tool_call_id(i, 0, ""));
                msg_obj.insert("tool_call_id".to_string(), Value::String(new_id));
            }
        }

        // 3. Claude content array blocks (`tool_use.id`, `tool_result.tool_use_id`)
        if let Some(Value::Array(content)) = msg_obj.get_mut("content") {
            for (k, block) in content.iter_mut().enumerate() {
                let Some(block_obj) = block.as_object_mut() else {
                    continue;
                };
                let btype = block_obj
                    .get("type")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if btype.as_deref() == Some(claude_block::TOOL_USE) {
                    let needs_fix = block_obj
                        .get("id")
                        .filter(|v| truthy(Some(v)))
                        .is_some_and(|v| !is_valid_tool_id(&js_string(v)));
                    if needs_fix {
                        let name = block_obj.get("name").and_then(Value::as_str).unwrap_or("");
                        let new_id = sanitize_tool_id(block_obj.get("id"))
                            .unwrap_or_else(|| generate_tool_call_id(i, k, name));
                        block_obj.insert("id".to_string(), Value::String(new_id));
                    }
                }
                if btype.as_deref() == Some(claude_block::TOOL_RESULT) {
                    let needs_fix = block_obj
                        .get("tool_use_id")
                        .filter(|v| truthy(Some(v)))
                        .is_some_and(|v| !is_valid_tool_id(&js_string(v)));
                    if needs_fix {
                        let new_id = sanitize_tool_id(block_obj.get("tool_use_id"))
                            .unwrap_or_else(|| generate_tool_call_id(i, k, ""));
                        block_obj.insert("tool_use_id".to_string(), Value::String(new_id));
                    }
                }
            }
        }
    }
}

/// `getToolCallIds(msg)`: extract tool_call / tool_use ids from an assistant message.
pub fn get_tool_call_ids(msg: &Value) -> Vec<String> {
    if msg.get("role").and_then(Value::as_str) != Some(role::ASSISTANT) {
        return Vec::new();
    }
    let mut ids = Vec::new();
    if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
        for tc in tool_calls {
            if let Some(v) = tc.get("id").filter(|v| truthy(Some(v))) {
                ids.push(js_string(v));
            }
        }
    }
    if let Some(Value::Array(content)) = msg.get("content") {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE) {
                if let Some(v) = block.get("id").filter(|v| truthy(Some(v))) {
                    ids.push(js_string(v));
                }
            }
        }
    }
    ids
}

/// `hasToolResults(msg, toolCallIds)`: check whether `msg` answers any id in `tool_call_ids`.
pub fn has_tool_results(msg: &Value, tool_call_ids: &[String]) -> bool {
    if tool_call_ids.is_empty() {
        return false;
    }
    let msg_role = msg.get("role").and_then(Value::as_str);
    if msg_role == Some(role::TOOL) {
        if let Some(v) = msg.get("tool_call_id").filter(|v| truthy(Some(v))) {
            let id = js_string(v);
            return tool_call_ids.iter().any(|x| x == &id);
        }
    }
    if msg_role == Some(role::USER) {
        if let Some(Value::Array(content)) = msg.get("content") {
            for block in content {
                if block.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_RESULT) {
                    if let Some(v) = block.get("tool_use_id").filter(|v| truthy(Some(v))) {
                        let id = js_string(v);
                        if tool_call_ids.iter().any(|x| x == &id) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// `fixMissingToolResponses(body)`: insert empty `role: "tool"` messages when an
/// assistant message with tool calls is followed by a message lacking matching results.
pub fn fix_missing_tool_responses(body: &mut Value) {
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    let original = std::mem::take(messages);
    let mut new_messages = Vec::with_capacity(original.len());

    for i in 0..original.len() {
        let tool_call_ids = get_tool_call_ids(&original[i]);
        let missing = !tool_call_ids.is_empty()
            && original
                .get(i + 1)
                .is_some_and(|next_msg| !has_tool_results(next_msg, &tool_call_ids));
        new_messages.push(original[i].clone());
        if missing {
            for id in tool_call_ids {
                new_messages.push(json!({
                    "role": role::TOOL,
                    "tool_call_id": id,
                    "content": ""
                }));
            }
        }
    }

    *messages = new_messages;
}

/// `shouldDefaultClaudeToolType(provider, format, tools, PROVIDERS)`.
pub fn should_default_claude_tool_type(
    provider: &str,
    format: Format,
    tools: Option<&Value>,
) -> bool {
    format == Format::Claude
        && tools.is_some_and(Value::is_array)
        && transport(provider).and_then(|t| t.quirks.get("requireClaudeToolType"))
            == Some(&Value::Bool(true))
}

/// `defaultClaudeToolType(tools)`: set `type: "custom"` where missing or falsy.
pub fn default_claude_tool_type(tools: Value) -> Value {
    let Value::Array(items) = tools else {
        return tools;
    };
    let mapped = items
        .into_iter()
        .map(|tool| match tool {
            Value::Object(mut obj) => {
                if truthy(obj.get("type")) {
                    Value::Object(obj)
                } else {
                    obj.insert("type".to_string(), Value::String("custom".to_string()));
                    Value::Object(obj)
                }
            }
            _ => {
                let mut obj = Map::new();
                obj.insert("type".to_string(), Value::String("custom".to_string()));
                Value::Object(obj)
            }
        })
        .collect();
    Value::Array(mapped)
}

fn index_key(index: Option<&Value>) -> Option<String> {
    match index {
        None => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Number(n)) => Some(crate::translator::concerns::js_number_string(n)),
        Some(other) => Some(other.to_string()),
    }
}

/// `ensureStreamToolCallIds(chunk, seenIds)`: mint/reuse ids for tool-call fragments
/// that open an index without an id. Returns true when the chunk was modified.
pub fn ensure_stream_tool_call_ids(chunk: &mut Value, seen: &mut HashMap<String, String>) -> bool {
    let Some(Value::Array(choices)) = chunk.get_mut("choices") else {
        return false;
    };
    let mut changed = false;
    for choice in choices.iter_mut() {
        let Some(Value::Array(calls)) = choice
            .get_mut("delta")
            .and_then(|d| d.get_mut("tool_calls"))
        else {
            continue;
        };
        for tc in calls.iter_mut() {
            let Some(obj) = tc.as_object_mut() else {
                continue;
            };
            let key = index_key(obj.get("index"));
            if let Some(Value::String(id)) = obj.get("id") {
                if !id.is_empty() {
                    if let Some(k) = key {
                        seen.insert(k, id.clone());
                    }
                    continue;
                }
            }
            let known = key.as_ref().and_then(|k| seen.get(k)).cloned();
            let id = known.unwrap_or_else(|| fallback_tool_call_id(obj.get("index")));
            obj.insert("id".into(), Value::String(id.clone()));
            if let Some(k) = key {
                seen.insert(k, id);
            }
            changed = true;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mints_and_reuses_ids() {
        let mut seen = HashMap::new();
        let mut c1 =
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"a"}}]}}]});
        assert!(ensure_stream_tool_call_ids(&mut c1, &mut seen));
        let id = c1["choices"][0]["delta"]["tool_calls"][0]["id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(id.starts_with("call_0_"));
        let mut c2 = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{}"}}]}}]});
        assert!(ensure_stream_tool_call_ids(&mut c2, &mut seen));
        assert_eq!(c2["choices"][0]["delta"]["tool_calls"][0]["id"], json!(id));
        let mut c3 = json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"x"}]}}]});
        assert!(!ensure_stream_tool_call_ids(&mut c3, &mut seen));
    }

    #[test]
    fn fallback_id_format() {
        let no_idx = fallback_tool_call_id(None);
        assert!(no_idx.starts_with("call_"));
        assert!(no_idx[5..].bytes().all(|b| b.is_ascii_digit()));

        let with_idx = fallback_tool_call_id(Some(&json!(2)));
        assert!(with_idx.starts_with("call_2_"));
        assert!(with_idx[7..].bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn ensures_ids_types_and_stringified_args() {
        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "function": { "name": "read.file", "arguments": { "path": "/tmp" } } },
                        { "id": "bad:id/1", "function": { "name": "ls", "arguments": "{}" } },
                        { "id": "???", "function": { "name": "bash", "arguments": "{}" } }
                    ]
                },
                { "role": "tool", "tool_call_id": "bad:id/1", "content": "ok" }
            ]
        });
        ensure_tool_call_ids(&mut body);
        let tcs = body["messages"][0]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs[0]["id"], json!("call_msg0_tc0_readfile"));
        assert_eq!(tcs[0]["type"], json!("function"));
        assert_eq!(
            tcs[0]["function"]["arguments"],
            json!("{\"path\":\"/tmp\"}")
        );
        assert_eq!(tcs[1]["id"], json!("badid1"));
        assert_eq!(tcs[2]["id"], json!("call_msg0_tc2_bash"));
        assert_eq!(body["messages"][1]["tool_call_id"], json!("badid1"));
    }

    #[test]
    fn repairs_missing_tool_responses_only_when_next_lacks_result() {
        let mut body = json!({
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [
                        { "id": "call_1", "type": "function", "function": { "name": "a", "arguments": "{}" } },
                        { "id": "call_2", "type": "function", "function": { "name": "b", "arguments": "{}" } }
                    ]
                },
                { "role": "user", "content": "next turn without tool results" }
            ]
        });
        fix_missing_tool_responses(&mut body);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(
            msgs[1],
            json!({"role": "tool", "tool_call_id": "call_1", "content": ""})
        );
        assert_eq!(
            msgs[2],
            json!({"role": "tool", "tool_call_id": "call_2", "content": ""})
        );
        assert_eq!(msgs[3]["role"], json!("user"));

        // Assistant tool_calls at end of messages: nothing inserted
        let mut trailing = json!({
            "messages": [
                {
                    "role": "assistant",
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "a", "arguments": "{}" } }]
                }
            ]
        });
        fix_missing_tool_responses(&mut trailing);
        assert_eq!(trailing["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn claude_tool_type_defaulting() {
        let tools = json!([
            { "name": "a", "input_schema": {} },
            { "name": "b", "type": null },
            { "name": "c", "type": "web_search_20250305" }
        ]);
        assert!(should_default_claude_tool_type(
            "minimax",
            Format::Claude,
            Some(&tools)
        ));
        assert!(!should_default_claude_tool_type(
            "deepseek",
            Format::Claude,
            Some(&tools)
        ));
        assert!(!should_default_claude_tool_type(
            "minimax",
            Format::OpenAi,
            Some(&tools)
        ));

        let out = default_claude_tool_type(tools);
        assert_eq!(out[0]["type"], json!("custom"));
        assert_eq!(out[1]["type"], json!("custom"));
        assert_eq!(out[2]["type"], json!("web_search_20250305"));
    }
}

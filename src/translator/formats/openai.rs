//! OpenAI request normalisation (reference: `open-sse/translator/formats/openai.js`).
//!
//! OWNER: translator agent "pipeline".

use crate::translator::concerns::{js_string, truthy};
use crate::translator::schema::{
    claude_block, openai_block, role, VALID_OPENAI_CONTENT_TYPES, VALID_OPENAI_MESSAGE_TYPES,
};
use serde_json::{json, Map, Value};

pub use crate::translator::schema::{
    VALID_OPENAI_CONTENT_TYPES as VALID_CONTENT_TYPES,
    VALID_OPENAI_MESSAGE_TYPES as VALID_MESSAGE_TYPES,
};

/// Re-exported for parity with `formats/openai.js`.
pub fn valid_openai_content_types() -> &'static [&'static str] {
    VALID_OPENAI_CONTENT_TYPES
}

/// Re-exported for parity with `formats/openai.js`.
pub fn valid_openai_message_types() -> &'static [&'static str] {
    VALID_OPENAI_MESSAGE_TYPES
}

fn strip_block(block: Value, keep_cache: bool) -> Value {
    let Value::Object(mut obj) = block else {
        return block;
    };
    obj.shift_remove("signature");
    let cache_control = obj.shift_remove("cache_control");
    if keep_cache {
        if let Some(cc) = cache_control.filter(|v| truthy(Some(v))) {
            obj.insert("cache_control".to_string(), cc);
        }
    }
    Value::Object(obj)
}

fn normalize_tool_list(tools: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::with_capacity(tools.len());
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            out.push(tool);
            continue;
        };

        // Already OpenAI format
        if obj.get("type").and_then(Value::as_str) == Some(openai_block::FUNCTION)
            && truthy(obj.get("function"))
        {
            out.push(tool);
            continue;
        }

        // Claude format: { name, description, input_schema }
        if truthy(obj.get("name"))
            && (truthy(obj.get("input_schema")) || truthy(obj.get("description")))
        {
            let name = obj.get("name").cloned().unwrap_or(Value::Null);
            let description = obj
                .get("description")
                .filter(|v| truthy(Some(v)))
                .map(js_string)
                .unwrap_or_default();
            let parameters = obj
                .get("input_schema")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            out.push(json!({
                "type": openai_block::FUNCTION,
                "function": {
                    "name": name,
                    "description": description,
                    "parameters": parameters,
                }
            }));
            continue;
        }

        // Gemini format: { functionDeclarations: [{ name, description, parameters }] }
        if let Some(Value::Array(decls)) = obj.get("functionDeclarations") {
            for decl in decls {
                let Some(fn_obj) = decl.as_object() else {
                    continue;
                };
                let mut func = Map::new();
                if let Some(name) = fn_obj.get("name") {
                    func.insert("name".to_string(), name.clone());
                }
                let description = fn_obj
                    .get("description")
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                    .unwrap_or_default();
                func.insert("description".to_string(), Value::String(description));
                let parameters = fn_obj
                    .get("parameters")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                func.insert("parameters".to_string(), parameters);
                out.push(json!({
                    "type": openai_block::FUNCTION,
                    "function": Value::Object(func),
                }));
            }
            continue;
        }

        out.push(tool);
    }
    out
}

/// `filterToOpenAIFormat(body, { preserveCacheControl })`.
pub fn filter_to_openai_format(mut body: Value, preserve_cache_control: bool) -> Value {
    let Some(body_obj) = body.as_object_mut() else {
        return body;
    };
    let Some(Value::Array(messages)) = body_obj.get_mut("messages") else {
        return body;
    };

    let taken = std::mem::take(messages);
    let mapped: Vec<Value> = taken
        .into_iter()
        .map(|mut msg| {
            let Some(msg_obj) = msg.as_object_mut() else {
                return msg;
            };

            // Normalize developer role to system
            if msg_obj.get("role").and_then(Value::as_str) == Some(role::DEVELOPER) {
                msg_obj.insert("role".to_string(), Value::String(role::SYSTEM.to_string()));
            }

            let msg_role = msg_obj
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_string);

            // Keep tool messages as-is
            if msg_role.as_deref() == Some(role::TOOL) {
                return msg;
            }
            // Keep assistant messages with tool_calls as-is
            if msg_role.as_deref() == Some(role::ASSISTANT) && truthy(msg_obj.get("tool_calls")) {
                return msg;
            }
            // Keep string content as-is
            if msg_obj.get("content").is_some_and(Value::is_string) {
                return msg;
            }

            if let Some(Value::Array(content)) = msg_obj.get_mut("content") {
                let orig = std::mem::take(content);
                let mut filtered = Vec::new();
                for block in orig {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    if btype == claude_block::THINKING || btype == claude_block::REDACTED_THINKING {
                        continue;
                    }
                    if VALID_OPENAI_CONTENT_TYPES.contains(&btype) {
                        filtered.push(strip_block(block, preserve_cache_control));
                    } else if btype == claude_block::TOOL_USE {
                        continue;
                    } else if btype == claude_block::TOOL_RESULT {
                        filtered.push(strip_block(block, preserve_cache_control));
                    }
                }
                if filtered.is_empty() {
                    filtered.push(json!({ "type": openai_block::TEXT, "text": "" }));
                }
                *content = filtered;
            }
            msg
        })
        .filter(|msg| {
            let Some(msg_obj) = msg.as_object() else {
                return true;
            };
            let msg_role = msg_obj.get("role").and_then(Value::as_str);
            if msg_role == Some(role::TOOL) {
                return true;
            }
            if msg_role == Some(role::ASSISTANT) && truthy(msg_obj.get("tool_calls")) {
                return true;
            }
            match msg_obj.get("content") {
                Some(Value::String(s)) => !s.trim().is_empty(),
                Some(Value::Array(arr)) => arr.iter().any(|b| {
                    let btype = b.get("type").and_then(Value::as_str).unwrap_or("");
                    if btype == openai_block::TEXT {
                        b.get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| !t.trim().is_empty())
                    } else {
                        true
                    }
                }),
                _ => true,
            }
        })
        .collect();

    *messages = mapped;

    // Remove empty tools array or normalize non-empty tools array
    let tools_is_empty = matches!(body_obj.get("tools"), Some(Value::Array(t)) if t.is_empty());
    if tools_is_empty {
        body_obj.shift_remove("tools");
    } else if let Some(Value::Array(tools)) = body_obj.get_mut("tools") {
        let taken_tools = std::mem::take(tools);
        *tools = normalize_tool_list(taken_tools);
    }

    // Normalize tool_choice from Claude object format to OpenAI format
    if let Some(Value::Object(choice)) = body_obj.get("tool_choice") {
        let replacement = match choice.get("type").and_then(Value::as_str) {
            Some("auto") => Some(Value::String("auto".to_string())),
            Some("any") => Some(Value::String("required".to_string())),
            Some("tool") => choice
                .get("name")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .map(|name| {
                    json!({
                        "type": openai_block::FUNCTION,
                        "function": { "name": name }
                    })
                }),
            _ => None,
        };
        if let Some(rep) = replacement {
            body_obj.insert("tool_choice".to_string(), rep);
        }
    }

    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_claude_blocks_and_normalizes_developer_role() {
        let body = json!({
            "messages": [
                { "role": "developer", "content": "Be concise." },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "hmm", "signature": "sig1" },
                        { "type": "redacted_thinking", "data": "abc" },
                        { "type": "text", "text": "Answer", "signature": "sig2", "cache_control": { "type": "ephemeral" } }
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        { "type": "thinking", "thinking": "only thoughts" }
                    ]
                }
            ]
        });

        let out = filter_to_openai_format(body.clone(), false);
        assert_eq!(out["messages"].as_array().unwrap().len(), 2);
        assert_eq!(out["messages"][0]["role"], json!("system"));
        assert_eq!(
            out["messages"][1]["content"],
            json!([{ "type": "text", "text": "Answer" }])
        );

        let kept = filter_to_openai_format(body, true);
        assert_eq!(
            kept["messages"][1]["content"],
            json!([{ "type": "text", "text": "Answer", "cache_control": { "type": "ephemeral" } }])
        );
    }

    #[test]
    fn normalizes_claude_and_gemini_tools_and_tool_choice() {
        let body = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [
                { "name": "read", "description": "Read file", "input_schema": { "type": "object" } },
                {
                    "functionDeclarations": [
                        { "name": "search", "description": "Search", "parameters": { "type": "object" } }
                    ]
                }
            ],
            "tool_choice": { "type": "tool", "name": "read" }
        });
        let out = filter_to_openai_format(body, false);
        assert_eq!(out["tools"].as_array().unwrap().len(), 2);
        assert_eq!(out["tools"][0]["type"], json!("function"));
        assert_eq!(out["tools"][0]["function"]["name"], json!("read"));
        assert_eq!(out["tools"][1]["function"]["name"], json!("search"));
        assert_eq!(
            out["tool_choice"],
            json!({ "type": "function", "function": { "name": "read" } })
        );

        let mut empty_tools = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [],
            "tool_choice": { "type": "any" }
        });
        empty_tools = filter_to_openai_format(empty_tools, false);
        assert!(empty_tools.get("tools").is_none());
        assert_eq!(empty_tools["tool_choice"], json!("required"));
    }
}

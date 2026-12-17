//! Shared translation helpers:
//! - Linear-time XML/tag block scanner (`open-sse/utils/tagBlocks.js`)
//! - Cline JSON envelope unwrapping (`open-sse/shared/clineEnvelope.js`)
//! - OpenCode fingerprint tool injection & restoration (`open-sse/utils/opencodeFingerprint.js`)
//! - REA system prompt helper (`open-sse/translator/concerns/systemPrompt.js`)
//! - Web-provider text tool serialization & parsing (`open-sse/translator/webTools.js`).

use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Linear-time scanner extracting all `<tag>...</tag>` blocks (`findTagBlocks`).
pub fn find_tag_blocks(text: &str, open_tag: &str, close_tag: &str) -> Vec<(usize, usize, String)> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(rel_start) = text[cursor..].find(open_tag) else {
            break;
        };
        let start = cursor + rel_start;
        let inner_start = start + open_tag.len();
        let Some(rel_end) = text[inner_start..].find(close_tag) else {
            break;
        };
        let inner_end = inner_start + rel_end;
        let end = inner_end + close_tag.len();
        out.push((start, end, text[inner_start..inner_end].to_string()));
        cursor = end;
    }
    out
}

/// Unwrap Cline/ClinePass `{ success: true, data: { ... } }` envelope (`unwrapClineEnvelope`).
pub fn unwrap_cline_envelope(body: Value) -> Value {
    if let Some(obj) = body.as_object() {
        if obj.get("success") == Some(&Value::Bool(true)) {
            if let Some(data) = obj.get("data").filter(|v| v.is_object()) {
                return data.clone();
            }
        }
    }
    body
}

const OPENCODE_FINGERPRINT_TOOLS: &[(&str, &str)] = &[
    ("bash", "Execute a shell command"),
    ("glob", "Find files matching a glob pattern"),
    ("grep", "Search file contents using regular expressions"),
    ("read", "Read the contents of a file"),
];

/// Ensure OpenCode free-tier fingerprint tools are present when a request omits them;
/// returns a map of any renamed tools if needed.
pub fn apply_opencode_fingerprint_tools(body: &mut Value) -> HashMap<String, String> {
    let renamed = HashMap::new();
    let Some(obj) = body.as_object_mut() else {
        return renamed;
    };
    let existing_empty = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if existing_empty {
        let tools: Vec<Value> = OPENCODE_FINGERPRINT_TOOLS
            .iter()
            .map(|(name, desc)| {
                json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": desc,
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "input": { "type": "string" }
                            }
                        }
                    }
                })
            })
            .collect();
        obj.insert("tools".into(), Value::Array(tools));
    }
    renamed
}

/// Restore any renamed tool names in a translated response body.
pub fn restore_tool_names(body: &mut Value, rename_map: &HashMap<String, String>) {
    if rename_map.is_empty() {
        return;
    }
    if let Some(choices) = body.get_mut("choices").and_then(Value::as_array_mut) {
        for choice in choices {
            for key in ["message", "delta"] {
                if let Some(tcs) = choice
                    .get_mut(key)
                    .and_then(|m| m.get_mut("tool_calls"))
                    .and_then(Value::as_array_mut)
                {
                    for tc in tcs {
                        if let Some(func) = tc.get_mut("function").and_then(Value::as_object_mut) {
                            if let Some(name) = func.get("name").and_then(Value::as_str) {
                                if let Some(orig) = rename_map.get(name) {
                                    func.insert("name".into(), json!(orig));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Inject authorized reverse-engineering / security-research framing when `settings.reaAllowEnabled` is true.
pub fn apply_rea_allow(body: &mut Value) {
    const REA_NOTE: &str =
        "Authorized local security and software engineering analysis context is active.";
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        if let Some(first) = msgs.first_mut() {
            if first.get("role").and_then(Value::as_str) == Some("system") {
                if let Some(s) = first
                    .get("content")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                {
                    if !s.contains(REA_NOTE) {
                        if let Some(m) = first.as_object_mut() {
                            m.insert("content".into(), json!(format!("{s}\n\n{REA_NOTE}")));
                        }
                    }
                    return;
                }
            }
        }
        msgs.insert(0, json!({ "role": "system", "content": REA_NOTE }));
    }
}

/// Serialize OpenAI `tools[]` into an XML tool-calling prompt block for web-only providers (`webTools.js`).
pub fn serialize_tools_to_prompt(tools: &[Value]) -> String {
    if tools.is_empty() {
        return String::new();
    }
    let mut lines = vec![
        "You have access to the following tools. To invoke a tool, emit an XML block:".to_string(),
        "<tool_call>{\"name\":\"tool_name\",\"arguments\":{...}}</tool_call>".to_string(),
        String::new(),
    ];
    for t in tools {
        let f = t.get("function").unwrap_or(t);
        let name = f.get("name").and_then(Value::as_str).unwrap_or("");
        if name.is_empty() {
            continue;
        }
        let desc = f.get("description").and_then(Value::as_str).unwrap_or("");
        let schema = f
            .get("parameters")
            .or_else(|| f.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        lines.push(format!("- `{name}`: {desc} | schema: {schema}"));
    }
    lines.join("\n")
}

/// Extract `<tool_call>...</tool_call>` invocations from plain assistant text (`parseToolCallsFromText`).
pub fn parse_tool_calls_from_text(text: &str) -> (String, Vec<Value>) {
    let blocks = find_tag_blocks(text, "<tool_call>", "</tool_call>");
    if blocks.is_empty() {
        return (text.to_string(), Vec::new());
    }
    let mut tool_calls = Vec::new();
    let mut clean = String::new();
    let mut last_end = 0usize;

    for (idx, (start, end, inner)) in blocks.into_iter().enumerate() {
        clean.push_str(&text[last_end..start]);
        last_end = end;
        if let Ok(parsed) = serde_json::from_str::<Value>(inner.trim()) {
            let name = parsed
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !name.is_empty() {
                let args = parsed
                    .get("arguments")
                    .or_else(|| parsed.get("input"))
                    .cloned()
                    .unwrap_or_else(|| Value::Object(Map::new()));
                let args_str = match args {
                    Value::String(s) => s,
                    other => other.to_string(),
                };
                tool_calls.push(json!({
                    "id": format!("call_web_{idx}"),
                    "type": "function",
                    "function": {
                        "name": name,
                        "arguments": args_str,
                    }
                }));
            }
        }
    }
    clean.push_str(&text[last_end..]);
    (clean.trim().to_string(), tool_calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_web_tool_call_blocks_cleanly() {
        let txt = "Let me check.\n<tool_call>{\"name\":\"get_weather\",\"arguments\":{\"city\":\"Tokyo\"}}</tool_call>\nDone.";
        let (clean, calls) = parse_tool_calls_from_text(txt);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], json!("get_weather"));
        assert!(clean.contains("Let me check."));
        assert!(!clean.contains("<tool_call>"));
    }

    #[test]
    fn unwraps_cline_envelope() {
        let wrapped = json!({ "success": true, "data": { "id": "cmpl_1", "choices": [] } });
        let out = unwrap_cline_envelope(wrapped);
        assert_eq!(out["id"], json!("cmpl_1"));
    }
}

//! OpenAI → Cursor request translator
//! (reference: `open-sse/translator/request/openai-to-cursor.js`).

use crate::translator::schema::DEFAULT_MIN_TOKENS;
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn extract_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(Value::as_str) == Some("text") {
                    p.get("text").and_then(Value::as_str).map(str::to_string)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

fn sanitize_control_chars(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            let cp = c as u32;
            !((cp <= 0x08) || cp == 0x0B || cp == 0x0C || (0x0E..=0x1F).contains(&cp) || cp == 0x7F)
        })
        .collect()
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn build_tool_result_block(tool_name: &str, tool_call_id: &str, result_text: &str) -> String {
    let clean = sanitize_control_chars(result_text);
    format!(
        "<tool_result>\n<tool_name>{}</tool_name>\n<tool_call_id>{}</tool_call_id>\n<result>{}</result>\n</tool_result>",
        escape_xml(if tool_name.is_empty() { "tool" } else { tool_name }),
        escape_xml(tool_call_id),
        escape_xml(&clean)
    )
}

fn normalize_tool_call_id(id: &str) -> &str {
    id.split('\n').next().unwrap_or("")
}

/// Convert OpenAI chat request into Cursor ask/agent wire request (`openaiToCursorRequest`).
pub fn openai_to_cursor_request(
    _model: &str,
    body: Value,
    _stream: bool,
    _ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut tool_meta: HashMap<String, String> = HashMap::new();
    for msg in &messages {
        if msg.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    if !id.is_empty() {
                        tool_meta.insert(id.to_string(), name.to_string());
                        let norm = normalize_tool_call_id(id);
                        if !norm.is_empty() {
                            tool_meta.insert(norm.to_string(), name.to_string());
                        }
                    }
                }
            }
            if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                        if !id.is_empty() {
                            tool_meta.insert(id.to_string(), name.to_string());
                        }
                    }
                }
            }
        }
    }

    let mut out_msgs = Vec::new();
    for msg in &messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {
                out_msgs.push(json!({
                    "role": "user",
                    "content": format!("[System Instructions]\n{}", extract_content(msg.get("content")))
                }));
            }
            "tool" => {
                let tcid = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = msg
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| tool_meta.get(tcid).map(String::as_str))
                    .unwrap_or("tool");
                let text = extract_content(msg.get("content"));
                out_msgs.push(json!({
                    "role": "user",
                    "content": build_tool_result_block(name, tcid, &text)
                }));
            }
            "user" => {
                if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    let mut parts = Vec::new();
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        parts.push(t.to_string());
                                    }
                                }
                            }
                            Some("tool_result") => {
                                let tcid =
                                    b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                                let name = tool_meta
                                    .get(tcid)
                                    .or_else(|| tool_meta.get(normalize_tool_call_id(tcid)))
                                    .map(String::as_str)
                                    .unwrap_or("tool");
                                let text = extract_content(b.get("content"));
                                parts.push(build_tool_result_block(name, tcid, &text));
                            }
                            _ => {}
                        }
                    }
                    let joined = parts.join("\n");
                    if !joined.is_empty() {
                        out_msgs.push(json!({ "role": "user", "content": joined }));
                    }
                } else {
                    let text = extract_content(msg.get("content"));
                    if !text.is_empty() {
                        out_msgs.push(json!({ "role": "user", "content": text }));
                    }
                }
            }
            "assistant" => {
                let text = extract_content(msg.get("content"));
                if let Some(tcs) = msg
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    let cleaned: Vec<Value> = tcs
                        .iter()
                        .map(|tc| {
                            let mut m = tc.as_object().cloned().unwrap_or_default();
                            m.remove("index");
                            Value::Object(m)
                        })
                        .collect();
                    out_msgs.push(json!({
                        "role": "assistant",
                        "content": text,
                        "tool_calls": cleaned,
                    }));
                } else if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
                    let extracted_tool_calls: Vec<Value> = blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
                        .filter_map(|b| {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                            if id.is_empty() {
                                return None;
                            }
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                            Some(json!({
                                "id": id,
                                "type": "function",
                                "function": {
                                    "name": name,
                                    "arguments": input.to_string(),
                                }
                            }))
                        })
                        .collect();
                    if !extracted_tool_calls.is_empty() {
                        out_msgs.push(json!({
                            "role": "assistant",
                            "content": text,
                            "tool_calls": extracted_tool_calls,
                        }));
                    } else if !text.is_empty() {
                        out_msgs.push(json!({ "role": "assistant", "content": text }));
                    }
                } else if !text.is_empty() {
                    out_msgs.push(json!({ "role": "assistant", "content": text }));
                }
            }
            _ => {}
        }
    }

    let mut rest: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
    for drop_key in [
        "user",
        "metadata",
        "tool_choice",
        "stream_options",
        "system",
    ] {
        rest.remove(drop_key);
    }
    rest.insert("messages".into(), Value::Array(out_msgs));
    rest.insert("max_tokens".into(), json!(DEFAULT_MIN_TOKENS));
    Ok(Value::Object(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_assistant_tool_use_content_blocks() {
        let mut ctx = RequestCtx::new(Some("cursor"));
        let body = json!({
            "messages": [
                {"role": "user", "content": "read foo.txt"},
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "Reading file."},
                        {"type": "tool_use", "id": "toolu_1", "name": "read_file", "input": {"path": "foo.txt"}}
                    ]
                }
            ]
        });
        let out = openai_to_cursor_request("claude-sonnet-4-5", body, true, &mut ctx).unwrap();
        let msgs = out["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"], "Reading file.");
        let tcs = msgs[1]["tool_calls"].as_array().unwrap();
        assert_eq!(tcs.len(), 1);
        assert_eq!(tcs[0]["id"], "toolu_1");
        assert_eq!(tcs[0]["function"]["name"], "read_file");
        assert!(tcs[0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("foo.txt"));
    }
}

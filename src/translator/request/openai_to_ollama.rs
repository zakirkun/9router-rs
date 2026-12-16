//! Request translator (reference: `open-sse/translator/request/openai-to-ollama.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::{js_string, parse_data_uri, safe_parse_json, truthy};
use crate::translator::schema::{openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

fn normalize_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| {
                b.get("type").and_then(Value::as_str) == Some(openai_block::TEXT)
                    && truthy(b.get("text"))
            })
            .filter_map(|b| b.get("text").map(js_string))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_images_from_content(content: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(blocks)) = content else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) != Some(openai_block::IMAGE_URL) {
            continue;
        }
        let url = match block.get("image_url") {
            Some(Value::String(s)) => Some(s.as_str()),
            Some(Value::Object(obj)) => obj.get("url").and_then(Value::as_str),
            _ => None,
        };
        let Some(url) = url.filter(|u| !u.is_empty()) else {
            continue;
        };
        if let Some((_, b64)) = parse_data_uri(url) {
            images.push(Value::String(b64));
        }
    }
    images
}

fn normalize_messages(messages: &[Value]) -> Vec<Value> {
    let mut result = Vec::new();
    let mut tool_call_map: HashMap<String, String> = HashMap::new();

    for msg in messages {
        if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
            if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
                for tc in tool_calls {
                    let id = tc.get("id").filter(|v| truthy(Some(v))).map(js_string);
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .filter(|v| truthy(Some(v)))
                        .map(js_string);
                    if let (Some(id), Some(name)) = (id, name) {
                        tool_call_map.insert(id, name);
                    }
                }
            }
        }
    }

    for msg in messages {
        let msg_role = msg.get("role").and_then(Value::as_str);

        if msg_role == Some(role::TOOL) {
            let tool_result = normalize_content(msg.get("content"));
            if tool_result.is_empty() {
                continue;
            }
            let tool_name = msg
                .get("tool_call_id")
                .filter(|v| truthy(Some(v)))
                .and_then(|id| tool_call_map.get(&js_string(id)).cloned())
                .or_else(|| msg.get("name").filter(|v| truthy(Some(v))).map(js_string))
                .unwrap_or_else(|| "unknown_tool".to_string());
            result.push(json!({
                "role": role::TOOL,
                "tool_name": tool_name,
                "content": tool_result
            }));
            continue;
        }

        if msg_role == Some(role::ASSISTANT) {
            if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
                let content = normalize_content(msg.get("content"));
                let ollama_tool_calls: Vec<Value> = tool_calls
                    .iter()
                    .map(|tc| {
                        let index = tc
                            .get("index")
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| json!(0));
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new()));
                        let arguments = match tc.get("function").and_then(|f| f.get("arguments")) {
                            Some(Value::String(s)) => {
                                let raw = if s.is_empty() { "{}" } else { s.as_str() };
                                safe_parse_json(&Value::String(raw.to_string()), json!({}))
                            }
                            Some(v) if truthy(Some(v)) => v.clone(),
                            _ => json!({}),
                        };
                        json!({
                            "type": openai_block::FUNCTION,
                            "function": {
                                "index": index,
                                "name": name,
                                "arguments": arguments
                            }
                        })
                    })
                    .collect();

                result.push(json!({
                    "role": role::ASSISTANT,
                    "content": content,
                    "tool_calls": ollama_tool_calls
                }));
                continue;
            }
        }

        let content = normalize_content(msg.get("content"));
        let images = extract_images_from_content(msg.get("content"));
        if content.is_empty() && msg_role != Some(role::ASSISTANT) {
            continue;
        }

        let mut out = Map::new();
        if let Some(r) = msg.get("role") {
            out.insert("role".into(), r.clone());
        }
        out.insert("content".into(), Value::String(content));
        if !images.is_empty() {
            out.insert("images".into(), Value::Array(images));
        }
        result.push(Value::Object(out));
    }

    result
}

/// Convert OpenAI chat request to Ollama `/api/chat` format.
pub fn openai_to_ollama_request(
    model: &str,
    body: Value,
    stream: bool,
    _ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    match body.get("messages") {
        Some(Value::Array(msgs)) => {
            result.insert("messages".into(), Value::Array(normalize_messages(msgs)));
        }
        Some(other) => {
            result.insert("messages".into(), other.clone());
        }
        None => {}
    }
    result.insert("stream".into(), Value::Bool(stream));

    let mut options = Map::new();
    if let Some(t) = body.get("temperature") {
        options.insert("temperature".into(), t.clone());
    }
    if let Some(max) = body.get("max_tokens") {
        options.insert("num_predict".into(), max.clone());
    }
    if let Some(top_p) = body.get("top_p") {
        options.insert("top_p".into(), top_p.clone());
    }
    if !options.is_empty() {
        result.insert("options".into(), Value::Object(options));
    }

    if let Some(Value::Array(_)) = body.get("tools") {
        result.insert("tools".into(), body["tools"].clone());
    }

    if let Some(tc) = body.get("tool_choice").filter(|v| truthy(Some(v))) {
        result.insert("tool_choice".into(), tc.clone());
    }

    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_tool_call_arguments_fall_back_to_empty_object() {
        let mut ctx = RequestCtx::new(Some("ollama"));
        let out = openai_to_ollama_request(
            "llama3",
            json!({
                "messages": [{
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "c1",
                        "type": "function",
                        "function": { "name": "get_weather", "arguments": "{invalid json" }
                    }]
                }]
            }),
            true,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            out["messages"][0]["tool_calls"][0]["function"]["arguments"],
            json!({})
        );
    }

    #[test]
    fn extracts_images_and_maps_tool_results_to_tool_name() {
        let mut ctx = RequestCtx::new(Some("ollama"));
        let out = openai_to_ollama_request(
            "llava",
            json!({
                "temperature": 0.2,
                "max_tokens": 256,
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": "Describe" },
                            { "type": "image_url", "image_url": { "url": "data:image/png;base64,QUFB" } }
                        ]
                    },
                    {
                        "role": "assistant",
                        "content": "",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "lookup", "arguments": "{\"q\":\"x\"}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call_1", "content": "found" }
                ]
            }),
            false,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            out["options"],
            json!({ "temperature": 0.2, "num_predict": 256 })
        );
        assert_eq!(out["messages"][0]["images"], json!(["QUFB"]));
        assert_eq!(out["messages"][2]["tool_name"], json!("lookup"));
        assert_eq!(out["messages"][2]["content"], json!("found"));
    }
}

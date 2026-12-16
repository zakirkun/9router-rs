//! Request translator (reference: `open-sse/translator/request/openai-to-claude.js`).
//!
//! OWNER: translator agent "claude".

use crate::registry::capabilities::get_capabilities_for_model;
use crate::translator::concerns::{
    adjust_max_tokens, extract_text_content, js_string, parse_data_uri, safe_parse_json,
    strip_anthropic_billing_header, truthy,
};
use crate::translator::formats::claude::CLAUDE_SYSTEM_PROMPT;
use crate::translator::schema::{claude_block, openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

// Empty prefix matches real Claude Code behavior (no tool name prefix).
const CLAUDE_OAUTH_TOOL_PREFIX: &str = "";

const CLAUDE_TOOL_CHOICE_TYPES: &[&str] = &["auto", "any", "tool", "none"];

fn resolve_tool_result_is_error(source: &Value) -> bool {
    let Some(obj) = source.as_object() else {
        return false;
    };
    if obj.get("is_error") == Some(&Value::Bool(true)) {
        return true;
    }
    if obj.get("status").and_then(Value::as_str) == Some("error") {
        return true;
    }
    false
}

fn build_tool_result_block(
    tool_use_id: Option<&Value>,
    content: Option<Value>,
    source: &Value,
) -> Value {
    let mut block = Map::new();
    block.insert("type".into(), json!(claude_block::TOOL_RESULT));
    if let Some(id) = tool_use_id {
        block.insert("tool_use_id".into(), id.clone());
    }
    if let Some(c) = content {
        block.insert("content".into(), c);
    }
    block.insert(
        "is_error".into(),
        Value::Bool(resolve_tool_result_is_error(source)),
    );
    Value::Object(block)
}

fn convert_tool_result_content(content: Option<&Value>) -> Option<Value> {
    let content = content?;
    let Some(items) = content.as_array() else {
        return Some(content.clone());
    };
    let mut parts: Vec<Value> = Vec::new();
    for part in items {
        let ptype = part.get("type").and_then(Value::as_str);
        if ptype == Some(openai_block::TEXT) && truthy(part.get("text")) {
            let mut b = Map::new();
            b.insert("type".into(), json!(claude_block::TEXT));
            if let Some(t) = part.get("text") {
                b.insert("text".into(), t.clone());
            }
            parts.push(Value::Object(b));
        } else if ptype == Some(openai_block::IMAGE_URL) {
            if let Some(url) = part
                .get("image_url")
                .and_then(|u| u.get("url"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if let Some((mime_type, data)) = parse_data_uri(url) {
                    parts.push(json!({
                        "type": claude_block::IMAGE,
                        "source": {
                            "type": "base64",
                            "media_type": mime_type,
                            "data": data
                        }
                    }));
                } else if url.starts_with("http://") || url.starts_with("https://") {
                    parts.push(json!({
                        "type": claude_block::IMAGE,
                        "source": {
                            "type": "url",
                            "url": url
                        }
                    }));
                }
            }
        } else if ptype == Some(claude_block::IMAGE) && truthy(part.get("source")) {
            if let Some(src) = part.get("source") {
                parts.push(json!({
                    "type": claude_block::IMAGE,
                    "source": src.clone()
                }));
            }
        }
    }

    if !parts.is_empty() {
        Some(Value::Array(parts))
    } else {
        Some(content.clone())
    }
}

fn get_content_blocks_from_message(msg: &Value) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    let msg_role = msg.get("role").and_then(Value::as_str).unwrap_or("");

    if msg_role == role::TOOL {
        blocks.push(build_tool_result_block(
            msg.get("tool_call_id"),
            convert_tool_result_content(msg.get("content")),
            msg,
        ));
    } else if msg_role == role::USER {
        match msg.get("content") {
            Some(Value::String(s)) => {
                if !s.is_empty() {
                    blocks.push(json!({
                        "type": claude_block::TEXT,
                        "text": s
                    }));
                }
            }
            Some(Value::Array(items)) => {
                for part in items {
                    let ptype = part.get("type").and_then(Value::as_str);
                    if ptype == Some(openai_block::TEXT) && truthy(part.get("text")) {
                        let mut b = Map::new();
                        b.insert("type".into(), json!(claude_block::TEXT));
                        if let Some(t) = part.get("text") {
                            b.insert("text".into(), t.clone());
                        }
                        blocks.push(Value::Object(b));
                    } else if ptype == Some(claude_block::TOOL_RESULT) {
                        blocks.push(build_tool_result_block(
                            part.get("tool_use_id"),
                            part.get("content").cloned(),
                            part,
                        ));
                    } else if ptype == Some(openai_block::IMAGE_URL) {
                        if let Some(url) = part
                            .get("image_url")
                            .and_then(|u| u.get("url"))
                            .and_then(Value::as_str)
                        {
                            if let Some((mime_type, data)) = parse_data_uri(url) {
                                blocks.push(json!({
                                    "type": claude_block::IMAGE,
                                    "source": {
                                        "type": "base64",
                                        "media_type": mime_type,
                                        "data": data
                                    }
                                }));
                            } else if url.starts_with("http://") || url.starts_with("https://") {
                                blocks.push(json!({
                                    "type": claude_block::IMAGE,
                                    "source": {
                                        "type": "url",
                                        "url": url
                                    }
                                }));
                            }
                        }
                    } else if ptype == Some(openai_block::IMAGE) && truthy(part.get("source")) {
                        if let Some(src) = part.get("source") {
                            blocks.push(json!({
                                "type": claude_block::IMAGE,
                                "source": src.clone()
                            }));
                        }
                    } else if ptype == Some(openai_block::FILE) && truthy(part.get("file")) {
                        if let Some(file_data) = part
                            .get("file")
                            .and_then(|f| f.get("file_data"))
                            .and_then(Value::as_str)
                        {
                            if let Some((mime_type, data)) = parse_data_uri(file_data) {
                                if mime_type == "application/pdf" {
                                    blocks.push(json!({
                                        "type": claude_block::DOCUMENT,
                                        "source": {
                                            "type": "base64",
                                            "media_type": mime_type,
                                            "data": data
                                        }
                                    }));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    } else if msg_role == role::ASSISTANT {
        if let Some(Value::Array(items)) = msg.get("content") {
            for part in items {
                let ptype = part.get("type").and_then(Value::as_str);
                if ptype == Some(openai_block::TEXT) && truthy(part.get("text")) {
                    let mut b = Map::new();
                    b.insert("type".into(), json!(claude_block::TEXT));
                    if let Some(t) = part.get("text") {
                        b.insert("text".into(), t.clone());
                    }
                    blocks.push(Value::Object(b));
                } else if ptype == Some(claude_block::TOOL_USE) {
                    let mut b = Map::new();
                    b.insert("type".into(), json!(claude_block::TOOL_USE));
                    if let Some(v) = part.get("id") {
                        b.insert("id".into(), v.clone());
                    }
                    if let Some(v) = part.get("name") {
                        b.insert("name".into(), v.clone());
                    }
                    if let Some(v) = part.get("input") {
                        b.insert("input".into(), v.clone());
                    }
                    blocks.push(Value::Object(b));
                } else if ptype == Some(claude_block::THINKING) {
                    if let Some(obj) = part.as_object() {
                        let mut thinking_block = obj.clone();
                        thinking_block.shift_remove("cache_control");
                        blocks.push(Value::Object(thinking_block));
                    }
                }
            }
        } else if let Some(content) = msg.get("content").filter(|v| truthy(Some(v))) {
            let text = match content {
                Value::String(s) => s.clone(),
                other => extract_text_content(Some(other), "\n"),
            };
            if !text.is_empty() {
                blocks.push(json!({
                    "type": claude_block::TEXT,
                    "text": text
                }));
            }
        }

        if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
            for tc in tool_calls {
                if tc.get("type").and_then(Value::as_str) == Some(openai_block::FUNCTION) {
                    let func = tc.get("function");
                    let raw_name = func
                        .and_then(|f| f.get("name"))
                        .map(js_string)
                        .unwrap_or_else(|| "undefined".to_string());
                    let tool_name = format!("{CLAUDE_OAUTH_TOOL_PREFIX}{raw_name}");
                    let mut b = Map::new();
                    b.insert("type".into(), json!(claude_block::TOOL_USE));
                    if let Some(id) = tc.get("id") {
                        b.insert("id".into(), id.clone());
                    }
                    b.insert("name".into(), Value::String(tool_name));
                    if let Some(args) = func.and_then(|f| f.get("arguments")) {
                        b.insert("input".into(), safe_parse_json(args, args.clone()));
                    }
                    blocks.push(Value::Object(b));
                }
            }
        }
    }

    blocks
}

fn convert_openai_tool_choice(choice: &Value) -> Value {
    if !truthy(Some(choice)) {
        return json!({ "type": "auto" });
    }
    if let Some(s) = choice.as_str() {
        if s == "required" {
            return json!({ "type": "any" });
        }
        return json!({ "type": "auto" });
    }
    if let Some(obj) = choice.as_object() {
        if let Some(name) = obj
            .get("function")
            .and_then(|f| f.get("name"))
            .filter(|v| truthy(Some(v)))
        {
            let mut m = Map::new();
            m.insert("type".into(), json!("tool"));
            m.insert("name".into(), name.clone());
            return Value::Object(m);
        }
        if let Some(t) = obj.get("type").and_then(Value::as_str) {
            if CLAUDE_TOOL_CHOICE_TYPES.contains(&t) {
                return choice.clone();
            }
        }
    }
    json!({ "type": "auto" })
}

fn openai_to_claude_core(
    model: &str,
    body: Value,
    stream: bool,
) -> (Value, IndexMap<String, String>) {
    let mut tool_name_map: IndexMap<String, String> = IndexMap::new();
    let model_ceiling = get_capabilities_for_model("", model)
        .max_output_tokens
        .filter(|&v| v > 0);

    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    result.insert(
        "max_tokens".into(),
        json!(adjust_max_tokens(&body, model_ceiling)),
    );
    result.insert("stream".into(), Value::Bool(stream));

    if let Some(temp) = body.get("temperature") {
        result.insert("temperature".into(), temp.clone());
    }

    let mut out_messages: Vec<Value> = Vec::new();
    let mut system_parts: Vec<String> = Vec::new();

    if let Some(Value::Array(messages)) = body.get("messages") {
        // Extract system messages
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) == Some(role::SYSTEM) {
                match msg.get("content") {
                    Some(Value::Array(parts)) => {
                        for part in parts {
                            if part.get("type").and_then(Value::as_str) == Some(openai_block::TEXT)
                            {
                                if let Some(text) = part.get("text").and_then(Value::as_str) {
                                    let stripped = strip_anthropic_billing_header(text);
                                    if !stripped.is_empty() {
                                        system_parts.push(stripped);
                                    }
                                }
                            }
                        }
                    }
                    Some(Value::String(s)) => {
                        let stripped = strip_anthropic_billing_header(s);
                        if !stripped.is_empty() {
                            system_parts.push(stripped);
                        }
                    }
                    _ => {}
                }
            }
        }

        // Process non-system messages with merging logic
        let mut current_role: Option<&str> = None;
        let mut current_parts: Vec<Value> = Vec::new();

        let flush_current =
            |out: &mut Vec<Value>, role_opt: Option<&str>, parts: &mut Vec<Value>| {
                if let Some(r) = role_opt {
                    if !parts.is_empty() {
                        let mut m = Map::new();
                        m.insert("role".into(), Value::String(r.to_string()));
                        m.insert("content".into(), Value::Array(std::mem::take(parts)));
                        out.push(Value::Object(m));
                    }
                }
            };

        for msg in messages {
            let msg_role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if msg_role == role::SYSTEM {
                continue;
            }
            let new_role = if msg_role == role::USER || msg_role == role::TOOL {
                role::USER
            } else {
                role::ASSISTANT
            };
            let blocks = get_content_blocks_from_message(msg);
            let has_tool_use = blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE));
            let has_tool_result = blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_RESULT));

            if has_tool_result {
                let mut tool_result_blocks = Vec::new();
                let mut other_blocks = Vec::new();
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_RESULT) {
                        tool_result_blocks.push(b);
                    } else {
                        other_blocks.push(b);
                    }
                }

                flush_current(&mut out_messages, current_role, &mut current_parts);

                if !tool_result_blocks.is_empty() {
                    let mut m = Map::new();
                    m.insert("role".into(), json!(role::USER));
                    m.insert("content".into(), Value::Array(tool_result_blocks));
                    out_messages.push(Value::Object(m));
                }

                if !other_blocks.is_empty() {
                    current_role = Some(new_role);
                    current_parts.extend(other_blocks);
                }
                continue;
            }

            if current_role != Some(new_role) {
                flush_current(&mut out_messages, current_role, &mut current_parts);
                current_role = Some(new_role);
            }

            current_parts.extend(blocks);

            if has_tool_use {
                flush_current(&mut out_messages, current_role, &mut current_parts);
            }
        }

        flush_current(&mut out_messages, current_role, &mut current_parts);

        // Add cache_control to last assistant message
        for msg in out_messages.iter_mut().rev() {
            if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
                if let Some(Value::Array(content)) = msg.get_mut("content") {
                    if !content.is_empty() {
                        for block in content.iter_mut().rev() {
                            let btype = block.get("type").and_then(Value::as_str);
                            if matches!(
                                btype,
                                Some(claude_block::TEXT)
                                    | Some(claude_block::TOOL_USE)
                                    | Some(claude_block::TOOL_RESULT)
                                    | Some(claude_block::IMAGE)
                            ) {
                                if let Some(bobj) = block.as_object_mut() {
                                    bobj.insert(
                                        "cache_control".into(),
                                        json!({ "type": "ephemeral" }),
                                    );
                                }
                                break;
                            }
                        }
                        break;
                    }
                }
            }
        }
    }

    result.insert("messages".into(), Value::Array(out_messages));

    // Handle response_format for JSON mode
    if let Some(rf) = body.get("response_format").filter(|v| truthy(Some(v))) {
        match rf.get("type").and_then(Value::as_str) {
            Some("json_schema") => {
                if let Some(schema) = rf
                    .get("json_schema")
                    .and_then(|js| js.get("schema"))
                    .filter(|v| truthy(Some(v)))
                {
                    if let Ok(schema_json) = serde_json::to_string_pretty(schema) {
                        system_parts.push(format!(
                            "You must respond with valid JSON that strictly follows this JSON schema:\n```json\n{schema_json}\n```\nRespond ONLY with the JSON object, no other text."
                        ));
                    }
                }
            }
            Some("json_object") => {
                system_parts.push(
                    "You must respond with valid JSON. Respond ONLY with a JSON object, no other text."
                        .to_string(),
                );
            }
            _ => {}
        }
    }

    // System with Claude Code prompt and cache_control
    let claude_code_prompt = json!({
        "type": claude_block::TEXT,
        "text": CLAUDE_SYSTEM_PROMPT
    });
    if !system_parts.is_empty() {
        let system_text = system_parts.join("\n");
        result.insert(
            "system".into(),
            json!([
                claude_code_prompt,
                {
                    "type": claude_block::TEXT,
                    "text": system_text,
                    "cache_control": { "type": "ephemeral", "ttl": "1h" }
                }
            ]),
        );
    } else {
        result.insert("system".into(), Value::Array(vec![claude_code_prompt]));
    }

    // Tools
    if let Some(Value::Array(tools)) = body.get("tools") {
        let mut out_tools: Vec<Value> = Vec::with_capacity(tools.len());
        for tool in tools {
            let tool_type = tool.get("type").and_then(Value::as_str);
            if let Some(tt) = tool_type {
                if !tt.is_empty() && tt != openai_block::FUNCTION {
                    out_tools.push(tool.clone());
                    continue;
                }
            }

            let tool_data = tool
                .get("function")
                .filter(|v| !v.is_null())
                .unwrap_or(tool);
            let original_name = tool_data
                .get("name")
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            let tool_name = format!("{CLAUDE_OAUTH_TOOL_PREFIX}{original_name}");
            tool_name_map.insert(tool_name.clone(), original_name);

            let description = tool_data
                .get("description")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let input_schema = tool_data
                .get("parameters")
                .filter(|v| truthy(Some(v)))
                .or_else(|| tool_data.get("input_schema").filter(|v| truthy(Some(v))))
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {}, "required": [] }));

            let mut t = Map::new();
            t.insert("name".into(), Value::String(tool_name));
            t.insert("description".into(), description);
            t.insert("input_schema".into(), input_schema);
            out_tools.push(Value::Object(t));
        }

        if let Some(last) = out_tools.last_mut().and_then(Value::as_object_mut) {
            last.insert(
                "cache_control".into(),
                json!({ "type": "ephemeral", "ttl": "1h" }),
            );
        }
        result.insert("tools".into(), Value::Array(out_tools));
    }

    // Tool choice
    if let Some(tc) = body.get("tool_choice").filter(|v| truthy(Some(v))) {
        result.insert("tool_choice".into(), convert_openai_tool_choice(tc));
    }

    (Value::Object(result), tool_name_map)
}

pub fn openai_to_claude_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let (result, tool_name_map) = openai_to_claude_core(model, body, stream);
    if !tool_name_map.is_empty() {
        ctx.tool_name_map = Some(tool_name_map);
    }
    Ok(result)
}

fn strip_prefix_in_obj(obj: &mut Map<String, Value>, prefix: &str) {
    if prefix.is_empty() {
        return;
    }
    if let Some(Value::Array(tools)) = obj.get_mut("tools") {
        for tool in tools.iter_mut() {
            if let Some(name) = tool
                .get("name")
                .and_then(Value::as_str)
                .and_then(|n| n.strip_prefix(prefix))
                .map(str::to_string)
            {
                if let Some(tobj) = tool.as_object_mut() {
                    tobj.insert("name".into(), Value::String(name));
                }
            }
        }
    }
    if let Some(Value::Array(messages)) = obj.get_mut("messages") {
        for msg in messages.iter_mut() {
            if let Some(Value::Array(content)) = msg.get_mut("content") {
                for block in content.iter_mut() {
                    if block.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE) {
                        if let Some(name) = block
                            .get("name")
                            .and_then(Value::as_str)
                            .and_then(|n| n.strip_prefix(prefix))
                            .map(str::to_string)
                        {
                            if let Some(bobj) = block.as_object_mut() {
                                bobj.insert("name".into(), Value::String(name));
                            }
                        }
                    }
                }
            }
        }
    }
}

/// `openaiToClaudeRequestForAntigravity(model, body, stream)`:
/// OpenAI → Claude format without Claude Code system prompt modifications.
pub fn openai_to_claude_request_for_antigravity(model: &str, body: Value, stream: bool) -> Value {
    let (mut result, _) = openai_to_claude_core(model, body, stream);

    if let Some(obj) = result.as_object_mut() {
        let remove_system = if let Some(Value::Array(system)) = obj.get_mut("system") {
            system.retain(|block| {
                !block
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("You are Claude Code"))
            });
            system.is_empty()
        } else {
            false
        };
        if remove_system {
            obj.shift_remove("system");
        }

        strip_prefix_in_obj(obj, CLAUDE_OAUTH_TOOL_PREFIX);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_tool_choice_variants() {
        assert_eq!(
            convert_openai_tool_choice(&json!("auto")),
            json!({"type": "auto"})
        );
        assert_eq!(
            convert_openai_tool_choice(&json!("none")),
            json!({"type": "auto"})
        );
        assert_eq!(
            convert_openai_tool_choice(&json!("required")),
            json!({"type": "any"})
        );
        assert_eq!(
            convert_openai_tool_choice(&json!({"type": "function", "function": {"name": "foo"}})),
            json!({"type": "tool", "name": "foo"})
        );
        assert_eq!(
            convert_openai_tool_choice(
                &json!({"type": "tool", "name": "bar", "disable_parallel_tool_use": true})
            ),
            json!({"type": "tool", "name": "bar", "disable_parallel_tool_use": true})
        );
        assert_eq!(
            convert_openai_tool_choice(&json!({"type": "bogus"})),
            json!({"type": "auto"})
        );
    }

    #[test]
    fn antigravity_helper_strips_claude_code_prompt() {
        let body = json!({
            "messages": [
                {"role": "system", "content": "Custom instruction."},
                {"role": "user", "content": "Hello"}
            ]
        });
        let out = openai_to_claude_request_for_antigravity("claude-sonnet-4", body, true);
        let sys = out["system"].as_array().unwrap();
        assert_eq!(sys.len(), 1);
        assert_eq!(sys[0]["text"], json!("Custom instruction."));

        let body_no_sys = json!({ "messages": [{"role": "user", "content": "Hi"}] });
        let out2 = openai_to_claude_request_for_antigravity("claude-sonnet-4", body_no_sys, false);
        assert!(out2.get("system").is_none());
    }

    #[test]
    fn converts_images_pdf_and_response_format() {
        let body = json!({
            "response_format": { "type": "json_object" },
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "Inspect" },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    { "type": "file", "file": { "file_data": "data:application/pdf;base64,JVBERi0=" } }
                ]
            }]
        });
        let mut ctx = RequestCtx::new(Some("anthropic"));
        let out = openai_to_claude_request("claude-sonnet-4", body, true, &mut ctx).unwrap();
        assert_eq!(
            out["messages"][0]["content"][1]["source"]["type"],
            json!("base64")
        );
        assert_eq!(out["messages"][0]["content"][2]["type"], json!("document"));
        assert!(out["system"][1]["text"]
            .as_str()
            .unwrap()
            .contains("Respond ONLY with a JSON object"));
    }
}

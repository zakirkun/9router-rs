//! Request translator (reference: `open-sse/translator/request/claude-to-openai.js`).
//!
//! OWNER: translator agent "claude".

use crate::translator::concerns::{
    adjust_max_tokens, collapse_text_parts, encode_data_uri, js_string, js_stringify,
    strip_anthropic_billing_header, truthy,
};
use crate::translator::schema::{claude_block, openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

fn system_reminder_text(content: Option<&Value>) -> String {
    let parts: Vec<String> = match content {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some(claude_block::TEXT))
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    };
    let text = parts.join("\n");
    if text.trim().is_empty() {
        return String::new();
    }
    format!("<instructions>\n{text}\n</instructions>")
}

fn convert_claude_message(mut msg: Value, preserve_cache_control: bool) -> Vec<Value> {
    // Normalize bare content block object to a one-element array before role branch
    if let Some(obj) = msg.as_object_mut() {
        if let Some(c) = obj.get_mut("content") {
            if c.is_object() {
                let taken = std::mem::replace(c, Value::Null);
                *c = Value::Array(vec![taken]);
            }
        }
    }

    let msg_role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    if msg_role == role::SYSTEM {
        let text = system_reminder_text(msg.get("content"));
        if text.is_empty() {
            return Vec::new();
        }
        return vec![json!({ "role": role::USER, "content": text })];
    }

    let out_role = if msg_role == role::USER || msg_role == role::TOOL {
        role::USER
    } else {
        role::ASSISTANT
    };

    if let Some(Value::String(s)) = msg.get("content") {
        return vec![json!({ "role": out_role, "content": s })];
    }

    let Some(Value::Array(blocks)) = msg.get("content") else {
        return Vec::new();
    };

    let mut parts: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();

    for block in blocks {
        let Some(btype) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match btype {
            claude_block::TEXT => {
                let mut part = Map::new();
                part.insert("type".into(), json!(openai_block::TEXT));
                if let Some(t) = block.get("text") {
                    part.insert("text".into(), t.clone());
                }
                if preserve_cache_control {
                    if let Some(cc) = block.get("cache_control").filter(|v| truthy(Some(v))) {
                        part.insert("cache_control".into(), cc.clone());
                    }
                }
                parts.push(Value::Object(part));
            }
            claude_block::IMAGE => {
                if block
                    .get("source")
                    .and_then(|s| s.get("type"))
                    .and_then(Value::as_str)
                    == Some("base64")
                {
                    let src = block.get("source");
                    let mime = src
                        .and_then(|s| s.get("media_type"))
                        .map(js_string)
                        .unwrap_or_else(|| "undefined".to_string());
                    let data = src
                        .and_then(|s| s.get("data"))
                        .map(js_string)
                        .unwrap_or_else(|| "undefined".to_string());
                    parts.push(json!({
                        "type": openai_block::IMAGE_URL,
                        "image_url": {
                            "url": encode_data_uri(&mime, &data)
                        }
                    }));
                }
            }
            claude_block::TOOL_USE => {
                let args = match block.get("input").filter(|v| truthy(Some(v))) {
                    Some(v) => js_stringify(v),
                    None => "{}".to_string(),
                };
                let mut func = Map::new();
                if let Some(name) = block.get("name") {
                    func.insert("name".into(), name.clone());
                }
                func.insert("arguments".into(), Value::String(args));

                let mut tc = Map::new();
                if let Some(id) = block.get("id") {
                    tc.insert("id".into(), id.clone());
                }
                tc.insert("type".into(), json!(openai_block::FUNCTION));
                tc.insert("function".into(), Value::Object(func));
                tool_calls.push(Value::Object(tc));
            }
            claude_block::TOOL_RESULT => {
                let mut result_content = String::new();
                let mut result_images: Vec<Value> = Vec::new();
                match block.get("content") {
                    Some(Value::String(s)) => {
                        result_content = s.clone();
                    }
                    Some(Value::Array(items)) => {
                        let mut text_items: Vec<String> = Vec::new();
                        for c in items {
                            let ctype = c.get("type").and_then(Value::as_str);
                            if ctype == Some(claude_block::IMAGE)
                                && c.get("source")
                                    .and_then(|s| s.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("base64")
                            {
                                let src = c.get("source");
                                let mime = src
                                    .and_then(|s| s.get("media_type"))
                                    .map(js_string)
                                    .unwrap_or_else(|| "undefined".to_string());
                                let data = src
                                    .and_then(|s| s.get("data"))
                                    .map(js_string)
                                    .unwrap_or_else(|| "undefined".to_string());
                                result_images.push(json!({
                                    "type": openai_block::IMAGE_URL,
                                    "image_url": { "url": encode_data_uri(&mime, &data) }
                                }));
                            }
                            if ctype == Some(claude_block::TEXT) {
                                let t = match c.get("text") {
                                    Some(Value::String(s)) => s.clone(),
                                    Some(Value::Null) | None => String::new(),
                                    Some(other) => js_string(other),
                                };
                                text_items.push(t);
                            }
                        }
                        let joined = text_items.join("\n");
                        if !joined.is_empty() {
                            result_content = joined;
                        } else if !result_images.is_empty() {
                            result_content = String::new();
                        } else {
                            result_content = js_stringify(&Value::Array(items.clone()));
                        }
                    }
                    Some(other) if truthy(Some(other)) => {
                        result_content = js_stringify(other);
                    }
                    _ => {}
                }

                let mut tr = Map::new();
                tr.insert("role".into(), json!(role::TOOL));
                if let Some(tid) = block.get("tool_use_id") {
                    tr.insert("tool_call_id".into(), tid.clone());
                }
                tr.insert("content".into(), Value::String(result_content));
                tool_results.push(Value::Object(tr));

                if !result_images.is_empty() {
                    let tid = block
                        .get("tool_use_id")
                        .map(js_string)
                        .unwrap_or_else(|| "undefined".to_string());
                    parts.push(json!({
                        "type": openai_block::TEXT,
                        "text": format!("[Image from tool result {tid}]")
                    }));
                    parts.extend(result_images);
                }
            }
            _ => {}
        }
    }

    if !tool_results.is_empty() {
        if !parts.is_empty() {
            tool_results.push(json!({
                "role": role::USER,
                "content": collapse_text_parts(parts, preserve_cache_control)
            }));
        }
        return tool_results;
    }

    if !tool_calls.is_empty() {
        let mut res = Map::new();
        res.insert("role".into(), json!(role::ASSISTANT));
        if !parts.is_empty() {
            res.insert(
                "content".into(),
                collapse_text_parts(parts, preserve_cache_control),
            );
        }
        res.insert("tool_calls".into(), Value::Array(tool_calls));
        return vec![Value::Object(res)];
    }

    if !parts.is_empty() {
        return vec![json!({
            "role": out_role,
            "content": collapse_text_parts(parts, preserve_cache_control)
        })];
    }

    if blocks.is_empty() {
        return vec![json!({ "role": out_role, "content": "" })];
    }

    Vec::new()
}

fn fix_missing_tool_responses_openai(messages: &mut Vec<Value>) {
    let mut i = 0;
    while i < messages.len() {
        let tool_call_ids: Vec<Value> = {
            let msg = &messages[i];
            if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
                match msg.get("tool_calls").and_then(Value::as_array) {
                    Some(tcs) if !tcs.is_empty() => tcs
                        .iter()
                        .map(|tc| tc.get("id").cloned().unwrap_or(Value::Null))
                        .collect(),
                    _ => Vec::new(),
                }
            } else {
                Vec::new()
            }
        };

        if !tool_call_ids.is_empty() {
            let mut responded_ids: HashSet<String> = HashSet::new();
            let mut insert_position = i + 1;
            let mut j = i + 1;
            while j < messages.len() {
                let next_msg = &messages[j];
                if next_msg.get("role").and_then(Value::as_str) == Some(role::TOOL) {
                    if let Some(tid) = next_msg.get("tool_call_id").filter(|v| truthy(Some(v))) {
                        responded_ids.insert(js_string(tid));
                        insert_position = j + 1;
                        j += 1;
                        continue;
                    }
                }
                break;
            }

            let missing: Vec<Value> = tool_call_ids
                .into_iter()
                .filter(|id| !responded_ids.contains(&js_string(id)))
                .map(|id| {
                    let mut m = Map::new();
                    m.insert("role".into(), json!(role::TOOL));
                    if !id.is_null() {
                        m.insert("tool_call_id".into(), id);
                    }
                    m.insert("content".into(), json!("[No response received]"));
                    Value::Object(m)
                })
                .collect();

            if !missing.is_empty() {
                let added = missing.len();
                messages.splice(insert_position..insert_position, missing);
                i = insert_position + added;
                continue;
            }
        }
        i += 1;
    }
}

fn convert_tool_choice(choice: &Value) -> Value {
    if !truthy(Some(choice)) {
        return json!("auto");
    }
    if choice.is_string() {
        return choice.clone();
    }
    match choice.get("type").and_then(Value::as_str) {
        Some("auto") => json!("auto"),
        Some("any") => json!("required"),
        Some("tool") => {
            let mut func = Map::new();
            if let Some(name) = choice.get("name") {
                func.insert("name".into(), name.clone());
            }
            let mut out = Map::new();
            out.insert("type".into(), json!(openai_block::FUNCTION));
            out.insert("function".into(), Value::Object(func));
            Value::Object(out)
        }
        _ => json!("auto"),
    }
}

pub fn claude_to_openai_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let preserve_cache = ctx.preserve_cache_control;
    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    let mut out_messages: Vec<Value> = Vec::new();

    // System message
    if let Some(sys) = body.get("system").filter(|v| truthy(Some(v))) {
        let mut system_content: Value = match sys {
            Value::Array(arr) => {
                let joined = arr
                    .iter()
                    .map(|s| {
                        let raw = s.get("text").and_then(Value::as_str).unwrap_or("");
                        strip_anthropic_billing_header(raw)
                    })
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                Value::String(joined)
            }
            Value::String(s) => Value::String(strip_anthropic_billing_header(s)),
            _ => Value::String(String::new()),
        };

        if preserve_cache {
            if let Value::Array(arr) = sys {
                if arr.iter().any(|s| truthy(s.get("cache_control"))) {
                    let mut system_parts: Vec<Value> = Vec::new();
                    for block in arr {
                        let raw = block.get("text").and_then(Value::as_str).unwrap_or("");
                        let text = strip_anthropic_billing_header(raw);
                        if !text.is_empty() {
                            let mut part = Map::new();
                            part.insert("type".into(), json!(openai_block::TEXT));
                            part.insert("text".into(), Value::String(text));
                            if let Some(cc) = block.get("cache_control").filter(|v| truthy(Some(v)))
                            {
                                part.insert("cache_control".into(), cc.clone());
                            }
                            system_parts.push(Value::Object(part));
                        } else if let Some(cc) =
                            block.get("cache_control").filter(|v| truthy(Some(v)))
                        {
                            if let Some(last) =
                                system_parts.last_mut().and_then(Value::as_object_mut)
                            {
                                last.insert("cache_control".into(), cc.clone());
                            }
                        }
                    }
                    if system_parts.iter().any(|p| truthy(p.get("cache_control"))) {
                        system_content = Value::Array(system_parts);
                    } else {
                        let joined = system_parts
                            .iter()
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n");
                        system_content = Value::String(joined);
                    }
                }
            }
        }

        let has_sys = match &system_content {
            Value::Array(a) => !a.is_empty(),
            Value::String(s) => !s.is_empty(),
            other => truthy(Some(other)),
        };
        if has_sys {
            out_messages.push(json!({
                "role": role::SYSTEM,
                "content": system_content
            }));
        }
    }

    // Convert messages
    if let Some(Value::Array(messages)) = body.get("messages") {
        for msg in messages {
            out_messages.extend(convert_claude_message(msg.clone(), preserve_cache));
        }
    }

    fix_missing_tool_responses_openai(&mut out_messages);

    result.insert("messages".into(), Value::Array(out_messages));
    result.insert("stream".into(), Value::Bool(stream));

    // Max tokens: cap at the model's real output ceiling (JS `opts.modelMaxOutput`).
    if truthy(body.get("max_tokens")) {
        let ceiling = ctx
            .provider
            .map(|p| crate::registry::capabilities::get_capabilities_for_model(p, model))
            .and_then(|c| c.max_output_tokens)
            .filter(|&v| v > 0);
        result.insert(
            "max_tokens".into(),
            json!(adjust_max_tokens(&body, ceiling)),
        );
    }

    // Temperature
    if let Some(temp) = body.get("temperature") {
        result.insert("temperature".into(), temp.clone());
    }

    // Tools
    if let Some(Value::Array(tools)) = body.get("tools") {
        let out_tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                let mut func = Map::new();
                if let Some(name) = tool.get("name") {
                    func.insert("name".into(), name.clone());
                }
                let desc = match tool.get("description").filter(|v| truthy(Some(v))) {
                    Some(v) => js_string(v),
                    None => String::new(),
                };
                func.insert("description".into(), Value::String(desc));
                let params = tool
                    .get("input_schema")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                func.insert("parameters".into(), params);

                let mut out = Map::new();
                out.insert("type".into(), json!(openai_block::FUNCTION));
                out.insert("function".into(), Value::Object(func));
                Value::Object(out)
            })
            .collect();
        result.insert("tools".into(), Value::Array(out_tools));
    }

    // Tool choice
    if let Some(tc) = body.get("tool_choice").filter(|v| truthy(Some(v))) {
        result.insert("tool_choice".into(), convert_tool_choice(tc));
    }

    // Reasoning effort & reasoning
    if let Some(re) = body.get("reasoning_effort") {
        result.insert("reasoning_effort".into(), re.clone());
    } else if let Some(effort) = body.get("output_config").and_then(|oc| oc.get("effort")) {
        result.insert("reasoning_effort".into(), effort.clone());
    } else if let Some(effort) = body.get("reasoning").and_then(|r| r.get("effort")) {
        result.insert("reasoning_effort".into(), effort.clone());
    }

    if let Some(reasoning) = body.get("reasoning") {
        result.insert("reasoning".into(), reasoning.clone());
    }

    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_missing_tool_responses_and_preserves_cache_control() {
        let body = json!({
            "system": [
                { "type": "text", "text": "x-anthropic-billing-header: cc_version=1;\nReal sys" },
                { "type": "text", "text": "More", "cache_control": { "type": "ephemeral" } }
            ],
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "id": "t1", "name": "a", "input": {"k": 1} },
                        { "type": "tool_use", "id": "t2", "name": "b", "input": {} }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": "t1", "content": "ok" }
                    ]
                }
            ]
        });
        let mut ctx = RequestCtx::new(Some("openai"));
        ctx.preserve_cache_control = true;
        let out = claude_to_openai_request("gpt-4o", body, true, &mut ctx).unwrap();
        assert!(out["messages"][0]["content"].is_array());
        assert_eq!(out["messages"][0]["content"][0]["text"], json!("Real sys"));
        assert_eq!(
            out["messages"][0]["content"][1]["cache_control"],
            json!({"type": "ephemeral"})
        );
        // Synthetic tool response inserted for missing t2
        assert_eq!(out["messages"][3]["role"], json!("tool"));
        assert_eq!(out["messages"][3]["tool_call_id"], json!("t2"));
        assert_eq!(
            out["messages"][3]["content"],
            json!("[No response received]")
        );
    }

    #[test]
    fn hoists_tool_result_images_to_user_message() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_9",
                    "content": [
                        { "type": "text", "text": "Screenshot:" },
                        { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": "AA==" } }
                    ]
                }]
            }]
        });
        let mut ctx = RequestCtx::new(Some("openai"));
        let out = claude_to_openai_request("gpt-4o", body, true, &mut ctx).unwrap();
        assert_eq!(out["messages"][0]["role"], json!("tool"));
        assert_eq!(out["messages"][0]["content"], json!("Screenshot:"));
        assert_eq!(out["messages"][1]["role"], json!("user"));
        assert_eq!(
            out["messages"][1]["content"][0]["text"],
            json!("[Image from tool result toolu_9]")
        );
        assert_eq!(
            out["messages"][1]["content"][1]["image_url"]["url"],
            json!("data:image/png;base64,AA==")
        );
    }

    #[test]
    fn folds_mid_conversation_system_and_bare_object_content() {
        let body = json!({
            "messages": [
                { "role": "user", "content": { "type": "text", "text": "Hi" } },
                { "role": "system", "content": { "type": "text", "text": "Stay focused" } }
            ]
        });
        let mut ctx = RequestCtx::new(Some("openai"));
        let out = claude_to_openai_request("gpt-4o", body, true, &mut ctx).unwrap();
        assert_eq!(out["messages"][0], json!({"role": "user", "content": "Hi"}));
        assert_eq!(
            out["messages"][1],
            json!({"role": "user", "content": "<instructions>\nStay focused\n</instructions>"})
        );
    }
}

//! Request translators openai-responses <-> openai
//! (reference: `open-sse/translator/request/openai-responses.js`).
//!
//! OWNER: translator agent "responses".

use crate::translator::concerns::{js_string, js_stringify, truthy};
use crate::translator::formats::responses_api::{
    clamp_responses_call_id, coerce_responses_arguments, coerce_responses_output,
    convert_responses_message_content, normalize_responses_input,
};
use crate::translator::schema::{openai_block, responses_item, role};
use crate::translator::{RequestCtx, TranslateError};
use indexmap::IndexSet;
use serde_json::{json, Map, Value};

const MAX_TOOL_NAME_LEN: usize = 128;

fn truncate_chars(s: &str, max_len: usize) -> String {
    if s.chars().count() > max_len {
        s.chars().take(max_len).collect()
    } else {
        s.to_string()
    }
}

/// Extract reasoning text from `summary[].text` or `content[].text` on a Responses
/// `reasoning` input item (`encrypted_content` is continuity-only).
fn extract_reasoning_item_text(item: &Value) -> String {
    if let Some(Value::Array(summary)) = item.get("summary") {
        let parts: Vec<String> = summary
            .iter()
            .filter_map(|s| s.get("text").filter(|v| truthy(Some(v))).map(js_string))
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(Value::Array(content)) = item.get("content") {
        let parts: Vec<String> = content
            .iter()
            .filter_map(|c| c.get("text").filter(|v| truthy(Some(v))).map(js_string))
            .filter(|s| !s.is_empty())
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    String::new()
}

fn attach_pending_reasoning(
    msg: &mut Map<String, Value>,
    pending_reasoning: &mut String,
    pending_encrypted: &mut String,
) {
    if !pending_reasoning.is_empty() {
        msg.insert(
            "reasoning_content".into(),
            Value::String(std::mem::take(pending_reasoning)),
        );
    }
    if !pending_encrypted.is_empty() {
        msg.insert(
            "encrypted_content".into(),
            Value::String(std::mem::take(pending_encrypted)),
        );
    }
}

/// Ensure object schema always has `properties` field (required by Codex Responses API).
fn normalize_tool_parameters(params: Option<&Value>) -> Value {
    if !truthy(params) {
        return json!({ "type": "object", "properties": {} });
    }
    if let Some(Value::Object(obj)) = params {
        if obj.get("type").and_then(Value::as_str) == Some("object")
            && !truthy(obj.get("properties"))
        {
            let mut out = obj.clone();
            out.insert("properties".into(), Value::Object(Map::new()));
            return Value::Object(out);
        }
        return Value::Object(obj.clone());
    }
    params
        .cloned()
        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }))
}

/// Extract plain text from a system/developer message for Responses `instructions`.
fn extract_instructions_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|c| {
                if let Some(Value::String(t)) = c.get("text") {
                    if !t.is_empty() {
                        return Some(t.as_str());
                    }
                } else if let Some(Value::String(t)) = c.get("content") {
                    if !t.is_empty() {
                        return Some(t.as_str());
                    }
                }
                None
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Build a Responses `reasoning` input item from Chat Completions assistant fields.
/// Preserves encrypted blobs needed by `store: false` multi-turn (Grok CLI / Codex).
fn build_reasoning_input_item(msg: &Value) -> Option<Value> {
    let obj = msg.as_object()?;

    let encrypted = obj
        .get("encrypted_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("reasoning_encrypted_content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            obj.get("reasoning")
                .and_then(Value::as_object)
                .and_then(|r| r.get("encrypted_content"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");

    let summary_text = if let Some(s) = obj
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        s.to_string()
    } else if let Some(s) = obj
        .get("reasoning")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        s.to_string()
    } else if let Some(Value::Array(details)) = obj.get("reasoning_details") {
        details
            .iter()
            .filter_map(|d| {
                if let Some(Value::String(t)) = d.get("text") {
                    if !t.is_empty() {
                        return Some(t.as_str());
                    }
                } else if let Some(Value::String(t)) = d.get("content") {
                    if !t.is_empty() {
                        return Some(t.as_str());
                    }
                }
                None
            })
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };

    if encrypted.is_empty() && summary_text.is_empty() {
        return None;
    }

    let mut item = Map::new();
    item.insert(
        "type".into(),
        Value::String(responses_item::REASONING.into()),
    );
    if !summary_text.is_empty() {
        item.insert(
            "summary".into(),
            json!([{ "type": responses_item::SUMMARY_TEXT, "text": summary_text }]),
        );
    }
    if !encrypted.is_empty() {
        item.insert(
            "encrypted_content".into(),
            Value::String(encrypted.to_string()),
        );
    }
    Some(Value::Object(item))
}

/// Convert OpenAI Responses API request to OpenAI Chat Completions format
/// (`openaiResponsesToOpenAIRequest`).
pub fn openai_responses_to_openai_request(
    _model: &str,
    body: Value,
    _stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    if !truthy(body.get("input")) {
        return Ok(body);
    }
    let Some(body_obj) = body.as_object() else {
        return Ok(body);
    };
    let Some(input_items) = body_obj.get("input").and_then(normalize_responses_input) else {
        return Ok(body);
    };

    let mut result = body_obj.clone();
    // Insert `messages` at the same key position as JS (`result.messages = []` right after spread).
    result.insert("messages".into(), Value::Array(Vec::new()));

    let mut messages: Vec<Value> = Vec::new();
    if let Some(instr) = body_obj.get("instructions").filter(|v| truthy(Some(v))) {
        messages.push(json!({ "role": role::SYSTEM, "content": instr }));
    }

    let mut current_assistant_msg: Option<Map<String, Value>> = None;
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let mut pending_reasoning = String::new();
    let mut pending_reasoning_encrypted = String::new();
    let mut additional_tools: Vec<Value> = Vec::new();
    let mut custom_tool_names: IndexSet<String> = IndexSet::new();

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
                if item.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
                    attach_pending_reasoning(
                        &mut msg,
                        &mut pending_reasoning,
                        &mut pending_reasoning_encrypted,
                    );
                } else {
                    pending_reasoning.clear();
                    pending_reasoning_encrypted.clear();
                }
                messages.push(Value::Object(msg));
            }
            Some(responses_item::FUNCTION_CALL) | Some(responses_item::CUSTOM_TOOL_CALL) => {
                let is_custom = item_type.as_deref() == Some(responses_item::CUSTOM_TOOL_CALL);
                if current_assistant_msg.is_none() {
                    let mut m = Map::new();
                    m.insert("role".into(), Value::String(role::ASSISTANT.into()));
                    m.insert("content".into(), Value::Null);
                    m.insert("tool_calls".into(), Value::Array(Vec::new()));
                    attach_pending_reasoning(
                        &mut m,
                        &mut pending_reasoning,
                        &mut pending_reasoning_encrypted,
                    );
                    current_assistant_msg = Some(m);
                }
                let Some(name) = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                if is_custom {
                    custom_tool_names.insert(name.to_string());
                }
                let arguments_str = if is_custom {
                    let input_str = match item.get("input") {
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => js_stringify(&Value::String(String::new())),
                        Some(other) => js_stringify(other),
                    };
                    js_stringify(&json!({ "input": input_str }))
                } else {
                    match item.get("arguments") {
                        Some(Value::String(s)) => s.clone(),
                        None | Some(Value::Null) => "{}".to_string(),
                        Some(other) => js_stringify(other),
                    }
                };
                let mut tc = Map::new();
                if let Some(cid) = item.get("call_id") {
                    tc.insert("id".into(), cid.clone());
                }
                tc.insert("type".into(), Value::String(openai_block::FUNCTION.into()));
                tc.insert(
                    "function".into(),
                    json!({
                        "name": name,
                        "arguments": arguments_str,
                    }),
                );
                if let Some(assistant) = current_assistant_msg.as_mut() {
                    if let Some(Value::Array(tcs)) = assistant.get_mut("tool_calls") {
                        tcs.push(Value::Object(tc));
                    }
                }
            }
            Some(responses_item::FUNCTION_CALL_OUTPUT)
            | Some(responses_item::CUSTOM_TOOL_CALL_OUTPUT) => {
                if let Some(msg) = current_assistant_msg.take() {
                    messages.push(Value::Object(msg));
                }
                if !pending_tool_results.is_empty() {
                    messages.append(&mut pending_tool_results);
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
                messages.push(Value::Object(tr));
            }
            Some(responses_item::ADDITIONAL_TOOLS) => {
                if let Some(Value::Array(tools)) = item.get("tools") {
                    additional_tools.extend(tools.iter().cloned());
                }
            }
            Some(responses_item::REASONING) => {
                let txt = extract_reasoning_item_text(&item);
                if !txt.is_empty() {
                    if !pending_reasoning.is_empty() {
                        pending_reasoning.push('\n');
                    }
                    pending_reasoning.push_str(&txt);
                }
                if let Some(Value::String(enc)) = item.get("encrypted_content") {
                    if !enc.is_empty() {
                        pending_reasoning_encrypted = enc.clone();
                    }
                }
            }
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

    // Convert tools (merging top-level `body.tools` + any `additional_tools` items).
    let mut response_tools: Vec<Value> = body_obj
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    response_tools.extend(additional_tools);

    if !response_tools.is_empty() {
        let converted: Vec<Value> = response_tools
            .into_iter()
            .filter_map(|tool| {
                if truthy(tool.get("function")) {
                    return Some(tool);
                }
                let name = tool
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())?
                    .to_string();

                if tool.get("type").and_then(Value::as_str) == Some("custom") {
                    custom_tool_names.insert(name.clone());
                    let fmt = tool.get("format");
                    let format_parts: Vec<String> = [
                        fmt.and_then(|f| f.get("syntax"))
                            .filter(|v| truthy(Some(v)))
                            .map(js_string),
                        fmt.and_then(|f| f.get("definition"))
                            .filter(|v| truthy(Some(v)))
                            .map(js_string),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect();
                    let format_hint = format_parts.join("\n");
                    let base_desc = tool
                        .get("description")
                        .filter(|v| truthy(Some(v)))
                        .map(js_string)
                        .unwrap_or_default();
                    let desc = [base_desc, format_hint]
                        .into_iter()
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    return Some(json!({
                        "type": openai_block::FUNCTION,
                        "function": {
                            "name": name,
                            "description": desc,
                            "parameters": {
                                "type": "object",
                                "properties": {
                                    "input": {
                                        "type": "string",
                                        "description": "Raw freeform input for this custom tool"
                                    }
                                },
                                "required": ["input"],
                                "additionalProperties": false
                            }
                        }
                    }));
                }

                let description = tool
                    .get("description")
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                    .unwrap_or_default();
                let mut func = Map::new();
                func.insert("name".into(), Value::String(name));
                func.insert("description".into(), Value::String(description));
                func.insert(
                    "parameters".into(),
                    normalize_tool_parameters(tool.get("parameters")),
                );
                if let Some(strict) = tool.get("strict") {
                    func.insert("strict".into(), strict.clone());
                }
                let mut out = Map::new();
                out.insert("type".into(), Value::String(openai_block::FUNCTION.into()));
                out.insert("function".into(), Value::Object(func));
                Some(Value::Object(out))
            })
            .collect();
        result.insert("tools".into(), Value::Array(converted));
    }

    if !custom_tool_names.is_empty() {
        ctx.custom_tool_names = custom_tool_names.into_iter().collect();
    }

    // Cleanup Responses API specific fields
    if let Some(max_out) = result.get("max_output_tokens").cloned() {
        if !result.contains_key("max_tokens") {
            result.insert("max_tokens".into(), max_out);
        }
        result.shift_remove("max_output_tokens");
    }

    result.shift_remove("input");
    result.shift_remove("instructions");
    result.shift_remove("include");
    result.shift_remove("prompt_cache_key");
    result.shift_remove("store");
    if let Some(effort) = result
        .get("reasoning")
        .and_then(Value::as_object)
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string)
    {
        result.insert("reasoning_effort".into(), Value::String(effort));
    }
    result.shift_remove("reasoning");
    result.shift_remove("client_metadata");

    Ok(Value::Object(result))
}

/// Convert OpenAI Chat Completions request to OpenAI Responses API format
/// (`openaiToOpenAIResponsesRequest`).
pub fn openai_to_openai_responses_request(
    model: &str,
    body: Value,
    _stream: bool,
    _ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let Some(body_obj) = body.as_object() else {
        return Ok(body);
    };

    // Body already in Responses API format (e.g. Cursor CLI calling /chat/completions with input[])
    if truthy(body_obj.get("input")) {
        let mut out = body_obj.clone();
        out.insert("model".into(), Value::String(model.to_string()));
        out.insert("stream".into(), Value::Bool(true));
        if !out.contains_key("max_output_tokens") {
            if let Some(v) = out.get("max_completion_tokens").cloned() {
                out.insert("max_output_tokens".into(), v);
            } else if let Some(v) = out.get("max_tokens").cloned() {
                out.insert("max_output_tokens".into(), v);
            }
        }
        out.shift_remove("max_tokens");
        out.shift_remove("max_completion_tokens");
        return Ok(Value::Object(out));
    }

    let mut input: Vec<Value> = Vec::new();
    let mut instructions: Option<String> = None;

    if let Some(Value::Array(messages)) = body_obj.get("messages") {
        for msg in messages {
            let msg_role = msg.get("role").and_then(Value::as_str);

            if msg_role == Some(role::SYSTEM) || msg_role == Some(role::DEVELOPER) {
                if instructions.is_none() {
                    instructions = Some(extract_instructions_text(msg.get("content")));
                }
                continue;
            }

            if msg_role == Some(role::USER) || msg_role == Some(role::ASSISTANT) {
                let is_user = msg_role == Some(role::USER);
                if !is_user {
                    if let Some(reasoning_item) = build_reasoning_input_item(msg) {
                        input.push(reasoning_item);
                    }
                }

                let content_type = if is_user {
                    responses_item::INPUT_TEXT
                } else {
                    responses_item::OUTPUT_TEXT
                };
                let content: Vec<Value> = match msg.get("content") {
                    Some(Value::String(s)) => {
                        vec![json!({ "type": content_type, "text": s })]
                    }
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .map(|c| {
                            let ctype = c.get("type").and_then(Value::as_str);
                            if ctype == Some(openai_block::TEXT) {
                                let mut p = Map::new();
                                p.insert("type".into(), Value::String(content_type.into()));
                                if let Some(t) = c.get("text") {
                                    p.insert("text".into(), t.clone());
                                }
                                return Value::Object(p);
                            }
                            if ctype == Some(openai_block::IMAGE_URL) {
                                let url = match c.get("image_url") {
                                    Some(Value::String(s)) => Some(Value::String(s.clone())),
                                    Some(Value::Object(io)) => io.get("url").cloned(),
                                    _ => None,
                                };
                                let detail = c
                                    .get("image_url")
                                    .and_then(Value::as_object)
                                    .and_then(|io| io.get("detail"))
                                    .filter(|v| truthy(Some(v)))
                                    .cloned()
                                    .unwrap_or_else(|| Value::String("auto".into()));
                                let mut p = Map::new();
                                p.insert(
                                    "type".into(),
                                    Value::String(responses_item::INPUT_IMAGE.into()),
                                );
                                if let Some(u) = url {
                                    p.insert("image_url".into(), u);
                                }
                                p.insert("detail".into(), detail);
                                return Value::Object(p);
                            }
                            if ctype == Some(responses_item::INPUT_IMAGE) {
                                return c.clone();
                            }
                            let text_str = if let Some(v) =
                                c.get("text").filter(|v| truthy(Some(v)))
                            {
                                match v {
                                    Value::String(s) => s.clone(),
                                    other => js_stringify(other),
                                }
                            } else if let Some(v) = c.get("content").filter(|v| truthy(Some(v))) {
                                match v {
                                    Value::String(s) => s.clone(),
                                    other => js_stringify(other),
                                }
                            } else {
                                js_stringify(c)
                            };
                            json!({ "type": content_type, "text": text_str })
                        })
                        .collect(),
                    _ => Vec::new(),
                };

                if !content.is_empty() {
                    input.push(json!({
                        "type": responses_item::MESSAGE,
                        "role": msg_role.unwrap_or(""),
                        "content": content,
                    }));
                }
            }

            if msg_role == Some(role::ASSISTANT) {
                if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
                    for tc in tool_calls {
                        let name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        if name.is_empty() {
                            continue;
                        }
                        input.push(json!({
                            "type": responses_item::FUNCTION_CALL,
                            "call_id": clamp_responses_call_id(tc.get("id")),
                            "name": truncate_chars(name, MAX_TOOL_NAME_LEN),
                            "arguments": coerce_responses_arguments(
                                tc.get("function").and_then(|f| f.get("arguments")),
                            ),
                        }));
                    }
                }
            }

            if msg_role == Some(role::TOOL) {
                input.push(json!({
                    "type": responses_item::FUNCTION_CALL_OUTPUT,
                    "call_id": clamp_responses_call_id(msg.get("tool_call_id")),
                    "output": coerce_responses_output(msg.get("content")),
                }));
            }
        }
    }

    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    result.insert("input".into(), Value::Array(input));
    result.insert("stream".into(), Value::Bool(true));
    result.insert("store".into(), Value::Bool(false));
    result.insert(
        "instructions".into(),
        Value::String(instructions.unwrap_or_default()),
    );

    if let Some(Value::Array(tools)) = body_obj.get("tools") {
        let mapped: Vec<Value> = tools
            .iter()
            .filter_map(|tool| {
                if tool.get("type").and_then(Value::as_str) == Some(openai_block::FUNCTION) {
                    let func = tool.get("function");
                    let name = func
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if name.is_empty() {
                        return None;
                    }
                    let description = func
                        .and_then(|f| f.get("description"))
                        .filter(|v| truthy(Some(v)))
                        .map(js_string)
                        .unwrap_or_default();
                    let mut out = Map::new();
                    out.insert("type".into(), Value::String(openai_block::FUNCTION.into()));
                    out.insert(
                        "name".into(),
                        Value::String(truncate_chars(name, MAX_TOOL_NAME_LEN)),
                    );
                    out.insert("description".into(), Value::String(description));
                    out.insert(
                        "parameters".into(),
                        normalize_tool_parameters(func.and_then(|f| f.get("parameters"))),
                    );
                    if let Some(strict) = func.and_then(|f| f.get("strict")) {
                        out.insert("strict".into(), strict.clone());
                    }
                    return Some(Value::Object(out));
                }
                Some(tool.clone())
            })
            .collect();
        result.insert("tools".into(), Value::Array(mapped));
    }

    if let Some(v) = body_obj.get("temperature") {
        result.insert("temperature".into(), v.clone());
    }
    if let Some(v) = body_obj.get("max_output_tokens") {
        result.insert("max_output_tokens".into(), v.clone());
    } else if let Some(v) = body_obj.get("max_completion_tokens") {
        result.insert("max_output_tokens".into(), v.clone());
    } else if let Some(v) = body_obj.get("max_tokens") {
        result.insert("max_output_tokens".into(), v.clone());
    }
    if let Some(v) = body_obj.get("top_p") {
        result.insert("top_p".into(), v.clone());
    }
    if let Some(v) = body_obj.get("reasoning") {
        result.insert("reasoning".into(), v.clone());
    }
    if let Some(v) = body_obj.get("reasoning_effort") {
        result.insert(
            "reasoning".into(),
            json!({ "effort": v, "summary": "auto" }),
        );
    }
    if let Some(v) = body_obj.get("service_tier") {
        result.insert("service_tier".into(), v.clone());
    }
    if let Some(v) = body_obj.get("prompt_cache_key") {
        result.insert("prompt_cache_key".into(), v.clone());
    }

    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_tools_and_history_to_openai() {
        let mut ctx = RequestCtx::new(Some("openai"));
        let body = json!({
            "model": "gpt-5",
            "input": [
                {
                    "type": "additional_tools",
                    "role": "developer",
                    "tools": [{
                        "type": "custom",
                        "name": "exec",
                        "description": "Run JS.",
                        "format": { "type": "grammar", "syntax": "lark", "definition": "start: /.+/" }
                    }]
                },
                { "type": "custom_tool_call", "call_id": "call_1", "name": "exec", "input": "return 1;" },
                { "type": "custom_tool_call_output", "call_id": "call_1", "output": "1" },
                { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "next" }] }
            ]
        });
        let out = openai_responses_to_openai_request("gpt-5", body, true, &mut ctx).unwrap();
        assert_eq!(ctx.custom_tool_names, vec!["exec".to_string()]);
        assert_eq!(out["tools"][0]["function"]["name"], json!("exec"));
        assert_eq!(
            out["messages"][0]["tool_calls"][0]["function"]["arguments"],
            json!("{\"input\":\"return 1;\"}")
        );
        assert_eq!(out["messages"][1]["role"], json!("tool"));
        assert_eq!(out["messages"][1]["content"], json!("1"));
    }

    #[test]
    fn multiturn_reasoning_encrypted_roundtrip() {
        let mut ctx = RequestCtx::new(Some("grok-cli"));
        let orig = json!({
            "model": "grok-4.5",
            "messages": [
                { "role": "user", "content": "q1" },
                { "role": "assistant", "content": "a1", "reasoning_content": "r1", "encrypted_content": "ENC_1" },
                { "role": "user", "content": "q2" }
            ]
        });
        let resp = openai_to_openai_responses_request("grok-4.5", orig, true, &mut ctx).unwrap();
        assert_eq!(resp["store"], json!(false));
        assert_eq!(resp["input"][1]["type"], json!("reasoning"));
        assert_eq!(resp["input"][1]["encrypted_content"], json!("ENC_1"));

        let back = openai_responses_to_openai_request("grok-4.5", resp, true, &mut ctx).unwrap();
        assert_eq!(back["messages"][1]["reasoning_content"], json!("r1"));
        assert_eq!(back["messages"][1]["encrypted_content"], json!("ENC_1"));
    }
}

//! OpenAI / Claude → Kiro (AWS CodeWhisperer) request translator
//! (reference: `open-sse/translator/request/openai-to-kiro.js`,
//! `open-sse/translator/request/claude-to-kiro.js`,
//! `open-sse/translator/concerns/kiroConversation.js`).

use crate::translator::concerns::parse_data_uri;
use crate::translator::{RequestCtx, TranslateError};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};

fn extract_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| {
                if let Some(s) = p.as_str() {
                    Some(s.to_string())
                } else {
                    p.get("text").and_then(Value::as_str).map(str::to_string)
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn extract_images(content: Option<&Value>) -> Vec<Value> {
    let Some(Value::Array(arr)) = content else {
        return Vec::new();
    };
    let mut images = Vec::new();
    for part in arr {
        let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
        if ptype == "image_url" {
            let url = part
                .get("image_url")
                .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)));
            if let Some((mime, b64)) = url.and_then(parse_data_uri) {
                let fmt = mime.split('/').nth(1).unwrap_or("png");
                images.push(json!({
                    "format": fmt,
                    "source": { "bytes": b64 }
                }));
            }
        } else if ptype == "image" {
            if let Some(src) = part.get("source") {
                if let Some(b64) = src.get("data").and_then(Value::as_str) {
                    let mime = src
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    let fmt = mime.split('/').nth(1).unwrap_or("png");
                    images.push(json!({
                        "format": fmt,
                        "source": { "bytes": b64 }
                    }));
                }
            }
        }
    }
    images
}

/// Sanitize a tool name for AWS CodeWhisperer (`^[a-zA-Z0-9_-]{1,64}$`) and record reverse map.
fn sanitize_kiro_tool_name(raw: &str, name_map: &mut IndexMap<String, String>) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let final_name = if sanitized.is_empty() {
        "tool".to_string()
    } else {
        sanitized
    };
    if final_name != raw {
        name_map.insert(final_name.clone(), raw.to_string());
    }
    final_name
}

fn normalize_kiro_tool_specs(tools: &[Value]) -> (Vec<Value>, IndexMap<String, String>) {
    let mut specs = Vec::new();
    let mut reverse_map = IndexMap::new();
    for t in tools {
        let (raw_name, desc, schema) = if let Some(func) = t.get("function") {
            (
                func.get("name").and_then(Value::as_str).unwrap_or(""),
                func.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("Tool"),
                func.get("parameters")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            )
        } else {
            (
                t.get("name").and_then(Value::as_str).unwrap_or(""),
                t.get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("Tool"),
                t.get("input_schema")
                    .or_else(|| t.get("parameters"))
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
            )
        };
        if raw_name.is_empty() {
            continue;
        }
        let clean_name = sanitize_kiro_tool_name(raw_name, &mut reverse_map);
        let safe_desc: String = if desc.trim().is_empty() {
            clean_name.clone()
        } else {
            desc.chars().take(10_000).collect()
        };
        specs.push(json!({
            "toolSpecification": {
                "name": clean_name,
                "description": safe_desc,
                "inputSchema": { "json": schema }
            }
        }));
    }
    (specs, reverse_map)
}

/// Convert OpenAI request into AWS CodeWhisperer / Kiro `GenerateAssistantResponse` JSON payload.
pub fn openai_to_kiro_request(
    model: &str,
    body: Value,
    _stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let (tool_specs, reverse_map) = normalize_kiro_tool_specs(&tools);

    // Build forward lookup `original -> sanitized`
    let mut forward_map = IndexMap::new();
    for (sanitized, orig) in &reverse_map {
        forward_map.insert(orig.clone(), sanitized.clone());
    }

    let mut system_parts: Vec<String> = Vec::new();
    if let Some(sys) = body.get("system") {
        let t = extract_text(Some(sys));
        if !t.trim().is_empty() {
            system_parts.push(t);
        }
    }

    // Collect turns while converting OpenAI `role: "tool"` into CodeWhisperer `toolResults`
    let mut turns: Vec<Value> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();

    for msg in &messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let t = extract_text(msg.get("content"));
                if !t.trim().is_empty() {
                    system_parts.push(t);
                }
            }
            "tool" => {
                let tcid = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("call_0");
                let text = extract_text(msg.get("content"));
                let is_err = msg.get("is_error") == Some(&Value::Bool(true));
                pending_tool_results.push(json!({
                    "content": [{ "text": if text.is_empty() { "ok".to_string() } else { text } }],
                    "status": if is_err { "error" } else { "success" },
                    "toolUseId": tcid,
                }));
            }
            "assistant" => {
                if !pending_tool_results.is_empty() {
                    let trs = std::mem::take(&mut pending_tool_results);
                    turns.push(json!({
                        "userInputMessage": {
                            "content": "",
                            "modelId": model,
                            "origin": "AI_EDITOR",
                            "userInputMessageContext": { "toolResults": trs }
                        }
                    }));
                }
                let text = extract_text(msg.get("content"));
                let mut tool_uses = Vec::new();
                if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let func = tc.get("function").unwrap_or(tc);
                        let raw_name = func.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let name = forward_map
                            .get(raw_name)
                            .map(String::as_str)
                            .unwrap_or(raw_name);
                        let input = match func.get("arguments") {
                            Some(Value::String(s)) => {
                                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                            }
                            Some(Value::Object(m)) => Value::Object(m.clone()),
                            _ => json!({}),
                        };
                        tool_uses.push(json!({
                            "name": name,
                            "input": input,
                            "toolUseId": tc.get("id").and_then(Value::as_str).unwrap_or("call_0"),
                        }));
                    }
                }
                let mut am = Map::new();
                am.insert("content".into(), json!(text));
                if !tool_uses.is_empty() {
                    am.insert("toolUses".into(), Value::Array(tool_uses));
                }
                turns.push(json!({ "assistantResponseMessage": Value::Object(am) }));
            }
            _ => {
                let text = extract_text(msg.get("content"));
                let images = extract_images(msg.get("content"));
                let mut um = Map::new();
                um.insert("content".into(), json!(text));
                um.insert("modelId".into(), json!(model));
                um.insert("origin".into(), json!("AI_EDITOR"));
                if !images.is_empty() {
                    um.insert("images".into(), Value::Array(images));
                }
                if !pending_tool_results.is_empty() {
                    let trs = std::mem::take(&mut pending_tool_results);
                    um.insert(
                        "userInputMessageContext".into(),
                        json!({ "toolResults": trs }),
                    );
                }
                turns.push(json!({ "userInputMessage": Value::Object(um) }));
            }
        }
    }

    if !pending_tool_results.is_empty() {
        let trs = std::mem::take(&mut pending_tool_results);
        turns.push(json!({
            "userInputMessage": {
                "content": "",
                "modelId": model,
                "origin": "AI_EDITOR",
                "userInputMessageContext": { "toolResults": trs }
            }
        }));
    }

    // Ensure conversation ends with a `userInputMessage`
    let mut current_message = match turns.last() {
        Some(last) if last.get("userInputMessage").is_some() => turns.pop().unwrap_or_else(|| {
            json!({ "userInputMessage": { "content": "Continue", "modelId": model, "origin": "AI_EDITOR" } })
        }),
        _ => json!({
            "userInputMessage": {
                "content": "Continue",
                "modelId": model,
                "origin": "AI_EDITOR"
            }
        }),
    };

    // Fold system instructions into first user turn (CodeWhisperer rejects top-level `systemPrompt`)
    if !system_parts.is_empty() {
        let sys_prefix = system_parts.join("\n\n");
        let target = turns
            .iter_mut()
            .find(|t| t.get("userInputMessage").is_some())
            .unwrap_or(&mut current_message);
        if let Some(um) = target
            .get_mut("userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let existing = um
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let combined = if existing.is_empty() {
                sys_prefix
            } else {
                format!("{sys_prefix}\n\n{existing}")
            };
            um.insert("content".into(), json!(combined));
        }
    }

    // Attach tool specifications onto `currentMessage.userInputMessage.userInputMessageContext.tools`
    if !tool_specs.is_empty() {
        if let Some(um) = current_message
            .get_mut("userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let ctx_obj = um
                .entry("userInputMessageContext".to_string())
                .or_insert_with(|| json!({}));
            if let Some(m) = ctx_obj.as_object_mut() {
                m.insert("tools".into(), Value::Array(tool_specs));
            }
        }
    }

    let conversation_id = uuid::Uuid::new_v4().to_string();
    let mut payload = Map::new();
    payload.insert(
        "conversationState".into(),
        json!({
            "chatTriggerType": "MANUAL",
            "conversationId": conversation_id,
            "currentMessage": current_message,
            "history": turns,
        }),
    );

    if let Some(profile_arn) = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.psd_str("profileArn"))
        .filter(|s| !s.is_empty())
    {
        payload.insert("profileArn".into(), json!(profile_arn));
    }

    let mut inference = Map::new();
    inference.insert(
        "maxTokens".into(),
        json!(body
            .get("max_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(32_000)),
    );
    if let Some(t) = body.get("temperature") {
        inference.insert("temperature".into(), t.clone());
    }
    if let Some(tp) = body.get("top_p") {
        inference.insert("topP".into(), tp.clone());
    }
    payload.insert("inferenceConfig".into(), Value::Object(inference));

    if !reverse_map.is_empty() {
        ctx.tool_name_map = Some(reverse_map);
    }

    Ok(Value::Object(payload))
}

/// Direct `claude -> kiro` route pivoting cleanly through `claude_to_openai` + `openai_to_kiro`.
pub fn claude_to_kiro_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let openai = crate::translator::request::claude_to_openai::claude_to_openai_request(
        model, body, stream, ctx,
    )?;
    openai_to_kiro_request(model, openai, stream, ctx)
}

//! OpenAI → CommandCode (`/alpha/generate`) request translator
//! (reference: `open-sse/translator/request/openai-to-commandcode.js`).

use crate::translator::concerns::{encode_data_uri, parse_data_uri};
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

const COMMAND_CODE_MAX_TOKENS: i64 = 64_000;

/// Deterministic UUIDv4-shaped thread/session id derived from `_clientSessionId`
/// (`toCommandCodeSessionUuid` in `open-sse/shared/commandCodeHeaders.js`).
pub fn to_commandcode_session_uuid(session_id: Option<&str>) -> String {
    let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
        return uuid::Uuid::new_v4().to_string();
    };
    let h = hex::encode(Sha256::digest(sid.as_bytes()));
    let b16 = u8::from_str_radix(h.get(16..17).unwrap_or("0"), 16).unwrap_or(0);
    let variant = format!("{:x}", (b16 & 0x3) | 0x8);
    format!(
        "{}-{}-4{}-{}{}-{}",
        h.get(0..8).unwrap_or(""),
        h.get(8..12).unwrap_or(""),
        h.get(13..16).unwrap_or(""),
        variant,
        h.get(17..20).unwrap_or(""),
        h.get(20..32).unwrap_or("")
    )
}

fn commandcode_working_dir() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| ".".to_string())
}

fn commandcode_platform() -> &'static str {
    match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn flatten_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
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
        Some(other) => other.to_string(),
    }
}

fn to_native_image_block(part: &Value) -> Option<Value> {
    let ptype = part.get("type").and_then(Value::as_str)?;
    if ptype == "image_url" {
        let url = part
            .get("image_url")
            .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))?;
        let (mime, b64) = parse_data_uri(url)?;
        return Some(json!({
            "type": "image",
            "image": encode_data_uri(&mime, &b64),
            "mimeType": mime,
            "mediaType": mime,
        }));
    }
    if ptype == "image" {
        if let Some(img) = part
            .get("image")
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("data:"))
        {
            let mime = part
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| parse_data_uri(img).map(|(m, _)| m))
                .unwrap_or_else(|| "image/png".to_string());
            return Some(json!({
                "type": "image",
                "image": img,
                "mimeType": mime,
                "mediaType": mime,
            }));
        }
        if let Some(src) = part.get("source") {
            if src.get("type").and_then(Value::as_str) == Some("base64") {
                if let Some(data) = src.get("data").and_then(Value::as_str) {
                    let mime = src
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    return Some(json!({
                        "type": "image",
                        "image": encode_data_uri(mime, data),
                        "mimeType": mime,
                        "mediaType": mime,
                    }));
                }
            }
        }
    }
    None
}

fn to_content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        None | Some(Value::Null) => vec![json!({ "type": "text", "text": "" })],
        Some(Value::String(s)) => vec![json!({ "type": "text", "text": s })],
        Some(Value::Array(arr)) => {
            let mut blocks = Vec::new();
            for p in arr {
                if let Some(s) = p.as_str() {
                    blocks.push(json!({ "type": "text", "text": s }));
                } else if p.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        blocks.push(json!({ "type": "text", "text": t }));
                    }
                } else if let Some(img) = to_native_image_block(p) {
                    blocks.push(img);
                } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                    blocks.push(json!({ "type": "text", "text": t }));
                }
            }
            if blocks.is_empty() {
                blocks.push(json!({ "type": "text", "text": "" }));
            }
            blocks
        }
        Some(other) => vec![json!({ "type": "text", "text": other.to_string() })],
    }
}

fn parse_input_json(v: Option<&Value>) -> Value {
    match v {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                json!({})
            } else {
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(Value::Object(m)) => Value::Object(m),
                    Ok(other) => json!({ "value": other }),
                    Err(_) => json!({ "raw": s }),
                }
            }
        }
        Some(other) => other.clone(),
    }
}

/// Convert OpenAI chat request to CommandCode `/alpha/generate` payload (`openaiToCommandCodeRequest`).
pub fn openai_to_commandcode_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let raw_msgs = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut id_to_name: HashMap<String, String> = HashMap::new();
    for m in &raw_msgs {
        if m.get("role").and_then(Value::as_str) == Some("assistant") {
            if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .or_else(|| tc.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !id.is_empty() && !name.is_empty() {
                        id_to_name.insert(id.to_string(), name.to_string());
                    }
                }
            }
        }
    }

    let mut out_msgs = Vec::new();
    let mut system_parts = Vec::new();
    for m in &raw_msgs {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        match role {
            "system" | "developer" => {
                let t = flatten_text(m.get("content"));
                if !t.is_empty() {
                    system_parts.push(t);
                }
            }
            "tool" => {
                let value = flatten_text(m.get("content"));
                let is_err = m.get("is_error") == Some(&Value::Bool(true))
                    || m.get("status").and_then(Value::as_str) == Some("error");
                let tcid = m.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
                let tool_name = m
                    .get("name")
                    .and_then(Value::as_str)
                    .or_else(|| id_to_name.get(tcid).map(String::as_str))
                    .unwrap_or("unknown");
                out_msgs.push(json!({
                    "role": "tool",
                    "content": [{
                        "type": "tool-result",
                        "toolCallId": tcid,
                        "toolName": tool_name,
                        "output": { "type": if is_err { "error-text" } else { "text" }, "value": value }
                    }]
                }));
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if let Some(rc) = m
                    .get("reasoning_content")
                    .or_else(|| m.get("thought"))
                    .or_else(|| m.get("reasoning"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    blocks.push(json!({ "type": "reasoning", "text": rc }));
                }
                let text = flatten_text(m.get("content"));
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
                if let Some(tcs) = m.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let fn_obj = tc.get("function");
                        let name = fn_obj
                            .and_then(|f| f.get("name"))
                            .or_else(|| tc.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let input = parse_input_json(
                            fn_obj
                                .and_then(|f| f.get("arguments"))
                                .or_else(|| tc.get("input")),
                        );
                        blocks.push(json!({
                            "type": "tool-call",
                            "toolCallId": tc.get("id").and_then(Value::as_str).unwrap_or(""),
                            "toolName": name,
                            "input": input,
                        }));
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "" }));
                }
                out_msgs.push(json!({ "role": "assistant", "content": blocks }));
            }
            _ => {
                out_msgs.push(json!({
                    "role": "user",
                    "content": to_content_blocks(m.get("content")),
                }));
            }
        }
    }

    let mut params = Map::new();
    params.insert("model".into(), json!(model));
    params.insert("messages".into(), Value::Array(out_msgs));
    params.insert("stream".into(), json!(stream));
    params.insert(
        "max_tokens".into(),
        json!(body
            .get("max_tokens")
            .or_else(|| body.get("max_output_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(COMMAND_CODE_MAX_TOKENS)),
    );
    params.insert(
        "temperature".into(),
        json!(body
            .get("temperature")
            .and_then(Value::as_f64)
            .unwrap_or(0.3)),
    );
    if !system_parts.is_empty() {
        params.insert("system".into(), json!(system_parts.join("\n\n")));
    }
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let converted: Vec<Value> = tools
            .iter()
            .filter_map(|t| {
                if let Some(f) = t.get("function") {
                    Some(json!({
                        "name": f.get("name")?,
                        "description": f.get("description").cloned().unwrap_or(Value::Null),
                        "input_schema": f.get("parameters").cloned().unwrap_or_else(|| json!({ "type": "object" })),
                    }))
                } else if t.get("name").is_some() {
                    Some(json!({
                        "name": t.get("name")?,
                        "description": t.get("description").cloned().unwrap_or(Value::Null),
                        "input_schema": t.get("input_schema").or_else(|| t.get("parameters")).cloned().unwrap_or_else(|| json!({ "type": "object" })),
                    }))
                } else {
                    None
                }
            })
            .collect();
        if !converted.is_empty() {
            params.insert("tools".into(), Value::Array(converted));
        }
    }
    if let Some(tp) = body.get("top_p") {
        params.insert("top_p".into(), tp.clone());
    }
    if let Some(effort) = body
        .get("reasoning_effort")
        .or_else(|| body.get("output_config").and_then(|o| o.get("effort")))
        .or_else(|| body.get("reasoning").and_then(|r| r.get("effort")))
        .and_then(Value::as_str)
    {
        params.insert("reasoning_effort".into(), json!(effort));
    }

    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let thread_id = to_commandcode_session_uuid(
        ctx.credentials
            .as_deref()
            .and_then(|c| c.client_session_id.as_deref()),
    );
    Ok(json!({
        "threadId": thread_id,
        "memory": Value::Null,
        "taste": Value::Null,
        "skills": Value::Null,
        "permissionMode": "standard",
        "config": {
            "workingDir": commandcode_working_dir(),
            "date": today,
            "environment": commandcode_platform(),
            "structure": [],
            "isGitRepo": false,
            "currentBranch": "",
            "mainBranch": "",
            "gitStatus": "",
            "recentCommits": [],
        },
        "params": Value::Object(params),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Credentials;

    #[test]
    fn deterministic_session_uuid_and_cwd() {
        let u1 = to_commandcode_session_uuid(Some("sess-abc"));
        let u2 = to_commandcode_session_uuid(Some("sess-abc"));
        assert_eq!(u1, u2);
        assert_eq!(u1.len(), 36);
        assert_eq!(&u1[14..15], "4");

        let mut creds = Credentials {
            client_session_id: Some("sess-abc".into()),
            ..Default::default()
        };
        let mut ctx = RequestCtx::new(Some("commandcode"));
        ctx.credentials = Some(&mut creds);
        let out = openai_to_commandcode_request(
            "claude-sonnet-4-5",
            json!({"messages": [{"role": "user", "content": "hi"}]}),
            true,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(out["threadId"], u1);
        assert_ne!(out["config"]["workingDir"], "/workspace");
    }
}

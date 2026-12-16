//! Request translators openai -> gemini / gemini-cli / antigravity
//! (reference: `open-sse/translator/request/openai-to-gemini.js`).
//!
//! OWNER: translator agent "gemini".

use crate::registry::capabilities::is_gemini4_model;
use crate::translator::concerns::{extract_text_content, js_string, js_stringify, truthy};
use crate::translator::formats::gemini::{
    clean_json_schema_for_antigravity, convert_openai_content_to_parts, default_safety_settings,
    generate_project_id, generate_request_id, generate_session_id,
    get_gemini_thought_signature_sync, normalize_gemini_contents, try_parse_json,
    DEFAULT_THINKING_AG_SIGNATURE, DEFAULT_THINKING_GEMINI_CLI_SIGNATURE,
};
use crate::translator::formats::session::{derive_session_id, to_numeric_session_id};
use crate::translator::request::openai_to_claude::openai_to_claude_request_for_antigravity;
use crate::translator::schema::{claude_block, gemini_role, openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

/// Sanitize function names for Gemini API:
/// starts with `[a-zA-Z_]`, followed by `[a-zA-Z0-9_.:\-]`, max 64 chars.
pub fn sanitize_gemini_function_name(name: &str) -> String {
    if name.is_empty() {
        return "_unknown".to_string();
    }
    let mut sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let valid_start = sanitized
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_');
    if !valid_start {
        sanitized.insert(0, '_');
    }
    if sanitized.len() > 64 {
        sanitized.truncate(64);
    }
    sanitized
}

/// Rewrites duplicate `tool_call_id`s so every emitted `functionCall.id` is unique
/// across the whole conversation history (#4532).
struct ToolCallIdUniquifier {
    used: HashSet<String>,
}

impl ToolCallIdUniquifier {
    fn new() -> Self {
        Self {
            used: HashSet::new(),
        }
    }

    fn next(&mut self, id: &str) -> String {
        if id.is_empty() {
            return String::new();
        }
        if self.used.insert(id.to_string()) {
            return id.to_string();
        }
        let mut n: u64 = 2;
        let mut candidate = format!("{id}-{n}");
        while self.used.contains(&candidate) {
            candidate = format!("{id}-{n}");
            n += 1;
        }
        self.used.insert(candidate.clone());
        candidate
    }
}

struct EmittedToolCall {
    orig_id_key: Option<String>,
    orig_id_val: Option<Value>,
    emit_id: Option<Value>,
    name: Option<String>,
}

fn openai_to_gemini_base(
    model: &str,
    body: &Value,
    signature: &str,
    session_id: Option<&str>,
) -> Value {
    let mut gen_config = Map::new();
    let allow_sampling = !is_gemini4_model(model);
    if allow_sampling {
        if let Some(v) = body.get("temperature") {
            gen_config.insert("temperature".into(), v.clone());
        }
        if let Some(v) = body.get("top_p") {
            gen_config.insert("topP".into(), v.clone());
        }
        if let Some(v) = body.get("top_k") {
            gen_config.insert("topK".into(), v.clone());
        }
    }
    if let Some(v) = body.get("max_tokens") {
        gen_config.insert("maxOutputTokens".into(), v.clone());
    }

    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    result.insert("contents".into(), Value::Array(Vec::new()));
    result.insert("generationConfig".into(), Value::Object(gen_config));
    result.insert("safetySettings".into(), default_safety_settings());

    let mut contents: Vec<Value> = Vec::new();
    let mut tc_id_to_name: HashMap<String, String> = HashMap::new();
    let mut tool_responses: HashMap<String, Vec<Option<Value>>> = HashMap::new();
    let mut tool_response_cursor: HashMap<String, usize> = HashMap::new();

    if let Some(Value::Array(messages)) = body.get("messages") {
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
                if let Some(Value::Array(tcs)) = msg.get("tool_calls") {
                    for tc in tcs {
                        if tc.get("type").and_then(Value::as_str) == Some(openai_block::FUNCTION) {
                            let id = tc.get("id").filter(|v| truthy(Some(v))).map(js_string);
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .filter(|v| truthy(Some(v)))
                                .map(js_string);
                            if let (Some(id), Some(name)) = (id, name) {
                                tc_id_to_name.insert(id, name);
                            }
                        }
                    }
                }
            }
        }

        for msg in messages {
            if msg.get("role").and_then(Value::as_str) == Some(role::TOOL) {
                if let Some(id) = msg
                    .get("tool_call_id")
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                {
                    tool_responses
                        .entry(id)
                        .or_default()
                        .push(msg.get("content").cloned());
                }
            }
        }

        let mut uniquifier = ToolCallIdUniquifier::new();

        for (i, msg) in messages.iter().enumerate() {
            let msg_role = msg.get("role").and_then(Value::as_str);
            let content = msg.get("content");

            if msg_role == Some(role::SYSTEM) && messages.len() > 1 {
                let text = match content {
                    Some(Value::String(s)) => s.clone(),
                    other => extract_text_content(other, ""),
                };
                result.insert(
                    "systemInstruction".into(),
                    json!({
                        "role": gemini_role::USER,
                        "parts": [{ "text": text }]
                    }),
                );
            } else if msg_role == Some(role::USER)
                || (msg_role == Some(role::SYSTEM) && messages.len() == 1)
            {
                let parts = convert_openai_content_to_parts(content);
                if !parts.is_empty() {
                    contents.push(json!({ "role": gemini_role::USER, "parts": parts }));
                }
            } else if msg_role == Some(role::ASSISTANT) {
                let mut parts: Vec<Value> = Vec::new();

                if let Some(reasoning) = msg.get("reasoning_content").filter(|v| truthy(Some(v))) {
                    parts.push(json!({ "thought": true, "text": reasoning }));
                    parts.push(json!({ "thoughtSignature": signature, "text": "" }));
                }

                if truthy(content) {
                    let text = match content {
                        Some(Value::String(s)) => s.clone(),
                        other => extract_text_content(other, ""),
                    };
                    if !text.is_empty() {
                        parts.push(json!({ "text": text }));
                    }
                }

                if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
                    let mut tool_call_ids: Vec<EmittedToolCall> = Vec::new();
                    let mut first_function_call_seen = false;

                    for tc in tool_calls {
                        if tc.get("type").and_then(Value::as_str) != Some(openai_block::FUNCTION) {
                            continue;
                        }

                        let args_src = tc
                            .get("function")
                            .and_then(|f| f.get("arguments"))
                            .filter(|v| truthy(Some(v)));
                        let args = match args_src {
                            Some(v) => try_parse_json(v),
                            None => json!({}),
                        };

                        let orig_id_val = tc.get("id").cloned();
                        let orig_id_key = tc.get("id").filter(|v| truthy(Some(v))).map(js_string);

                        let cached_sig = orig_id_key.as_deref().and_then(|id| {
                            get_gemini_thought_signature_sync(id, session_id, Some(model))
                        });
                        let call_sig = cached_sig.or_else(|| {
                            if !first_function_call_seen {
                                Some(signature.to_string())
                            } else {
                                None
                            }
                        });
                        first_function_call_seen = true;

                        let emit_id = match orig_id_key.as_deref() {
                            Some(id) => Some(Value::String(uniquifier.next(id))),
                            None => orig_id_val.clone(),
                        };

                        let raw_fn_name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .filter(|v| truthy(Some(v)))
                            .map(js_string);
                        let sanitized_name =
                            sanitize_gemini_function_name(raw_fn_name.as_deref().unwrap_or(""));

                        let mut fc_obj = Map::new();
                        if let Some(ref eid) = emit_id {
                            fc_obj.insert("id".into(), eid.clone());
                        }
                        fc_obj.insert("name".into(), Value::String(sanitized_name));
                        fc_obj.insert("args".into(), args);

                        let mut part = Map::new();
                        part.insert("functionCall".into(), Value::Object(fc_obj));
                        if let Some(sig) = call_sig.filter(|s| !s.is_empty()) {
                            part.insert("thoughtSignature".into(), Value::String(sig));
                        }
                        parts.push(Value::Object(part));

                        tool_call_ids.push(EmittedToolCall {
                            orig_id_key,
                            orig_id_val,
                            emit_id,
                            name: raw_fn_name,
                        });
                    }

                    if !parts.is_empty() {
                        contents.push(json!({ "role": gemini_role::MODEL, "parts": parts }));
                    }

                    let is_intermediate = i + 1 < messages.len();
                    let has_actual_responses = tool_call_ids.iter().any(|tc| {
                        let Some(ref key) = tc.orig_id_key else {
                            return false;
                        };
                        let cursor = tool_response_cursor.get(key).copied().unwrap_or(0);
                        let len = tool_responses.get(key).map_or(0, Vec::len);
                        cursor < len
                    });

                    if has_actual_responses || is_intermediate {
                        let mut tool_parts: Vec<Value> = Vec::new();
                        for tc in tool_call_ids {
                            let resp: Option<Value> = if let Some(ref key) = tc.orig_id_key {
                                let cursor = tool_response_cursor.get(key).copied().unwrap_or(0);
                                if let Some(queue) = tool_responses.get(key) {
                                    if cursor < queue.len() {
                                        tool_response_cursor.insert(key.clone(), cursor + 1);
                                        queue[cursor].clone()
                                    } else {
                                        Some(Value::String(String::new()))
                                    }
                                } else {
                                    Some(Value::String(String::new()))
                                }
                            } else {
                                Some(Value::String(String::new()))
                            };

                            let mut resolved_name =
                                tc.name.filter(|s| !s.is_empty()).or_else(|| {
                                    tc.orig_id_key
                                        .as_deref()
                                        .and_then(|k| tc_id_to_name.get(k).cloned())
                                });
                            if resolved_name.is_none() {
                                let id_str = tc
                                    .orig_id_val
                                    .as_ref()
                                    .map(js_string)
                                    .unwrap_or_else(|| "undefined".to_string());
                                let id_parts: Vec<&str> = id_str.split('-').collect();
                                if id_parts.len() > 2 {
                                    resolved_name = Some(id_parts[..id_parts.len() - 2].join("-"));
                                } else {
                                    resolved_name = tc.orig_id_key.clone();
                                }
                            }

                            let parsed_resp = match resp {
                                None => Value::Object(Map::new()),
                                Some(ref r) => {
                                    let p = try_parse_json(r);
                                    if p.is_null() {
                                        json!({ "result": r })
                                    } else if !p.is_object() && !p.is_array() {
                                        json!({ "result": p })
                                    } else {
                                        p
                                    }
                                }
                            };

                            let mut fr = Map::new();
                            if let Some(eid) = tc.emit_id {
                                fr.insert("id".into(), eid);
                            }
                            fr.insert(
                                "name".into(),
                                Value::String(sanitize_gemini_function_name(
                                    resolved_name.as_deref().unwrap_or(""),
                                )),
                            );
                            fr.insert("response".into(), json!({ "result": parsed_resp }));
                            tool_parts.push(json!({ "functionResponse": fr }));
                        }
                        if !tool_parts.is_empty() {
                            contents
                                .push(json!({ "role": gemini_role::USER, "parts": tool_parts }));
                        }
                    }
                } else if !parts.is_empty() {
                    contents.push(json!({ "role": gemini_role::MODEL, "parts": parts }));
                }
            }
        }
    }

    // Convert tools
    if let Some(Value::Array(tools)) = body.get("tools") {
        if !tools.is_empty() {
            let mut function_declarations: Vec<Value> = Vec::new();
            for t in tools {
                if truthy(t.get("name")) && truthy(t.get("input_schema")) {
                    let raw_schema = t
                        .get("input_schema")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    let cleaned = clean_json_schema_for_antigravity(raw_schema);
                    let name = t.get("name").map(js_string).unwrap_or_default();
                    let desc = t
                        .get("description")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()));
                    function_declarations.push(json!({
                        "name": sanitize_gemini_function_name(&name),
                        "description": desc,
                        "parameters": cleaned
                    }));
                } else if t.get("type").and_then(Value::as_str) == Some(openai_block::FUNCTION)
                    && truthy(t.get("function"))
                {
                    let fn_obj = &t["function"];
                    let raw_schema = fn_obj
                        .get("parameters")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    let cleaned = clean_json_schema_for_antigravity(raw_schema);
                    let name = fn_obj
                        .get("name")
                        .filter(|v| truthy(Some(v)))
                        .map(js_string)
                        .unwrap_or_default();
                    let desc = fn_obj
                        .get("description")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()));
                    function_declarations.push(json!({
                        "name": sanitize_gemini_function_name(&name),
                        "description": desc,
                        "parameters": cleaned
                    }));
                }
            }

            if !function_declarations.is_empty() {
                result.insert(
                    "tools".into(),
                    json!([{ "functionDeclarations": function_declarations }]),
                );
            }
        }
    }

    result.insert(
        "contents".into(),
        Value::Array(normalize_gemini_contents(contents, Some(model))),
    );
    Value::Object(result)
}

/// OpenAI -> Gemini (standard API).
pub fn openai_to_gemini_request(
    model: &str,
    body: Value,
    _stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let session_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.client_session_id.as_deref());
    Ok(openai_to_gemini_base(
        model,
        &body,
        DEFAULT_THINKING_AG_SIGNATURE,
        session_id,
    ))
}

/// Unwrapped `openaiToGeminiCLIRequest(model, body, stream, credentials)`.
pub fn openai_to_gemini_cli_inner(model: &str, body: &Value, session_id: Option<&str>) -> Value {
    let mut gemini = openai_to_gemini_base(
        model,
        body,
        DEFAULT_THINKING_GEMINI_CLI_SIGNATURE,
        session_id,
    );
    if let Some(Value::Array(tools)) = gemini.get_mut("tools") {
        if let Some(Value::Array(decls)) = tools
            .first_mut()
            .and_then(|t| t.get_mut("functionDeclarations"))
        {
            for fn_decl in decls.iter_mut() {
                if let Some(params) = fn_decl.get_mut("parameters") {
                    if truthy(Some(params)) {
                        let taken = std::mem::replace(params, Value::Null);
                        *params = clean_json_schema_for_antigravity(taken);
                    }
                }
            }
        }
    }
    gemini
}

fn fallback_session_key<'a>(ctx: &'a RequestCtx<'_>) -> Option<&'a str> {
    ctx.credentials.as_deref().and_then(|c| {
        c.connection
            .as_ref()
            .and_then(|m| m.get("email"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(c.connection_id.as_deref().filter(|s| !s.is_empty()))
    })
}

fn wrap_in_cloud_code_envelope(
    model: &str,
    gemini_cli: Value,
    ctx: &RequestCtx<'_>,
    is_antigravity: bool,
) -> Value {
    let project_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.project_id.as_deref())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if is_antigravity {
                String::new()
            } else {
                generate_project_id()
            }
        });

    let session_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.client_session_id.as_deref())
        .and_then(to_numeric_session_id)
        .unwrap_or_else(|| {
            if is_antigravity {
                derive_session_id(fallback_session_key(ctx))
            } else {
                generate_session_id()
            }
        });

    let mut req = Map::new();
    req.insert("sessionId".into(), Value::String(session_id));
    if let Some(contents) = gemini_cli.get("contents") {
        req.insert("contents".into(), contents.clone());
    }
    if let Some(sys) = gemini_cli.get("systemInstruction") {
        req.insert("systemInstruction".into(), sys.clone());
    }
    if let Some(gc) = gemini_cli.get("generationConfig") {
        req.insert("generationConfig".into(), gc.clone());
    }
    if let Some(tools) = gemini_cli.get("tools") {
        req.insert("tools".into(), tools.clone());
    }
    if !is_antigravity {
        if let Some(safety) = gemini_cli.get("safetySettings") {
            req.insert("safetySettings".into(), safety.clone());
        }
    }
    if gemini_cli
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|t| !t.is_empty())
    {
        req.insert(
            "toolConfig".into(),
            json!({ "functionCallingConfig": { "mode": "VALIDATED" } }),
        );
    }

    let mut envelope = Map::new();
    envelope.insert("project".into(), Value::String(project_id));
    envelope.insert("model".into(), Value::String(model.to_string()));
    envelope.insert(
        "userAgent".into(),
        Value::String(if is_antigravity {
            "antigravity".to_string()
        } else {
            "gemini-cli".to_string()
        }),
    );
    envelope.insert("requestId".into(), Value::String(generate_request_id()));
    envelope.insert("request".into(), Value::Object(req));
    Value::Object(envelope)
}

/// OpenAI -> Gemini CLI (registered translator wraps in Cloud Code envelope).
pub fn openai_to_gemini_cli_request(
    model: &str,
    body: Value,
    _stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let gemini_cli = openai_to_gemini_cli_inner(model, &body, None);
    Ok(wrap_in_cloud_code_envelope(model, gemini_cli, ctx, false))
}

fn wrap_in_cloud_code_envelope_for_claude(
    model: &str,
    claude_request: Value,
    ctx: &RequestCtx<'_>,
    signature: &str,
) -> Value {
    let project_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.project_id.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string();

    let client_session_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.client_session_id.as_deref());
    let session_id = client_session_id
        .and_then(to_numeric_session_id)
        .unwrap_or_else(|| derive_session_id(fallback_session_key(ctx)));

    let temperature = claude_request
        .get("temperature")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!(1));
    let max_output_tokens = claude_request
        .get("max_tokens")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!(4096));

    let mut req = Map::new();
    req.insert("sessionId".into(), Value::String(session_id));
    req.insert("contents".into(), Value::Array(Vec::new()));
    req.insert(
        "generationConfig".into(),
        json!({
            "temperature": temperature,
            "maxOutputTokens": max_output_tokens
        }),
    );

    let mut tool_use_id_to_name: HashMap<String, String> = HashMap::new();
    if let Some(Value::Array(messages)) = claude_request.get("messages") {
        for msg in messages {
            if let Some(Value::Array(content)) = msg.get("content") {
                for block in content {
                    if block.get("type").and_then(Value::as_str) == Some(claude_block::TOOL_USE) {
                        let id = block.get("id").filter(|v| truthy(Some(v))).map(js_string);
                        let name = block.get("name").filter(|v| truthy(Some(v))).map(js_string);
                        if let (Some(id), Some(name)) = (id, name) {
                            tool_use_id_to_name.insert(id, name);
                        }
                    }
                }
            }
        }
    }

    let mut contents: Vec<Value> = Vec::new();
    if let Some(Value::Array(messages)) = claude_request.get("messages") {
        for msg in messages {
            let mut parts: Vec<Value> = Vec::new();

            match msg.get("content") {
                Some(Value::Array(blocks)) => {
                    let mut first_tool_use_seen = false;
                    for block in blocks {
                        let btype = block.get("type").and_then(Value::as_str);
                        if btype == Some(claude_block::TEXT) {
                            let mut p = Map::new();
                            if let Some(t) = block.get("text") {
                                p.insert("text".into(), t.clone());
                            }
                            parts.push(Value::Object(p));
                        } else if btype == Some(claude_block::TOOL_USE) {
                            let id_str = block.get("id").filter(|v| truthy(Some(v))).map(js_string);
                            let cached_sig = id_str.as_deref().and_then(|id| {
                                get_gemini_thought_signature_sync(
                                    id,
                                    client_session_id,
                                    Some(model),
                                )
                            });
                            let call_sig = cached_sig.or_else(|| {
                                if !first_tool_use_seen {
                                    Some(signature.to_string())
                                } else {
                                    None
                                }
                            });
                            first_tool_use_seen = true;

                            let name = block
                                .get("name")
                                .filter(|v| truthy(Some(v)))
                                .map(js_string)
                                .unwrap_or_default();
                            let args = block
                                .get("input")
                                .filter(|v| truthy(Some(v)))
                                .cloned()
                                .unwrap_or_else(|| json!({}));

                            let mut fc = Map::new();
                            if let Some(id_val) = block.get("id") {
                                fc.insert("id".into(), id_val.clone());
                            }
                            fc.insert(
                                "name".into(),
                                Value::String(sanitize_gemini_function_name(&name)),
                            );
                            fc.insert("args".into(), args);

                            let mut part = Map::new();
                            part.insert("functionCall".into(), Value::Object(fc));
                            if let Some(sig) = call_sig.filter(|s| !s.is_empty()) {
                                part.insert("thoughtSignature".into(), Value::String(sig));
                            }
                            parts.push(Value::Object(part));
                        } else if btype == Some(claude_block::TOOL_RESULT) {
                            let content_val: Option<Value> = match block.get("content") {
                                Some(Value::Array(items)) => {
                                    let joined = items
                                        .iter()
                                        .map(|c| {
                                            if c.get("type").and_then(Value::as_str)
                                                == Some(claude_block::TEXT)
                                            {
                                                c.get("text").map(js_string).unwrap_or_default()
                                            } else {
                                                js_stringify(c)
                                            }
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    Some(Value::String(joined))
                                }
                                other => other.cloned(),
                            };

                            let tuid_str = block
                                .get("tool_use_id")
                                .filter(|v| truthy(Some(v)))
                                .map(js_string);
                            let resolved_name = tuid_str
                                .as_deref()
                                .and_then(|id| tool_use_id_to_name.get(id))
                                .map(|n| sanitize_gemini_function_name(n))
                                .unwrap_or_else(|| "tool".to_string());

                            let response_obj = match content_val {
                                Some(ref c) => {
                                    let parsed = try_parse_json(c);
                                    let final_val = if truthy(Some(&parsed)) {
                                        parsed
                                    } else {
                                        c.clone()
                                    };
                                    json!({ "result": final_val })
                                }
                                None => Value::Object(Map::new()),
                            };

                            let mut fr = Map::new();
                            if let Some(tuid_val) = block.get("tool_use_id") {
                                fr.insert("id".into(), tuid_val.clone());
                            }
                            fr.insert("name".into(), Value::String(resolved_name));
                            fr.insert("response".into(), response_obj);
                            parts.push(json!({ "functionResponse": fr }));
                        }
                    }
                }
                Some(Value::String(s)) => {
                    parts.push(json!({ "text": s }));
                }
                _ => {}
            }

            if !parts.is_empty() {
                let g_role = if msg.get("role").and_then(Value::as_str) == Some(role::ASSISTANT) {
                    gemini_role::MODEL
                } else {
                    gemini_role::USER
                };
                contents.push(json!({ "role": g_role, "parts": parts }));
            }
        }
    }

    if let Some(Value::Array(tools)) = claude_request.get("tools") {
        let mut function_declarations: Vec<Value> = Vec::new();
        for tool in tools {
            if truthy(tool.get("name")) && truthy(tool.get("input_schema")) {
                let cleaned = clean_json_schema_for_antigravity(tool["input_schema"].clone());
                let name = tool.get("name").map(js_string).unwrap_or_default();
                let desc = tool
                    .get("description")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                function_declarations.push(json!({
                    "name": sanitize_gemini_function_name(&name),
                    "description": desc,
                    "parameters": cleaned
                }));
            }
        }
        if !function_declarations.is_empty() {
            req.insert(
                "tools".into(),
                json!([{ "functionDeclarations": function_declarations }]),
            );
            req.insert(
                "toolConfig".into(),
                json!({ "functionCallingConfig": { "mode": "VALIDATED" } }),
            );
        }
    }

    let mut system_parts: Vec<Value> = Vec::new();
    match claude_request.get("system") {
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if let Some(t) = block.get("text").filter(|v| truthy(Some(v))) {
                    system_parts.push(json!({ "text": t }));
                }
            }
        }
        Some(Value::String(s)) if !s.is_empty() => {
            system_parts.push(json!({ "text": s }));
        }
        _ => {}
    }
    if !system_parts.is_empty() {
        req.insert(
            "systemInstruction".into(),
            json!({ "role": gemini_role::USER, "parts": system_parts }),
        );
    }

    req.insert(
        "contents".into(),
        Value::Array(normalize_gemini_contents(contents, Some(model))),
    );

    let mut envelope = Map::new();
    envelope.insert("project".into(), Value::String(project_id));
    envelope.insert("model".into(), Value::String(model.to_string()));
    envelope.insert("userAgent".into(), Value::String("antigravity".to_string()));
    envelope.insert("requestId".into(), Value::String(generate_request_id()));
    envelope.insert("request".into(), Value::Object(req));
    Value::Object(envelope)
}

fn is_claude_model(model: &str) -> bool {
    model.to_lowercase().contains("claude")
}

/// OpenAI -> Antigravity (Sandbox Cloud Code with wrapper).
pub fn openai_to_antigravity_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    if is_claude_model(model) {
        let claude_request = openai_to_claude_request_for_antigravity(model, body, stream);
        return Ok(wrap_in_cloud_code_envelope_for_claude(
            model,
            claude_request,
            ctx,
            DEFAULT_THINKING_AG_SIGNATURE,
        ));
    }

    let gemini_cli = openai_to_gemini_cli_inner(model, &body, None);
    Ok(wrap_in_cloud_code_envelope(model, gemini_cli, ctx, true))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Credentials;

    #[test]
    fn sanitizes_function_names() {
        assert_eq!(sanitize_gemini_function_name(""), "_unknown");
        assert_eq!(sanitize_gemini_function_name("123bad/name"), "_123bad_name");
        assert_eq!(
            sanitize_gemini_function_name("mcp:tool.v1-beta"),
            "mcp:tool.v1-beta"
        );
        let long = "a".repeat(80);
        assert_eq!(sanitize_gemini_function_name(&long).len(), 64);
    }

    #[test]
    fn uniquifies_duplicate_tool_call_ids_and_preserves_order() {
        let body = json!({
            "messages": [
                { "role": "user", "content": "step 1" },
                {
                    "role": "assistant",
                    "tool_calls": [{ "id": "call_x", "type": "function", "function": { "name": "edit", "arguments": "{\"f\":\"a\"}" } }]
                },
                { "role": "tool", "tool_call_id": "call_x", "content": "FIRST" },
                { "role": "user", "content": "step 2" },
                {
                    "role": "assistant",
                    "tool_calls": [{ "id": "call_x", "type": "function", "function": { "name": "bash", "arguments": "{\"c\":\"ls\"}" } }]
                },
                { "role": "tool", "tool_call_id": "call_x", "content": "SECOND" }
            ]
        });
        let mut ctx = RequestCtx::new(Some("gemini"));
        let out = openai_to_gemini_request("gemini-2.5-flash", body, false, &mut ctx).unwrap();
        let contents = out["contents"].as_array().unwrap();
        assert_eq!(
            contents[1]["parts"][0]["functionCall"]["id"],
            json!("call_x")
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["id"],
            json!("call_x")
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["name"],
            json!("edit")
        );
        assert_eq!(
            contents[2]["parts"][0]["functionResponse"]["response"]["result"]["result"],
            json!("FIRST")
        );
        assert_eq!(
            contents[3]["parts"][0]["functionCall"]["id"],
            json!("call_x-2")
        );
        assert_eq!(
            contents[4]["parts"][0]["functionResponse"]["id"],
            json!("call_x-2")
        );
        assert_eq!(
            contents[4]["parts"][0]["functionResponse"]["name"],
            json!("bash")
        );
        assert_eq!(
            contents[4]["parts"][0]["functionResponse"]["response"]["result"]["result"],
            json!("SECOND")
        );
    }

    #[test]
    fn gemini4_drops_sampling_params() {
        let body = json!({
            "temperature": 0.7,
            "top_p": 0.9,
            "top_k": 40,
            "max_tokens": 500,
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let mut ctx = RequestCtx::new(Some("gemini"));
        let out = openai_to_gemini_request("gemini-4-hydrogen", body, true, &mut ctx).unwrap();
        assert!(out["generationConfig"].get("temperature").is_none());
        assert!(out["generationConfig"].get("topP").is_none());
        assert!(out["generationConfig"].get("topK").is_none());
        assert_eq!(out["generationConfig"]["maxOutputTokens"], json!(500));
    }

    #[test]
    fn gemini_cli_envelope_respects_project_id_and_safety_settings() {
        let body = json!({
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let mut creds = Credentials {
            project_id: Some("my-gcp-project".into()),
            client_session_id: Some("sess-1".into()),
            ..Credentials::default()
        };
        let mut ctx = RequestCtx::new(Some("gemini-cli"));
        ctx.credentials = Some(&mut creds);
        let out = openai_to_gemini_cli_request("gemini-2.5-pro", body, true, &mut ctx).unwrap();
        assert_eq!(out["project"], json!("my-gcp-project"));
        assert_eq!(out["userAgent"], json!("gemini-cli"));
        assert!(out["request"]["safetySettings"].is_array());
        assert!(out["request"]["sessionId"]
            .as_str()
            .unwrap()
            .starts_with('-'));
    }
}

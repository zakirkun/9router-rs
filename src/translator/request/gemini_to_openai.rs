//! Request translator (reference: `open-sse/translator/request/gemini-to-openai.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::{
    adjust_max_tokens, collapse_text_parts, encode_data_uri, js_string, js_stringify, truthy,
};
use crate::translator::schema::{gemini_role, openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use serde_json::{json, Map, Value};

fn extract_gemini_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(Value::Array(parts)) = content.get("parts") {
        return parts
            .iter()
            .map(|p| {
                p.get("text")
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                    .unwrap_or_default()
            })
            .collect::<String>();
    }
    String::new()
}

fn convert_gemini_content(content: &Value) -> Vec<Value> {
    let msg_role = if content.get("role").and_then(Value::as_str) == Some(gemini_role::USER) {
        role::USER
    } else {
        role::ASSISTANT
    };

    let Some(Value::Array(raw_parts)) = content.get("parts") else {
        return Vec::new();
    };

    let mut parts: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();

    for part in raw_parts {
        if let Some(text) = part.get("text") {
            parts.push(json!({ "type": openai_block::TEXT, "text": text }));
        }

        if let Some(inline) = part.get("inlineData").filter(|v| truthy(Some(v))) {
            let mime = inline
                .get("mimeType")
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            let data = inline
                .get("data")
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            parts.push(json!({
                "type": openai_block::IMAGE_URL,
                "image_url": {
                    "url": encode_data_uri(&mime, &data)
                }
            }));
        }

        if let Some(fc) = part.get("functionCall").filter(|v| truthy(Some(v))) {
            let name_val = fc.get("name");
            let name_str = name_val
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            let id = fc
                .get("id")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(format!("call_{name_str}")));
            let args = fc
                .get("args")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({}));

            let mut func = Map::new();
            if let Some(n) = name_val {
                func.insert("name".into(), n.clone());
            }
            func.insert("arguments".into(), Value::String(js_stringify(&args)));

            tool_calls.push(json!({
                "id": id,
                "type": openai_block::FUNCTION,
                "function": func
            }));
        }

        if let Some(fr) = part.get("functionResponse").filter(|v| truthy(Some(v))) {
            let name_str = fr
                .get("name")
                .map(js_string)
                .unwrap_or_else(|| "undefined".to_string());
            let id = fr
                .get("id")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(format!("call_{name_str}")));
            let resp_val = fr
                .get("response")
                .and_then(|r| r.get("result"))
                .filter(|v| truthy(Some(v)))
                .or_else(|| fr.get("response").filter(|v| truthy(Some(v))))
                .cloned()
                .unwrap_or_else(|| json!({}));
            tool_results.push(json!({
                "role": role::TOOL,
                "tool_call_id": id,
                "content": js_stringify(&resp_val)
            }));
        }
    }

    let message: Option<Value> = if !tool_calls.is_empty() {
        let mut msg = Map::new();
        msg.insert("role".into(), json!(role::ASSISTANT));
        if !parts.is_empty() {
            if parts.len() == 1 {
                if let Some(t) = parts[0].get("text") {
                    msg.insert("content".into(), t.clone());
                }
            } else {
                msg.insert("content".into(), Value::Array(parts));
            }
        }
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
        Some(Value::Object(msg))
    } else if !parts.is_empty() {
        Some(json!({
            "role": msg_role,
            "content": collapse_text_parts(parts, false)
        }))
    } else {
        None
    };

    if !tool_results.is_empty() {
        if let Some(m) = message {
            tool_results.push(m);
        }
        return tool_results;
    }

    message.into_iter().collect()
}

/// Convert Gemini / Gemini-CLI request to OpenAI format.
pub fn gemini_to_openai_request(
    model: &str,
    body: Value,
    stream: bool,
    _ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let mut messages: Vec<Value> = Vec::new();
    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    result.insert("messages".into(), Value::Array(Vec::new()));
    result.insert("stream".into(), Value::Bool(stream));

    if let Some(config) = body.get("generationConfig").filter(|v| truthy(Some(v))) {
        if let Some(max_out) = config.get("maxOutputTokens").filter(|v| truthy(Some(v))) {
            let mut temp = Map::new();
            temp.insert("max_tokens".into(), max_out.clone());
            if let Some(tools) = body.get("tools") {
                temp.insert("tools".into(), tools.clone());
            }
            result.insert(
                "max_tokens".into(),
                json!(adjust_max_tokens(&Value::Object(temp), None)),
            );
        }
        if let Some(t) = config.get("temperature") {
            result.insert("temperature".into(), t.clone());
        }
        if let Some(p) = config.get("topP") {
            result.insert("top_p".into(), p.clone());
        }
    }

    if let Some(si) = body.get("systemInstruction").filter(|v| truthy(Some(v))) {
        let system_text = extract_gemini_text(si);
        if !system_text.is_empty() {
            messages.push(json!({
                "role": role::SYSTEM,
                "content": system_text
            }));
        }
    }

    if let Some(Value::Array(contents)) = body.get("contents") {
        for content in contents {
            messages.extend(convert_gemini_content(content));
        }
    }

    result.insert("messages".into(), Value::Array(messages));

    if let Some(Value::Array(tools)) = body.get("tools") {
        let mut out_tools: Vec<Value> = Vec::new();
        for tool in tools {
            if let Some(Value::Array(decls)) = tool.get("functionDeclarations") {
                for func in decls {
                    let mut f = Map::new();
                    if let Some(n) = func.get("name") {
                        f.insert("name".into(), n.clone());
                    }
                    f.insert(
                        "description".into(),
                        func.get("description")
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| Value::String(String::new())),
                    );
                    f.insert(
                        "parameters".into(),
                        func.get("parameters")
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                    );
                    out_tools.push(json!({
                        "type": openai_block::FUNCTION,
                        "function": f
                    }));
                }
            }
        }
        result.insert("tools".into(), Value::Array(out_tools));
    }

    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_parallel_tool_results_and_colocated_text() {
        let mut ctx = RequestCtx::new(Some("openai"));
        let out = gemini_to_openai_request(
            "gpt-4o",
            json!({
                "contents": [{
                    "role": "model",
                    "parts": [
                        { "functionCall": { "id": "c2", "name": "next", "args": { "path": "a.txt" } } },
                        { "functionResponse": { "id": "c1", "name": "previous", "response": { "result": "done" } } },
                        { "text": "continuing" },
                        { "functionCall": { "name": "last", "args": {} } }
                    ]
                }]
            }),
            false,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            out["messages"],
            json!([
                { "role": "tool", "tool_call_id": "c1", "content": "\"done\"" },
                {
                    "role": "assistant",
                    "content": "continuing",
                    "tool_calls": [
                        { "id": "c2", "type": "function", "function": { "name": "next", "arguments": "{\"path\":\"a.txt\"}" } },
                        { "id": "call_last", "type": "function", "function": { "name": "last", "arguments": "{}" } }
                    ]
                }
            ])
        );
    }
}

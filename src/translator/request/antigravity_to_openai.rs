//! Request translator (reference: `open-sse/translator/request/antigravity-to-openai.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::thinking::budget_to_effort;
use crate::translator::concerns::{
    adjust_max_tokens, collapse_text_parts, encode_data_uri, js_string, js_stringify, truthy,
};
use crate::translator::schema::{gemini_role, openai_block, role};
use crate::translator::{RequestCtx, TranslateError};
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use base64::{alphabet, Engine};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

const ATOB_ENGINE: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true),
);

/// Standard Windows-1252 mapping for bytes `0x80..=0x9F` (WHATWG Encoding Standard).
const CP1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

/// WHATWG `atob()` decoding.
fn decode_atob(input: &str) -> Result<Vec<u8>, ()> {
    let cleaned: String = input
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' '))
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let bytes = cleaned.as_bytes();
    let pad_count = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad_count > 2 {
        return Err(());
    }
    if pad_count > 0 && bytes.len() % 4 != 0 {
        return Err(());
    }
    let unpadded = &bytes[..bytes.len() - pad_count];
    if unpadded.len() % 4 == 1 {
        return Err(());
    }
    if !unpadded
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
    {
        return Err(());
    }
    ATOB_ENGINE.decode(unpadded).map_err(|_| ())
}

/// WHATWG `new TextDecoder(charset, { fatal: true }).decode(bytes)`.
fn decode_text_fatal(bytes: &[u8], charset: &str) -> Result<String, ()> {
    let label = charset.trim().to_ascii_lowercase();
    match label.as_str() {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8"
        | "x-unicode20utf8" => {
            let s = std::str::from_utf8(bytes).map_err(|_| ())?;
            Ok(s.strip_prefix('\u{FEFF}').unwrap_or(s).to_string())
        }
        "windows-1252" | "cp1252" | "x-cp1252" | "iso-8859-1" | "iso_8859-1"
        | "iso_8859-1:1987" | "iso-ir-100" | "iso8859-1" | "iso88591" | "l1" | "latin1"
        | "ascii" | "us-ascii" | "ansi_x3.4-1968" | "csisolatin1" => {
            let mut out = String::with_capacity(bytes.len());
            for &b in bytes {
                if (0x80..=0x9F).contains(&b) {
                    out.push(CP1252_80_9F[(b - 0x80) as usize]);
                } else {
                    out.push(char::from(b));
                }
            }
            Ok(out)
        }
        "utf-16le" | "utf-16" | "ucs-2" | "unicode" | "csunicode" | "iso-10646-ucs-2"
        | "unicodefeff" => {
            if bytes.len() % 2 != 0 {
                return Err(());
            }
            let units = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
            let s: String = char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| ())?;
            Ok(s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_string())
        }
        "utf-16be" | "unicodefffe" => {
            if bytes.len() % 2 != 0 {
                return Err(());
            }
            let units = bytes
                .chunks_exact(2)
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]));
            let s: String = char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| ())?;
            Ok(s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_string())
        }
        _ => Err(()),
    }
}

fn extract_charset(mime_type: &str) -> &str {
    static CHARSET_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?i);\s*charset\s*=\s*"?([^";\s]+)"#).ok());
    CHARSET_RE
        .as_ref()
        .and_then(|re| re.captures(mime_type))
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str())
        .unwrap_or("utf-8")
}

/// Recursively convert Antigravity schema types (`OBJECT`, `STRING`, ...) to lowercase
/// and strip `enumDescriptions`.
fn normalize_schema_types(schema: &Value) -> Value {
    let Some(obj) = schema.as_object() else {
        return schema.clone();
    };
    let mut result = obj.clone();

    if let Some(t) = result.get("type").and_then(Value::as_str) {
        result.insert("type".into(), Value::String(t.to_lowercase()));
    }

    result.shift_remove("enumDescriptions");

    if let Some(Value::Object(props)) = result.get("properties") {
        let mut normalized = Map::with_capacity(props.len());
        for (k, v) in props {
            normalized.insert(k.clone(), normalize_schema_types(v));
        }
        result.insert("properties".into(), Value::Object(normalized));
    }

    if let Some(items) = result.get("items").filter(|v| truthy(Some(v))).cloned() {
        result.insert("items".into(), normalize_schema_types(&items));
    }

    Value::Object(result)
}

fn extract_text(instruction: &Value) -> String {
    if let Some(s) = instruction.as_str() {
        return s.to_string();
    }
    if let Some(Value::Array(parts)) = instruction.get("parts") {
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

fn convert_content(content: &Value) -> Result<Vec<Value>, TranslateError> {
    let msg_role_val = match content.get("role").and_then(Value::as_str) {
        Some(gemini_role::MODEL) => Value::String(role::ASSISTANT.to_string()),
        Some(gemini_role::USER) => Value::String(role::USER.to_string()),
        _ => content.get("role").cloned().unwrap_or(Value::Null),
    };

    let Some(Value::Array(parts)) = content.get("parts") else {
        return Ok(Vec::new());
    };

    let mut text_parts: Vec<Value> = Vec::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut tool_results: Vec<Value> = Vec::new();
    let mut reasoning_content = String::new();

    for part in parts {
        // Thinking content (thought: true)
        if part.get("thought") == Some(&Value::Bool(true)) && truthy(part.get("text")) {
            if let Some(t) = part.get("text") {
                reasoning_content.push_str(&js_string(t));
            }
            continue;
        }

        // Text with thoughtSignature = regular text after thinking
        if truthy(part.get("thoughtSignature")) && part.get("text").is_some() {
            if let Some(t) = part.get("text").filter(|v| truthy(Some(v))) {
                text_parts.push(json!({ "type": openai_block::TEXT, "text": t }));
            }
            continue;
        }

        // Regular text
        if let Some(t) = part.get("text") {
            if t.as_str() != Some("") {
                text_parts.push(json!({ "type": openai_block::TEXT, "text": t }));
            }
        }

        // Inline data (text or images)
        if let Some(inline) = part.get("inlineData").filter(|v| truthy(Some(v))) {
            let mime_type_raw = inline.get("mimeType").and_then(Value::as_str);
            let mime = mime_type_raw
                .map(|m| {
                    m.split(';')
                        .next()
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase()
                })
                .unwrap_or_default();
            let is_text = mime.starts_with("text/")
                || mime == "application/json"
                || mime.ends_with("+json")
                || mime == "application/xml"
                || mime.ends_with("+xml")
                || mime == "application/yaml"
                || mime == "application/x-yaml";

            let Some(data) = inline.get("data").and_then(Value::as_str) else {
                return Err(TranslateError::InlineData(
                    "Invalid inline data payload".to_string(),
                ));
            };

            if mime.starts_with("image/") {
                text_parts.push(json!({
                    "type": openai_block::IMAGE_URL,
                    "image_url": { "url": encode_data_uri(&mime, data) }
                }));
            } else if is_text {
                let charset = mime_type_raw.map(extract_charset).unwrap_or("utf-8");
                let bytes = decode_atob(data).map_err(|()| {
                    TranslateError::InlineData("Invalid inline text data or charset".to_string())
                })?;
                let decoded = decode_text_fatal(&bytes, charset).map_err(|()| {
                    TranslateError::InlineData("Invalid inline text data or charset".to_string())
                })?;
                text_parts.push(json!({ "type": openai_block::TEXT, "text": decoded }));
            } else {
                return Err(TranslateError::InlineData(
                    "Unsupported inline data media type".to_string(),
                ));
            }
        }

        // Function call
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

        // Function response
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

    if !tool_results.is_empty() {
        if !tool_calls.is_empty() || !text_parts.is_empty() || !reasoning_content.is_empty() {
            let mut assistant_msg = Map::new();
            assistant_msg.insert("role".into(), json!(role::ASSISTANT));
            if !text_parts.is_empty() {
                assistant_msg.insert("content".into(), collapse_text_parts(text_parts, false));
            }
            if !reasoning_content.is_empty() {
                assistant_msg.insert("reasoning_content".into(), Value::String(reasoning_content));
            }
            if !tool_calls.is_empty() {
                assistant_msg.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            tool_results.push(Value::Object(assistant_msg));
        }
        return Ok(tool_results);
    }

    if !tool_calls.is_empty() {
        let mut msg = Map::new();
        msg.insert("role".into(), json!(role::ASSISTANT));
        if !text_parts.is_empty() {
            msg.insert("content".into(), collapse_text_parts(text_parts, false));
        }
        if !reasoning_content.is_empty() {
            msg.insert("reasoning_content".into(), Value::String(reasoning_content));
        }
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
        return Ok(vec![Value::Object(msg)]);
    }

    if !text_parts.is_empty() || !reasoning_content.is_empty() {
        let mut msg = Map::new();
        if !msg_role_val.is_null() {
            msg.insert("role".into(), msg_role_val);
        }
        if !text_parts.is_empty() {
            msg.insert("content".into(), collapse_text_parts(text_parts, false));
        }
        if !reasoning_content.is_empty() {
            msg.insert("reasoning_content".into(), Value::String(reasoning_content));
        }
        return Ok(vec![Value::Object(msg)]);
    }

    Ok(Vec::new())
}

/// Convert Antigravity request envelope to OpenAI format.
pub fn antigravity_to_openai_request(
    model: &str,
    body: Value,
    stream: bool,
    _ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let req = body
        .get("request")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&body);

    let mut messages: Vec<Value> = Vec::new();
    let mut result = Map::new();
    result.insert("model".into(), Value::String(model.to_string()));
    result.insert("messages".into(), Value::Array(Vec::new()));
    result.insert("stream".into(), Value::Bool(stream));

    if let Some(config) = req.get("generationConfig").filter(|v| truthy(Some(v))) {
        if let Some(max_out) = config.get("maxOutputTokens").filter(|v| truthy(Some(v))) {
            let mut temp = Map::new();
            temp.insert("max_tokens".into(), max_out.clone());
            if let Some(tools) = req.get("tools") {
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
        if let Some(k) = config.get("topK") {
            result.insert("top_k".into(), k.clone());
        }

        if let Some(tc) = config.get("thinkingConfig").filter(|v| truthy(Some(v))) {
            let budget = tc
                .get("thinkingBudget")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
                .unwrap_or(0);
            if let Some(effort) = budget_to_effort(budget) {
                result.insert("reasoning_effort".into(), Value::String(effort.to_string()));
            }
        }
    }

    if let Some(si) = req.get("systemInstruction").filter(|v| truthy(Some(v))) {
        let system_text = extract_text(si);
        if !system_text.is_empty() {
            messages.push(json!({ "role": role::SYSTEM, "content": system_text }));
        }
    }

    if let Some(Value::Array(contents)) = req.get("contents") {
        for content in contents {
            messages.extend(convert_content(content)?);
        }
    }

    result.insert("messages".into(), Value::Array(messages));

    if let Some(Value::Array(tools)) = req.get("tools") {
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
                    let params = func
                        .get("parameters")
                        .filter(|v| truthy(Some(v)))
                        .map(normalize_schema_types)
                        .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
                    f.insert("parameters".into(), params);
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
    fn decodes_inline_markdown_and_rejects_bad_inline_data() {
        let mut ctx = RequestCtx::new(Some("openai"));
        let md_b64 = base64::engine::general_purpose::STANDARD.encode("# Hướng dẫn".as_bytes());
        let ok = antigravity_to_openai_request(
            "gpt-4o",
            json!({
                "userAgent": "antigravity",
                "request": {
                    "contents": [{
                        "role": "user",
                        "parts": [
                            { "text": "Read:" },
                            { "inlineData": { "mimeType": "text/markdown", "data": md_b64 } }
                        ]
                    }]
                }
            }),
            true,
            &mut ctx,
        )
        .unwrap();
        assert_eq!(
            ok["messages"][0]["content"],
            json!([
                { "type": "text", "text": "Read:" },
                { "type": "text", "text": "# Hướng dẫn" }
            ])
        );

        let err_mime = antigravity_to_openai_request(
            "gpt-4o",
            json!({
                "request": {
                    "contents": [{
                        "role": "user",
                        "parts": [{ "inlineData": { "mimeType": "application/octet-stream", "data": "AAEC" } }]
                    }]
                }
            }),
            true,
            &mut ctx,
        )
        .unwrap_err();
        assert_eq!(err_mime.to_string(), "Unsupported inline data media type");

        let err_b64 = antigravity_to_openai_request(
            "gpt-4o",
            json!({
                "request": {
                    "contents": [{
                        "role": "user",
                        "parts": [{ "inlineData": { "mimeType": "text/plain", "data": "not base64!" } }]
                    }]
                }
            }),
            true,
            &mut ctx,
        )
        .unwrap_err();
        assert_eq!(err_b64.to_string(), "Invalid inline text data or charset");

        let err_payload = antigravity_to_openai_request(
            "gpt-4o",
            json!({
                "request": {
                    "contents": [{
                        "role": "user",
                        "parts": [{ "inlineData": { "mimeType": "text/plain", "data": 123 } }]
                    }]
                }
            }),
            true,
            &mut ctx,
        )
        .unwrap_err();
        assert_eq!(err_payload.to_string(), "Invalid inline data payload");
    }

    #[test]
    fn normalizes_uppercase_schema_types_and_strips_enum_descriptions() {
        let mut ctx = RequestCtx::new(Some("openai"));
        let out = antigravity_to_openai_request(
            "gpt-4o",
            json!({
                "request": {
                    "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }],
                    "tools": [{
                        "functionDeclarations": [{
                            "name": "search",
                            "description": "find",
                            "parameters": {
                                "type": "OBJECT",
                                "properties": {
                                    "mode": {
                                        "type": "STRING",
                                        "enum": ["fast", "deep"],
                                        "enumDescriptions": ["quick", "thorough"]
                                    },
                                    "tags": {
                                        "type": "ARRAY",
                                        "items": { "type": "STRING" }
                                    }
                                }
                            }
                        }]
                    }]
                }
            }),
            false,
            &mut ctx,
        )
        .unwrap();
        let params = &out["tools"][0]["function"]["parameters"];
        assert_eq!(params["type"], json!("object"));
        assert_eq!(params["properties"]["mode"]["type"], json!("string"));
        assert!(params["properties"]["mode"]
            .get("enumDescriptions")
            .is_none());
        assert_eq!(
            params["properties"]["tags"]["items"]["type"],
            json!("string")
        );
    }
}

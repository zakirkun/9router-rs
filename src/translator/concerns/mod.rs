//! Small cross-translator helpers (reference: `open-sse/translator/concerns/*`).
//!
//! Larger concerns (thinking, tool-call repair, capabilities...) live in their
//! own submodules. Helpers here are ports of tiny pure JS functions.

pub mod claude_message;
pub mod client;
pub mod codex_schema;
pub mod finish_reason;
pub mod modality;
pub mod params;
pub mod prefetch;
pub mod reasoning;
pub mod thinking;
pub mod tool_call;
pub mod usage;
pub mod web_tools;

use crate::translator::schema::{openai_block, DEFAULT_MAX_TOKENS, DEFAULT_MIN_TOKENS};
use serde_json::{json, Map, Value};

/// JS truthiness of a JSON value (`!!value`).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `safeParseJSON(str, fallback)`: non-strings pass through unchanged.
pub fn safe_parse_json(value: &Value, fallback: Value) -> Value {
    match value {
        Value::String(s) => serde_json::from_str(s).unwrap_or(fallback),
        other => other.clone(),
    }
}

/// `stripAnthropicBillingHeader`: drop a leading `x-anthropic-billing-header:` line.
pub fn strip_anthropic_billing_header(text: &str) -> String {
    let lower = text.get(..27).map(str::to_ascii_lowercase);
    if lower.as_deref() == Some("x-anthropic-billing-header:") {
        match text.find('\n') {
            Some(idx) => text[idx + 1..].to_string(),
            None => String::new(),
        }
    } else {
        text.to_string()
    }
}

/// `collapseTextParts`: a lone text part becomes a plain string.
pub fn collapse_text_parts(parts: Vec<Value>, preserve_cache_control: bool) -> Value {
    if parts.len() == 1 && parts[0].get("type").and_then(Value::as_str) == Some(openai_block::TEXT)
    {
        let has_cache = truthy(parts[0].get("cache_control"));
        if !(preserve_cache_control && has_cache) {
            return parts[0].get("text").cloned().unwrap_or(Value::Null);
        }
    }
    Value::Array(parts)
}

/// `buildChunk({id, created, model}, delta, finishReason)`.
pub fn build_chunk(
    id: &Value,
    created: &Value,
    model: &Value,
    delta: Value,
    finish_reason: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{ "index": 0, "delta": delta, "finish_reason": finish_reason }],
    })
}

/// `extractTextContent(content, separator)` (formats/gemini.js).
pub fn extract_text_content(content: Option<&Value>, separator: &str) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some(openai_block::TEXT))
            .map(|c| match c.get("text") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Null) | None => String::new(),
                Some(other) => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(separator),
        _ => String::new(),
    }
}

/// `encodeDataUri(mime, base64)`.
pub fn encode_data_uri(mime_type: &str, base64: &str) -> String {
    format!("data:{mime_type};base64,{base64}")
}

/// `parseDataUri(url)` → `(mimeType, base64)`.
pub fn parse_data_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let semi = rest.find(';')?;
    let mime = &rest[..semi];
    if mime.is_empty() {
        return None;
    }
    let after = &rest[semi..];
    let b64 = after.strip_prefix(";base64,")?;
    if b64.is_empty() {
        return None;
    }
    Some((mime.to_string(), b64.to_string()))
}

/// `adjustMaxTokens(body, ceiling)`.
pub fn adjust_max_tokens(body: &Value, ceiling: Option<i64>) -> i64 {
    let ceiling = ceiling.unwrap_or(DEFAULT_MAX_TOKENS);
    let mut max_tokens = body
        .get("max_tokens")
        .and_then(Value::as_f64)
        .filter(|v| *v != 0.0)
        .map(|v| v as i64)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    if let Some(Value::Array(tools)) = body.get("tools") {
        if !tools.is_empty() && max_tokens < DEFAULT_MIN_TOKENS {
            max_tokens = DEFAULT_MIN_TOKENS;
        }
    }
    if let Some(budget) = body
        .get("thinking")
        .and_then(|t| t.get("budget_tokens"))
        .and_then(Value::as_f64)
        .filter(|b| *b != 0.0)
    {
        let budget = budget as i64;
        if max_tokens <= budget {
            max_tokens = budget + 1024;
        }
    }
    if max_tokens > ceiling {
        max_tokens = ceiling;
    }
    max_tokens
}

/// JS `String(value)` for JSON values (objects become `[object Object]`).
pub fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_string(n),
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| match x {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".into(),
    }
}

/// JS number → string (integers without a trailing `.0`).
pub fn js_number_string(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        return i.to_string();
    }
    if let Some(u) = n.as_u64() {
        return u.to_string();
    }
    match n.as_f64() {
        Some(f) if f.fract() == 0.0 && f.abs() < 1e21 => format!("{}", f as i64),
        Some(f) => f.to_string(),
        None => n.to_string(),
    }
}

/// `JSON.stringify(value)` (compact, insertion order preserved).
pub fn js_stringify(v: &Value) -> String {
    serde_json::to_string(v).unwrap_or_else(|_| "null".into())
}

/// Read `map[key]` as an object map, if it is one.
pub fn as_obj<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Map<String, Value>> {
    map.get(key).and_then(Value::as_object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_uri_roundtrip() {
        let uri = encode_data_uri("image/png", "AAAA");
        assert_eq!(
            parse_data_uri(&uri),
            Some(("image/png".into(), "AAAA".into()))
        );
        assert_eq!(parse_data_uri("https://x"), None);
    }

    #[test]
    fn billing_header() {
        assert_eq!(
            strip_anthropic_billing_header("x-anthropic-billing-header: a\nrest"),
            "rest"
        );
        assert_eq!(strip_anthropic_billing_header("hello"), "hello");
    }

    #[test]
    fn max_tokens() {
        assert_eq!(adjust_max_tokens(&json!({}), None), 64000);
        assert_eq!(
            adjust_max_tokens(&json!({"max_tokens": 100, "tools": [1]}), None),
            32000
        );
        assert_eq!(
            adjust_max_tokens(
                &json!({"max_tokens": 100, "thinking": {"budget_tokens": 200}}),
                None
            ),
            1224
        );
        assert_eq!(
            adjust_max_tokens(&json!({"max_tokens": 900000}), Some(1000)),
            1000
        );
    }

    #[test]
    fn text_content() {
        let v = json!([{"type":"text","text":"a"},{"type":"image_url"},{"type":"text","text":"b"}]);
        assert_eq!(extract_text_content(Some(&v), ""), "ab");
        assert_eq!(extract_text_content(Some(&json!("s")), ""), "s");
        assert_eq!(extract_text_content(None, ""), "");
    }
}

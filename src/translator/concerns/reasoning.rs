//! Reasoning-text helpers (reference: `concerns/reasoning.js`).

use crate::translator::concerns::extract_text_content;
use crate::translator::schema::role;
use serde_json::{json, Value};

/// `reasoningDelta(text, withRole)`.
pub fn reasoning_delta(text: &str, with_role: bool) -> Value {
    if with_role {
        json!({ "role": role::ASSISTANT, "reasoning_content": text })
    } else {
        json!({ "reasoning_content": text })
    }
}

/// `extractReasoningText(delta)`: reasoning_content | reasoning | reasoning_details[] | mistral thinking parts.
pub fn extract_reasoning_text(delta: &Value) -> String {
    let Some(obj) = delta.as_object() else {
        return String::new();
    };
    if let Some(Value::String(s)) = obj.get("reasoning_content") {
        if !s.is_empty() {
            return s.clone();
        }
    }
    if let Some(Value::String(s)) = obj.get("reasoning") {
        if !s.is_empty() {
            return s.clone();
        }
    }
    if let Some(Value::Array(details)) = obj.get("reasoning_details") {
        return details
            .iter()
            .map(|d| match d {
                Value::String(s) => s.clone(),
                other => {
                    let text = other
                        .get("text")
                        .filter(|v| crate::translator::concerns::truthy(Some(v)));
                    let content = other
                        .get("content")
                        .filter(|v| crate::translator::concerns::truthy(Some(v)));
                    match text.or(content) {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => crate::translator::concerns::js_string(v),
                        None => String::new(),
                    }
                }
            })
            .collect();
    }
    if let Some(Value::Array(parts)) = obj.get("content") {
        return parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("thinking"))
            .map(|p| extract_text_content(p.get("thinking"), ""))
            .collect();
    }
    String::new()
}

/// `liftReasoningAliases(delta)`: add `reasoning_content` when only aliases are present.
pub fn lift_reasoning_aliases(delta: &Value) -> Option<Value> {
    let obj = delta.as_object()?;
    if let Some(Value::String(s)) = obj.get("reasoning_content") {
        if !s.is_empty() {
            return None;
        }
    }
    let text = extract_reasoning_text(delta);
    if text.is_empty() {
        return None;
    }
    let mut out = obj.clone();
    out.insert("reasoning_content".into(), Value::String(text));
    Some(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts() {
        assert_eq!(
            extract_reasoning_text(&json!({"reasoning_content":"a"})),
            "a"
        );
        assert_eq!(extract_reasoning_text(&json!({"reasoning":"b"})), "b");
        assert_eq!(
            extract_reasoning_text(&json!({"reasoning_details":[{"text":"c"},"d"]})),
            "cd"
        );
        assert_eq!(
            extract_reasoning_text(
                &json!({"content":[{"type":"thinking","thinking":[{"type":"text","text":"e"}]}]})
            ),
            "e"
        );
        assert!(lift_reasoning_aliases(&json!({"reasoning":"x"})).is_some());
        assert!(lift_reasoning_aliases(&json!({"content":"x"})).is_none());
    }
}

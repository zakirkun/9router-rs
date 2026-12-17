//! Sanitize JSON Schema constructs rejected by Codex / OpenAI Responses validators
//! (reference: `open-sse/utils/codexToolSchema.js`).

use serde_json::Value;

fn has_unsupported_regex(pattern: &str) -> bool {
    pattern.contains("\\p{")
        || pattern.contains("\\P{")
        || pattern.contains("(?=")
        || pattern.contains("(?!")
        || pattern.contains("(?<=")
        || pattern.contains("(?<!")
}

/// Recursively strip unsupported JSON Schema keywords (`uniqueItems`, Unicode property
/// escape / lookaround `pattern`s) from tool parameter schemas.
pub fn clean_codex_schema(val: &mut Value) {
    match val {
        Value::Object(map) => {
            map.remove("uniqueItems");
            if let Some(pat) = map.get("pattern").and_then(Value::as_str) {
                if has_unsupported_regex(pat) {
                    map.remove("pattern");
                }
            }
            for v in map.values_mut() {
                clean_codex_schema(v);
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                clean_codex_schema(item);
            }
        }
        _ => {}
    }
}

/// Clean all tool definitions (`tools[].parameters` / `tools[].function.parameters`) in a Codex body.
pub fn normalize_codex_tools(body: &mut Value) {
    let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools.iter_mut() {
        if let Some(params) = tool.get_mut("parameters") {
            clean_codex_schema(params);
        }
        if let Some(params) = tool
            .get_mut("function")
            .and_then(|f| f.get_mut("parameters"))
        {
            clean_codex_schema(params);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_unicode_escape_patterns_and_unique_items() {
        let mut body = json!({
            "tools": [{
                "type": "function",
                "name": "search",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "tags": { "type": "array", "uniqueItems": true },
                        "slug": { "type": "string", "pattern": "^[\\p{L}0-9_-]+$" },
                        "safe": { "type": "string", "pattern": "^[a-z]+$" }
                    }
                }
            }]
        });
        normalize_codex_tools(&mut body);
        let props = &body["tools"][0]["parameters"]["properties"];
        assert!(props["tags"].get("uniqueItems").is_none());
        assert!(props["slug"].get("pattern").is_none());
        assert_eq!(props["safe"]["pattern"], json!("^[a-z]+$"));
    }
}

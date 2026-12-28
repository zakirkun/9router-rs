//! Codex tool normalisation (references: `open-sse/utils/codexToolSchema.js` and
//! `normalizeCodexTools` in `open-sse/executors/codex.js`).
//!
//! Codex rejects `uniqueItems`, Unicode property escapes and lookaround patterns in tool
//! schemas, and it only accepts Responses-native tool shapes. The strip runs on the Codex
//! dispatch path alone — other providers keep these constraints.

use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// `CODEX_HOSTED_TOOL_TYPES` — executed server-side by Codex.
const CODEX_HOSTED_TOOL_TYPES: &[&str] = &[
    "image_generation",
    "web_search",
    "web_search_preview",
    "file_search",
    "computer",
    "computer_use_preview",
    "code_interpreter",
    "mcp",
    "local_shell",
    "tool_search",
];

/// `CODEX_PASSTHROUGH_TOOL_TYPES` — freeform tools carrying a name plus format payload.
const CODEX_PASSTHROUGH_TOOL_TYPES: &[&str] = &["custom"];

const CODEX_MAX_TOOL_NAME_LEN: usize = 128;

/// `UNICODE_PROPERTY_ESCAPE` — `\p{` / `\P{` whose backslash is itself unescaped.
fn has_unicode_property_escape(pattern: &str) -> bool {
    let b = pattern.as_bytes();
    for i in 0..b.len().saturating_sub(2) {
        if b[i] == b'\\' && (b[i + 1] == b'p' || b[i + 1] == b'P') && b[i + 2] == b'{' {
            // An even number of preceding backslashes means this one is escaped.
            let mut preceding = 0;
            let mut j = i;
            while j > 0 && b[j - 1] == b'\\' {
                preceding += 1;
                j -= 1;
            }
            if preceding % 2 == 0 {
                return true;
            }
        }
    }
    false
}

/// `hasLookaround` — `(?=`, `(?!`, `(?<=`, `(?<!` outside a character class.
fn has_lookaround(pattern: &str) -> bool {
    let b = pattern.as_bytes();
    let mut in_class = false;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b']' if in_class => {
                in_class = false;
                i += 1;
            }
            _ if in_class => i += 1,
            b'[' => {
                in_class = true;
                i += 1;
            }
            b'(' => {
                let rest = &b[i..(i + 4).min(b.len())];
                let lookaround = rest.len() >= 3
                    && rest[1] == b'?'
                    && (rest[2] == b'=' || rest[2] == b'!' || {
                        rest[2] == b'<' && rest.len() >= 4 && (rest[3] == b'=' || rest[3] == b'!')
                    });
                if lookaround {
                    return true;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    false
}

/// `stripNode` — copy-on-write in the reference; here in place.
/// `properties`, `$defs` and `definitions` are schema *maps* whose keys are arbitrary names,
/// and `default` / `enum` hold literal data, so neither is read as schema keywords.
fn strip_node(node: &mut Value, removed: &mut usize) {
    match node {
        Value::Array(items) => {
            for item in items.iter_mut() {
                strip_node(item, removed);
            }
        }
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                match key.as_str() {
                    "pattern" => {
                        let bad = map
                            .get(&key)
                            .and_then(Value::as_str)
                            .is_some_and(|p| has_unicode_property_escape(p) || has_lookaround(p));
                        if bad {
                            map.remove(&key);
                            *removed += 1;
                        }
                    }
                    "uniqueItems" => {
                        map.remove(&key);
                        *removed += 1;
                    }
                    "properties" | "$defs" | "definitions"
                        if map.get(&key).is_some_and(Value::is_object) =>
                    {
                        if let Some(sub) = map.get_mut(&key).and_then(Value::as_object_mut) {
                            for schema in sub.values_mut() {
                                strip_node(schema, removed);
                            }
                        }
                    }
                    "default" | "enum" => {}
                    _ => {
                        if let Some(child) = map.get_mut(&key) {
                            strip_node(child, removed);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

/// `stripCodexUnsupportedPatterns(schema)` — returns the number of dropped constraints.
pub fn strip_codex_unsupported_patterns(schema: &mut Value) -> usize {
    let mut removed = 0;
    strip_node(schema, &mut removed);
    removed
}

fn truncate_name(raw: &str) -> String {
    raw.chars().take(CODEX_MAX_TOOL_NAME_LEN).collect()
}

/// `normalizeCodexTools(body)` — flatten Chat-Completions tool shapes into Responses flat
/// format, drop unsupported tool types and prune a `tool_choice` naming an unknown function.
pub fn normalize_codex_tools(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    let mut removed = 0usize;
    let mut valid_names: HashSet<String> = HashSet::new();
    let mut out: Vec<Value> = Vec::with_capacity(tools.len());
    for tool in tools.drain(..) {
        let Some(t) = tool.as_object() else {
            continue;
        };
        let ty = t.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "namespace" {
            let mut kept = t.clone();
            if let Some(sub) = kept.get_mut("tools").and_then(Value::as_array_mut) {
                for entry in sub.iter_mut() {
                    let Some(eo) = entry.as_object_mut() else {
                        continue;
                    };
                    if let Some(name) = eo.get("name").and_then(Value::as_str) {
                        let name = truncate_name(name.trim());
                        if !name.is_empty() {
                            valid_names.insert(name);
                        }
                    }
                    if let Some(params) = eo.get_mut("parameters").filter(|v| v.is_object()) {
                        strip_node(params, &mut removed);
                    }
                }
            }
            out.push(Value::Object(kept));
            continue;
        }
        if ty != "function" {
            if CODEX_PASSTHROUGH_TOOL_TYPES.contains(&ty) {
                out.push(tool);
            } else if ty.is_empty()
                || t.contains_key("function")
                || t.get("name").is_some_and(Value::is_string)
            {
                // Chat-Completions leftovers and nameless blobs are dropped.
            } else if CODEX_HOSTED_TOOL_TYPES.contains(&ty) {
                out.push(tool);
            }
            continue;
        }
        let fn_obj = t.get("function").and_then(Value::as_object);
        let raw_name = t
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        if raw_name.is_empty() {
            continue;
        }
        let desc = t
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| {
                fn_obj
                    .and_then(|f| f.get("description"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let mut parameters = t
            .get("parameters")
            .filter(|v| v.is_object())
            .or_else(|| {
                fn_obj
                    .and_then(|f| f.get("parameters"))
                    .filter(|v| v.is_object())
            })
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let strict = t.get("strict").and_then(Value::as_bool).or_else(|| {
            fn_obj
                .and_then(|f| f.get("strict"))
                .and_then(Value::as_bool)
        });
        strip_node(&mut parameters, &mut removed);
        let mut nt = Map::new();
        nt.insert("type".into(), json!("function"));
        nt.insert("name".into(), json!(truncate_name(raw_name)));
        if !desc.is_empty() {
            nt.insert("description".into(), json!(desc));
        }
        nt.insert("parameters".into(), parameters);
        if let Some(s) = strict {
            nt.insert("strict".into(), json!(s));
        }
        valid_names.insert(raw_name.to_string());
        out.push(Value::Object(nt));
    }
    *tools = out;

    if let Some(tc) = obj.get("tool_choice").and_then(Value::as_object) {
        if tc.get("type").and_then(Value::as_str) == Some("function") {
            let name = tc
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if name.is_empty() || !valid_names.contains(name) {
                obj.remove("tool_choice");
            }
        }
    }
    let _ = removed;
}

#[cfg(test)]
mod tests {
    use super::*;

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
                        "safe": { "type": "string", "pattern": "^[a-z]+$" },
                        "escaped": { "type": "string", "pattern": "a\\\\p{b}" },
                        "look": { "type": "string", "pattern": "a(?=b)" },
                        "cls": { "type": "string", "pattern": "[(?=]" }
                    }
                }
            }]
        });
        normalize_codex_tools(&mut body);
        let props = &body["tools"][0]["parameters"]["properties"];
        assert!(props["tags"].get("uniqueItems").is_none());
        assert!(props["slug"].get("pattern").is_none());
        assert_eq!(props["safe"]["pattern"], json!("^[a-z]+$"));
        // An escaped backslash makes `p{` literal, and `(?=` inside a class is not lookaround.
        assert_eq!(props["escaped"]["pattern"], json!("a\\\\p{b}"));
        assert!(!props["cls"].get("pattern").is_none());
        assert!(props["look"].get("pattern").is_none());
    }

    #[test]
    fn flattens_function_tools_and_filters_by_type() {
        let mut body = json!({
            "tools": [
                { "type": "function", "function": { "name": "  Read ", "description": "d",
                    "parameters": { "type": "object", "properties": {} } } },
                { "type": "web_search" },
                { "type": "custom", "name": "freeform" },
                { "type": "nope" },
                { "type": "function" },
                { "type": "namespace", "tools": [{ "name": "ns_tool", "parameters": { "uniqueItems": true } }] }
            ],
            "tool_choice": { "type": "function", "name": "Read" }
        });
        normalize_codex_tools(&mut body);
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 4);
        assert_eq!(tools[0]["type"], json!("function"));
        assert_eq!(tools[0]["name"], json!("Read"));
        assert_eq!(tools[0]["description"], json!("d"));
        assert!(tools[0].get("function").is_none());
        assert_eq!(tools[1]["type"], json!("web_search"));
        assert_eq!(tools[2]["type"], json!("custom"));
        assert_eq!(tools[3]["type"], json!("namespace"));
        assert_eq!(body["tool_choice"]["name"], json!("Read"));

        // `validNames` holds the untruncated trimmed name while the tool ships truncated, so
        // `tool_choice` still matches — matching the reference's `validNames.add(name)`.
        let mut long = json!({
            "tools": [{ "type": "function", "name": "x".repeat(200) }],
            "tool_choice": { "type": "function", "name": "x".repeat(200) }
        });
        normalize_codex_tools(&mut long);
        assert_eq!(long["tools"][0]["name"].as_str().unwrap().len(), 128);
        assert!(long.get("tool_choice").is_some());

        // A `tool_choice` naming no known function is dropped.
        let mut unknown = json!({
            "tools": [{ "type": "function", "name": "known" }],
            "tool_choice": { "type": "function", "name": "missing" }
        });
        normalize_codex_tools(&mut unknown);
        assert!(unknown.get("tool_choice").is_none());

        // A `properties` key literally named "uniqueItems" is a property, not a constraint.
        let mut named = json!({
            "tools": [{
                "type": "function",
                "name": "f",
                "parameters": { "type": "object", "properties": { "uniqueItems": { "type": "boolean" } } }
            }]
        });
        normalize_codex_tools(&mut named);
        assert!(named["tools"][0]["parameters"]["properties"]
            .get("uniqueItems")
            .is_some());
    }
}

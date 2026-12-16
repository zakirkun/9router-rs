//! Unsupported-parameter stripping and tool de-duplication
//! (reference: `open-sse/translator/concerns/paramSupport.js`,
//! `open-sse/utils/toolDeduper.js`, `open-sse/providers/models/helpers.js`).
//!
//! OWNER: translator agent "pipeline".

use crate::registry::capabilities::get_capabilities_for_model;
use crate::translator::schema::claude_block;
use indexmap::IndexSet;
use regex::Regex;
use serde_json::{json, Number, Value};
use std::collections::HashSet;
use std::sync::LazyLock;

fn matches_ci_substring(model: &str, needle: &str) -> bool {
    model.to_lowercase().contains(needle)
}

fn clamp_number(body: &mut serde_json::Map<String, Value>, key: &str, ceiling: i64) {
    if let Some(n) = body.get(key).and_then(Value::as_f64) {
        if n.is_finite() && n > ceiling as f64 {
            body.insert(key.to_string(), json!(ceiling));
        }
    }
}

fn is_numeric_schema_keyword(key: &str) -> bool {
    matches!(
        key,
        "minimum"
            | "maximum"
            | "minLength"
            | "maxLength"
            | "minItems"
            | "maxItems"
            | "minProperties"
            | "maxProperties"
            | "multipleOf"
    )
}

fn coerce_schema_numbers(node: &mut Value) {
    match node {
        Value::Array(items) => {
            for item in items.iter_mut() {
                coerce_schema_numbers(item);
            }
        }
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if let Some(val) = map.get_mut(&key) {
                    if is_numeric_schema_keyword(&key) {
                        if let Some(s) = val.as_str() {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                if let Ok(f) = trimmed.parse::<f64>() {
                                    if f.is_finite() {
                                        if f.fract() == 0.0
                                            && f >= i64::MIN as f64
                                            && f <= i64::MAX as f64
                                        {
                                            *val = Value::Number(Number::from(f as i64));
                                        } else if let Some(num) = Number::from_f64(f) {
                                            *val = Value::Number(num);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    coerce_schema_numbers(val);
                }
            }
        }
        _ => {}
    }
}

enum ModelMatch {
    Any,
    Claude,
    Gpt54,
    GithubClaudeNon46,
    Glm5,
    Kimi,
    Minimax,
    StartsDeepseek,
    MuseEmber11Free,
}

impl ModelMatch {
    fn test(&self, model: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Claude => matches_ci_substring(model, "claude"),
            Self::Gpt54 => matches_ci_substring(model, "gpt-5.4"),
            Self::GithubClaudeNon46 => {
                static OPUS_SONNET_46: LazyLock<Option<Regex>> =
                    LazyLock::new(|| Regex::new(r"(?i)claude.*(opus|sonnet).*4\.6").ok());
                matches_ci_substring(model, "claude")
                    && !OPUS_SONNET_46.as_ref().is_some_and(|re| re.is_match(model))
            }
            Self::Glm5 => matches_ci_substring(model, "glm-5"),
            Self::Kimi => matches_ci_substring(model, "kimi"),
            Self::Minimax => matches_ci_substring(model, "minimax"),
            Self::StartsDeepseek => model.to_lowercase().starts_with("deepseek"),
            Self::MuseEmber11Free => {
                static RE: LazyLock<Option<Regex>> =
                    LazyLock::new(|| Regex::new(r"(?i)^muse-ember-1\.1-free(?:\([^()]+\))?$").ok());
                RE.as_ref().is_some_and(|re| re.is_match(model))
            }
        }
    }
}

struct StripRule {
    provider: Option<&'static str>,
    model_match: ModelMatch,
    rename_params: &'static [(&'static str, &'static str)],
    drop: &'static [&'static str],
    rename_message_fields: &'static [(&'static str, &'static str)],
    drop_message_fields: &'static [&'static str],
    flatten_content: bool,
    clamp_to_model_max_output: bool,
    max_output_cap: Option<i64>,
    coerce_tool_schema_numbers: bool,
}

const REASONING_MSG_FIELDS: &[&str] = &["reasoning_content", "reasoning", "reasoning_details"];

const STRIP_RULES: &[StripRule] = &[
    StripRule {
        provider: None,
        model_match: ModelMatch::Claude,
        rename_params: &[],
        drop: &["temperature"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("github"),
        model_match: ModelMatch::Gpt54,
        rename_params: &[],
        drop: &["temperature"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("github"),
        model_match: ModelMatch::GithubClaudeNon46,
        rename_params: &[],
        drop: &["thinking", "reasoning_effort"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("cloudflare-ai"),
        model_match: ModelMatch::Any,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: true,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("volcengine-ark"),
        model_match: ModelMatch::Glm5,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: true,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("volcengine-ark"),
        model_match: ModelMatch::Kimi,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: true,
        max_output_cap: Some(32_768),
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("groq"),
        model_match: ModelMatch::Any,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: REASONING_MSG_FIELDS,
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("mistral"),
        model_match: ModelMatch::Any,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: REASONING_MSG_FIELDS,
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("cerebras"),
        model_match: ModelMatch::Any,
        rename_params: &[],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: REASONING_MSG_FIELDS,
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("nvidia"),
        model_match: ModelMatch::Any,
        rename_params: &[],
        drop: &[
            "client_metadata",
            "prompt_cache_key",
            "service_tier",
            "anthropic_beta",
            "thinking_budget",
            "user_id",
            "custom_field",
        ],
        rename_message_fields: &[("reasoning", "reasoning_content")],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: true,
    },
    StripRule {
        provider: Some("nvidia"),
        model_match: ModelMatch::Minimax,
        rename_params: &[],
        drop: &["thinking"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("opencode-go"),
        model_match: ModelMatch::StartsDeepseek,
        rename_params: &[],
        drop: &["response_format"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("opencode-go"),
        model_match: ModelMatch::MuseEmber11Free,
        rename_params: &[],
        drop: &["stop"],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
    StripRule {
        provider: Some("openai"),
        model_match: ModelMatch::Any,
        rename_params: &[("max_tokens", "max_completion_tokens")],
        drop: &[],
        rename_message_fields: &[],
        drop_message_fields: &[],
        flatten_content: false,
        clamp_to_model_max_output: false,
        max_output_cap: None,
        coerce_tool_schema_numbers: false,
    },
];

/// `stripUnsupportedParams(provider, model, body)` (in place).
pub fn strip_unsupported_params(provider: &str, model: &str, body: &mut Value) {
    if model.is_empty() {
        return;
    }
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    for rule in STRIP_RULES {
        if let Some(p) = rule.provider {
            if p != provider {
                continue;
            }
        }
        if !rule.model_match.test(model) {
            continue;
        }

        for &(from, to) in rule.rename_params {
            if let Some(val) = obj.shift_remove(from) {
                if !obj.contains_key(to) {
                    obj.insert(to.to_string(), val);
                }
            }
        }

        for &key in rule.drop {
            obj.shift_remove(key);
        }

        if (!rule.rename_message_fields.is_empty() || !rule.drop_message_fields.is_empty())
            && obj.get("messages").is_some_and(Value::is_array)
        {
            if let Some(Value::Array(messages)) = obj.get_mut("messages") {
                for msg in messages.iter_mut() {
                    let Some(msg_obj) = msg.as_object_mut() else {
                        continue;
                    };
                    if msg_obj.get("role").and_then(Value::as_str) != Some("assistant") {
                        continue;
                    }
                    for &(from, to) in rule.rename_message_fields {
                        if let Some(val) = msg_obj.shift_remove(from) {
                            let should_set = match msg_obj.get(to) {
                                None | Some(Value::Null) => true,
                                Some(Value::String(s)) => s.trim().is_empty(),
                                Some(_) => false,
                            };
                            if should_set {
                                msg_obj.insert(to.to_string(), val);
                            }
                        }
                    }
                    for &key in rule.drop_message_fields {
                        msg_obj.shift_remove(key);
                    }
                }
            }
        }

        if rule.flatten_content {
            if let Some(Value::Array(messages)) = obj.get_mut("messages") {
                for msg in messages.iter_mut() {
                    let Some(msg_obj) = msg.as_object_mut() else {
                        continue;
                    };
                    if let Some(Value::Array(parts)) = msg_obj.get("content") {
                        let flat: String = parts
                            .iter()
                            .filter_map(|b| {
                                if b.get("type").and_then(Value::as_str) == Some("text") {
                                    b.get("text").and_then(Value::as_str)
                                } else {
                                    None
                                }
                            })
                            .collect();
                        msg_obj.insert("content".to_string(), Value::String(flat));
                    }
                }
            }
        }

        if rule.clamp_to_model_max_output || rule.max_output_cap.is_some() {
            let mut candidates = Vec::new();
            if rule.clamp_to_model_max_output {
                if let Some(c) = get_capabilities_for_model(provider, model)
                    .max_output_tokens
                    .filter(|&v| v > 0)
                {
                    candidates.push(c);
                }
            }
            if let Some(cap) = rule.max_output_cap.filter(|&v| v > 0) {
                candidates.push(cap);
            }
            if let Some(&ceiling) = candidates.iter().min() {
                clamp_number(obj, "max_tokens", ceiling);
                clamp_number(obj, "max_completion_tokens", ceiling);
                clamp_number(obj, "max_output_tokens", ceiling);
            }
        }

        if rule.coerce_tool_schema_numbers {
            if let Some(tools) = obj.get_mut("tools").filter(|v| v.is_array()) {
                coerce_schema_numbers(tools);
            }
        }
    }
}

// ── Tool deduplication (reference: open-sse/utils/toolDeduper.js) ────────────

/// `isDeepSeekModel(modelId)` from `open-sse/providers/models/helpers.js`.
pub fn is_deepseek_model(model_id: &str) -> bool {
    if model_id.is_empty() {
        return false;
    }
    static SUFFIX_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\([^()]+\)\s*$").ok());
    let clean = match SUFFIX_RE.as_ref() {
        Some(re) => re.replace(model_id, "").trim().to_string(),
        None => model_id.trim().to_string(),
    };
    let base = clean.rsplit('/').next().unwrap_or(&clean);
    base.to_lowercase().starts_with("deepseek-")
}

enum ToolMatcher {
    Exact(&'static str),
    Prefix(&'static str),
}

impl ToolMatcher {
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(s) => name == *s,
            Self::Prefix(p) => name.starts_with(p),
        }
    }
}

struct DedupRule {
    triggers: &'static [ToolMatcher],
    strip: &'static [ToolMatcher],
}

const DEDUP_RULES: &[DedupRule] = &[
    DedupRule {
        triggers: &[
            ToolMatcher::Exact("mcp__exa__web_search_exa"),
            ToolMatcher::Exact("mcp__exa__web_fetch_exa"),
        ],
        strip: &[
            ToolMatcher::Exact("WebSearch"),
            ToolMatcher::Exact("WebFetch"),
            ToolMatcher::Exact("mcp__workspace__web_fetch"),
        ],
    },
    DedupRule {
        triggers: &[
            ToolMatcher::Exact("mcp__tavily__tavily_search"),
            ToolMatcher::Exact("mcp__tavily__tavily_extract"),
        ],
        strip: &[
            ToolMatcher::Exact("WebSearch"),
            ToolMatcher::Exact("WebFetch"),
            ToolMatcher::Exact("mcp__workspace__web_fetch"),
        ],
    },
    DedupRule {
        triggers: &[ToolMatcher::Prefix("mcp__browsermcp__")],
        strip: &[ToolMatcher::Prefix("mcp__Claude_in_Chrome__")],
    },
];

fn get_tool_name(tool: &Value) -> &str {
    tool.get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            tool.get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
}

/// Remove `tool_reference` blocks inside `tool_result` messages that refer to a
/// tool stripped by [`dedupe_tools`]. Returns count of references cleaned.
pub fn clean_stripped_tool_references(messages: &mut Value, stripped_names: &[String]) -> usize {
    if stripped_names.is_empty() {
        return 0;
    }
    let Some(msgs) = messages.as_array_mut() else {
        return 0;
    };
    let mut cleaned = 0usize;
    for msg in msgs.iter_mut() {
        let Some(Value::Array(content)) = msg.get_mut("content") else {
            continue;
        };
        for block in content.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some(claude_block::TOOL_RESULT) {
                continue;
            }
            let Some(Value::Array(parts)) = block.get_mut("content") else {
                continue;
            };
            let mut removed_names = Vec::new();
            let mut kept = Vec::with_capacity(parts.len());
            for part in std::mem::take(parts) {
                let is_stripped_ref = part.get("type").and_then(Value::as_str)
                    == Some(claude_block::TOOL_REFERENCE)
                    && part
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| stripped_names.iter().any(|s| s == n));
                if is_stripped_ref {
                    if let Some(name) = part.get("tool_name").and_then(Value::as_str) {
                        removed_names.push(name.to_string());
                    }
                    cleaned += 1;
                } else {
                    kept.push(part);
                }
            }
            if removed_names.is_empty() {
                *parts = kept;
                continue;
            }
            if kept.is_empty() {
                let note = removed_names
                    .iter()
                    .map(|n| format!("[Tool {n} is unavailable]"))
                    .collect::<Vec<_>>()
                    .join("\n");
                *parts = vec![json!({ "type": claude_block::TEXT, "text": note })];
            } else {
                *parts = kept;
            }
        }
    }
    cleaned
}

/// `dedupeTools(tools, { clientTool, model, messages })` with mutable message cleanup.
pub fn dedupe_tools_with_messages(
    tools: Vec<Value>,
    client_tool: Option<&str>,
    model: &str,
    messages: Option<&mut Value>,
) -> (Vec<Value>, Vec<String>) {
    if tools.is_empty() {
        return (tools, Vec::new());
    }
    let names: Vec<String> = tools.iter().map(|t| get_tool_name(t).to_string()).collect();
    let mut to_strip: IndexSet<String> = IndexSet::new();
    let mut to_drop: IndexSet<usize> = IndexSet::new();

    if client_tool == Some("claude") {
        for rule in DEDUP_RULES {
            let has_trigger = names
                .iter()
                .any(|n| rule.triggers.iter().any(|p| p.matches(n)));
            if !has_trigger {
                continue;
            }
            for n in &names {
                if rule.strip.iter().any(|p| p.matches(n)) {
                    to_strip.insert(n.clone());
                }
            }
        }
    }

    if is_deepseek_model(model) {
        let mut seen: HashSet<&str> = HashSet::new();
        for (i, n) in names.iter().enumerate() {
            if n.is_empty() {
                continue;
            }
            if !seen.insert(n.as_str()) {
                to_drop.insert(i);
            }
        }
    }

    if to_strip.is_empty() && to_drop.is_empty() {
        return (tools, Vec::new());
    }

    if let Some(msgs) = messages {
        let strip_list: Vec<String> = to_strip.iter().cloned().collect();
        clean_stripped_tool_references(msgs, &strip_list);
    }

    let mut stripped: Vec<String> = to_drop
        .iter()
        .filter_map(|&i| names.get(i).cloned())
        .collect();
    stripped.extend(to_strip.iter().cloned());

    let out: Vec<Value> = tools
        .into_iter()
        .enumerate()
        .filter(|(i, t)| !to_drop.contains(i) && !to_strip.contains(get_tool_name(t)))
        .map(|(_, t)| t)
        .collect();

    (out, stripped)
}

/// `dedupeTools(tools, { clientTool, model, messages })` → `(tools, stripped names)`.
///
/// Note: for in-place `tool_reference` cleanup on `messages`, call
/// [`dedupe_tools_with_messages`] or [`clean_stripped_tool_references`].
pub fn dedupe_tools(
    tools: Vec<Value>,
    client_tool: Option<&str>,
    model: &str,
    _messages: Option<&Value>,
) -> (Vec<Value>, Vec<String>) {
    dedupe_tools_with_messages(tools, client_tool, model, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_unsupported_params_rules() {
        // Cloudflare Workers AI flattens array content
        let mut cf = json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "hello " },
                    { "type": "image_url", "image_url": { "url": "data:image/png;base64,xx" } },
                    { "type": "text", "text": "world" }
                ]
            }]
        });
        strip_unsupported_params("cloudflare-ai", "@cf/meta/llama-3.1-8b-instruct", &mut cf);
        assert_eq!(cf["messages"][0]["content"], json!("hello world"));

        // GitHub Claude: 4.5 drops thinking/reasoning_effort + temperature; 4.6 keeps thinking
        let mut gh45 = json!({ "temperature": 0.5, "thinking": {}, "reasoning_effort": "high" });
        strip_unsupported_params("github", "claude-sonnet-4.5", &mut gh45);
        assert_eq!(gh45, json!({}));

        let mut gh46 = json!({ "temperature": 0.5, "thinking": {"type": "adaptive"}, "reasoning_effort": "high" });
        strip_unsupported_params("github", "claude-opus-4.6", &mut gh46);
        assert!(gh46.get("temperature").is_none());
        assert!(gh46.get("thinking").is_some());
        assert!(gh46.get("reasoning_effort").is_some());

        // VolcEngine Ark GLM-5.2 (uppercase) clamps to 128000, Kimi clamps to 32768
        let mut ark_glm = json!({ "max_tokens": 131072, "max_completion_tokens": 131072, "max_output_tokens": 131072 });
        strip_unsupported_params("volcengine-ark", "GLM-5.2", &mut ark_glm);
        assert_eq!(
            ark_glm,
            json!({ "max_tokens": 128000, "max_completion_tokens": 128000, "max_output_tokens": 128000 })
        );

        let mut ark_kimi = json!({ "max_tokens": 65536 });
        strip_unsupported_params("volcengine-ark", "kimi-k2.7-code", &mut ark_kimi);
        assert_eq!(ark_kimi["max_tokens"], json!(32768));

        // Groq/Mistral/Cerebras drop assistant reasoning fields only
        let mut groq = json!({
            "messages": [
                { "role": "assistant", "content": "hi", "reasoning_content": "a", "reasoning": "b", "reasoning_details": [] },
                { "role": "user", "content": "ok", "reasoning_content": "stay" }
            ]
        });
        strip_unsupported_params("groq", "openai/gpt-oss-120b", &mut groq);
        assert_eq!(
            groq["messages"][0],
            json!({ "role": "assistant", "content": "hi" })
        );
        assert_eq!(groq["messages"][1]["reasoning_content"], json!("stay"));

        // NVIDIA drops metadata, renames reasoning -> reasoning_content, coerces schema numbers, drops minimax thinking
        let mut nim = json!({
            "client_metadata": {},
            "prompt_cache_key": "k",
            "thinking": { "type": "enabled" },
            "messages": [
                { "role": "assistant", "content": "", "reasoning": "alias", "reasoning_content": "canonical" },
                { "role": "assistant", "content": "", "reasoning": "alias only" }
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "t",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "arr": { "type": "array", "maxItems": "12", "minItems": "1", "multipleOf": "0.5" }
                        }
                    }
                }
            }]
        });
        strip_unsupported_params("nvidia", "minimaxai/minimax-m3", &mut nim);
        assert!(nim.get("client_metadata").is_none());
        assert!(nim.get("prompt_cache_key").is_none());
        assert!(nim.get("thinking").is_none());
        assert_eq!(nim["messages"][0]["reasoning_content"], json!("canonical"));
        assert!(nim["messages"][0].get("reasoning").is_none());
        assert_eq!(nim["messages"][1]["reasoning_content"], json!("alias only"));
        assert_eq!(
            nim["tools"][0]["function"]["parameters"]["properties"]["arr"]["maxItems"],
            json!(12)
        );
        assert_eq!(
            nim["tools"][0]["function"]["parameters"]["properties"]["arr"]["multipleOf"],
            json!(0.5)
        );

        // OpenCode Go drops response_format on deepseek & stop on muse-ember-1.1-free
        let mut oc = json!({ "response_format": { "type": "json_object" } });
        strip_unsupported_params("opencode-go", "deepseek-v4.1-flash", &mut oc);
        assert!(oc.get("response_format").is_none());

        let mut muse = json!({ "stop": ["END"] });
        strip_unsupported_params("opencode-go", "muse-ember-1.1-free(high)", &mut muse);
        assert!(muse.get("stop").is_none());

        // OpenAI renames max_tokens -> max_completion_tokens without overwriting explicit value
        let mut oai = json!({ "max_tokens": 50, "temperature": 1 });
        strip_unsupported_params("openai", "gpt-6-luna", &mut oai);
        assert_eq!(
            oai,
            json!({ "temperature": 1, "max_completion_tokens": 50 })
        );

        let mut oai_both = json!({ "max_tokens": 50, "max_completion_tokens": 80 });
        strip_unsupported_params("openai", "gpt-6-luna", &mut oai_both);
        assert_eq!(oai_both, json!({ "max_completion_tokens": 80 }));
    }

    #[test]
    fn dedupe_tools_mcp_deepseek_and_references() {
        let tools = vec![
            json!({ "name": "mcp__exa__web_search_exa", "description": "search" }),
            json!({ "name": "WebSearch", "description": "web" }),
            json!({ "name": "WebFetch", "description": "fetch" }),
            json!({ "name": "Bash", "description": "first" }),
            json!({ "name": "Bash", "description": "dup" }),
        ];

        // Claude client + DeepSeek model: both MCP and duplicate same-name rules fire
        let mut messages = json!([{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "t1",
                "content": [
                    { "type": "tool_reference", "tool_name": "WebSearch" }
                ]
            }]
        }]);
        let (out, stripped) = dedupe_tools_with_messages(
            tools.clone(),
            Some("claude"),
            "deepseek/deepseek-v4-flash(max)",
            Some(&mut messages),
        );
        let out_names: Vec<&str> = out.iter().map(get_tool_name).collect();
        assert_eq!(out_names, vec!["mcp__exa__web_search_exa", "Bash"]);
        assert_eq!(out[1]["description"], json!("first"));
        assert_eq!(stripped, vec!["Bash", "WebSearch", "WebFetch"]);
        assert_eq!(
            messages[0]["content"][0]["content"],
            json!([{ "type": "text", "text": "[Tool WebSearch is unavailable]" }])
        );

        // Non-claude client + non-deepseek model: untouched
        let (out2, stripped2) = dedupe_tools(tools, Some("codex"), "glm-5.2", None);
        assert_eq!(out2.len(), 5);
        assert!(stripped2.is_empty());
    }
}

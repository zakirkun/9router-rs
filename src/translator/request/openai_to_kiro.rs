//! OpenAI / Claude → Kiro (AWS CodeWhisperer) request translator
//! (reference: `open-sse/config/kiroConstants.js`,
//! `open-sse/translator/concerns/kiroConversation.js`,
//! `open-sse/translator/request/openai-to-kiro.js`,
//! `open-sse/translator/request/claude-to-kiro.js`).

use crate::translator::concerns::parse_data_uri;
use crate::translator::concerns::thinking::{
    effort_to_budget, extract_thinking_intent, parse_suffix, ThinkingIntent, ThinkingMode,
};
use crate::translator::{RequestCtx, TranslateError};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub const KIRO_AGENTIC_SUFFIX: &str = "-agentic";
pub const KIRO_THINKING_SUFFIX: &str = "-thinking";
pub const KIRO_TOOL_NAME_MAX_LENGTH: usize = 64;
pub const KIRO_TOOL_DESCRIPTION_MAX_LENGTH: usize = 10_237;
pub const KIRO_TOOL_ID_MAX_LENGTH: usize = 64;
pub const KIRO_THINKING_BUDGET_DEFAULT: i64 = 16_000;
pub const KIRO_THINKING_BUDGET_MAX: i64 = 32_000;
pub const KIRO_TOOL_RESULTS_PLACEHOLDER: &str = "Tool results provided.";
pub const KIRO_EMPTY_USER_PLACEHOLDER: &str = "continue";

pub const KIRO_DEFAULT_BUILDER_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";
pub const KIRO_DEFAULT_SOCIAL_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:699475941385:profile/EHGA3GRVQMUK";

pub const KIRO_AGENTIC_SYSTEM_PROMPT: &str = "\
# CRITICAL: CHUNKED WRITE PROTOCOL (MANDATORY)

You MUST follow these rules for ALL file operations. Violation causes server timeouts and task failure.

## ABSOLUTE LIMITS
- **MAXIMUM 350 LINES** per single write/edit operation - NO EXCEPTIONS
- **RECOMMENDED 300 LINES** or less for optimal performance
- **NEVER** write entire files in one operation if >300 lines

## MANDATORY CHUNKED WRITE STRATEGY

### For NEW FILES (>300 lines total):
1. FIRST: Write initial chunk (first 250-300 lines) using write_to_file/fsWrite
2. THEN: Append remaining content in 250-300 line chunks using file append operations
3. REPEAT: Continue appending until complete

### For EDITING EXISTING FILES:
1. Use surgical edits (apply_diff/targeted edits) - change ONLY what's needed
2. NEVER rewrite entire files - use incremental modifications
3. Split large refactors into multiple small, focused edits

### For LARGE CODE GENERATION:
1. Generate in logical sections (imports, types, functions separately)
2. Write each section as a separate operation
3. Use append operations for subsequent sections

## EXAMPLES OF CORRECT BEHAVIOR

CORRECT: Writing a 600-line file
- Operation 1: Write lines 1-300 (initial file creation)
- Operation 2: Append lines 301-600

CORRECT: Editing multiple functions
- Operation 1: Edit function A
- Operation 2: Edit function B
- Operation 3: Edit function C

WRONG: Writing 500 lines in single operation -> TIMEOUT
WRONG: Rewriting entire file to change 5 lines -> TIMEOUT
WRONG: Generating massive code blocks without chunking -> TIMEOUT

## WHY THIS MATTERS
- Server has 2-3 minute timeout for operations
- Large writes exceed timeout and FAIL completely
- Chunked writes are FASTER and more RELIABLE
- Failed writes waste time and require retry

REMEMBER: When in doubt, write LESS per operation. Multiple small operations > one large operation.";

static ANTHROPIC_SNAPSHOT_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"-\d{8}$").ok());
static CLAUDE_VER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[/.])claude(?:[/.][a-z]+)*[/.](\d+)(?:[/.](\d+))?(?:[/.]|$)").ok()
});
static GPT_56_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|[/.])gpt[/.]5[/.]6(?:[/.]|$)").ok());

/// Resolved Kiro model metadata (`resolveKiroModel` in `kiroConstants.js`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroModelIntent {
    pub clean_model: String,
    pub upstream: String,
    pub agentic: bool,
    pub thinking: bool,
    pub thinking_override: Option<ThinkingIntent>,
}

/// Fold an Anthropic or synthetic model id onto the Kiro upstream alias
/// (`normalizeKiroUpstreamModelId` in `open-sse/config/kiroConstants.js`).
pub fn normalize_kiro_upstream_model_id(model: &str) -> String {
    if model.is_empty() {
        return String::new();
    }
    let lowered = model.to_ascii_lowercase();
    let id = match ANTHROPIC_SNAPSHOT_SUFFIX_RE.as_ref() {
        Some(re) => re.replace(&lowered, "").into_owned(),
        None => lowered,
    };

    if id.contains("sonnet") {
        if id.contains("5.5") || id.contains("5-5") {
            return "claude-sonnet-5.5".to_string();
        }
        if id.contains("4.6") || id.contains("4-6") {
            return "claude-sonnet-4.6".to_string();
        }
        if id.contains("sonnet-5") || id.contains("sonnet.5") {
            return "claude-sonnet-5".to_string();
        }
        if id.contains("4.5") || id.contains("4-5") {
            return "claude-sonnet-4.5".to_string();
        }
        if id.contains("sonnet-4") || id.contains("sonnet.4") {
            return "claude-sonnet-4".to_string();
        }
        return "claude-sonnet-4.5".to_string();
    }
    if id.contains("fable") {
        return "claude-fable-5".to_string();
    }
    if id.contains("opus") {
        if id.contains("5.5") || id.contains("5-5") {
            return "claude-opus-5.5".to_string();
        }
        if id.contains("opus-5") || id.contains("opus.5") || id.contains("opus 5") {
            return "claude-opus-5".to_string();
        }
        if id.contains("4.8") || id.contains("4-8") {
            return "claude-opus-4.8".to_string();
        }
        if id.contains("4.7") || id.contains("4-7") {
            return "claude-opus-4.7".to_string();
        }
        if id.contains("4.5") || id.contains("4-5") {
            return "claude-opus-4.5".to_string();
        }
        return "claude-opus-4.6".to_string();
    }
    if id.contains("haiku") {
        return if id.contains("5.5") || id.contains("5-5") {
            "claude-haiku-5.5".to_string()
        } else {
            "claude-haiku-4.5".to_string()
        };
    }
    if id == "auto" {
        return "auto".to_string();
    }
    if id.contains("deepseek") {
        return "deepseek-3.2".to_string();
    }
    if id.contains("glm") {
        return "glm-5".to_string();
    }
    if id.contains("minimax") {
        return if id.contains("2.5") || id.contains("2-5") {
            "minimax-m2.5".to_string()
        } else {
            "minimax-m2.1".to_string()
        };
    }
    if id.contains("qwen") {
        return "qwen3-coder-next".to_string();
    }
    if id.contains("kimi") {
        return "kimi-k3".to_string();
    }
    if id.contains("gpt") {
        if id.contains("terra") {
            return "gpt-5.6-terra".to_string();
        }
        if id.contains("luna") {
            return "gpt-5.6-luna".to_string();
        }
        if id.contains("sol") || id.contains("5.6") || id.contains("5-6") {
            return "gpt-5.6-sol".to_string();
        }
        return model.to_string();
    }
    model.to_string()
}

/// Strip `(level)` / `-agentic` / `-thinking` synthetic suffixes and normalize upstream model id
/// (`resolveKiroModelIntent` in `kiroConstants.js`).
pub fn resolve_kiro_model_intent(model: &str) -> KiroModelIntent {
    let (clean_model, thinking_override) = parse_suffix(model);
    let mut upstream = clean_model.as_str();
    let mut agentic = false;
    let mut thinking = false;
    if let Some(stripped) = upstream.strip_suffix(KIRO_AGENTIC_SUFFIX) {
        agentic = true;
        upstream = stripped;
    }
    if let Some(stripped) = upstream.strip_suffix(KIRO_THINKING_SUFFIX) {
        thinking = true;
        upstream = stripped;
    }
    KiroModelIntent {
        clean_model: clean_model.clone(),
        upstream: normalize_kiro_upstream_model_id(upstream),
        agentic,
        thinking,
        thinking_override,
    }
}

fn apply_kiro_thinking_override(body: &Value, override_opt: Option<&ThinkingIntent>) -> Value {
    let Some(override_intent) = override_opt else {
        return body.clone();
    };
    let mut next = body.clone();
    let Some(obj) = next.as_object_mut() else {
        return next;
    };
    match &override_intent.mode {
        ThinkingMode::Budget(budget) => {
            obj.remove("output_config");
            obj.remove("reasoning_effort");
            obj.remove("reasoning");
            obj.insert(
                "thinking".into(),
                json!({ "type": "enabled", "budget_tokens": budget }),
            );
        }
        ThinkingMode::Level(level) => {
            let mut oc = obj
                .get("output_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            oc.insert("effort".into(), Value::String(level.clone()));
            obj.insert("output_config".into(), Value::Object(oc));
        }
        ThinkingMode::None => {
            let mut oc = obj
                .get("output_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            oc.insert("effort".into(), Value::String("none".into()));
            obj.insert("output_config".into(), Value::Object(oc));
        }
        ThinkingMode::Auto => {
            let mut oc = obj
                .get("output_config")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            oc.insert("effort".into(), Value::String("auto".into()));
            obj.insert("output_config".into(), Value::Object(oc));
        }
    }
    next
}

fn contains_thinking_mode_tag(body: &Value) -> bool {
    let has_tag = |s: &str| {
        s.contains("<thinking_mode>enabled</thinking_mode>")
            || s.contains("<thinking_mode>interleaved</thinking_mode>")
    };
    if let Some(sys) = body.get("system").and_then(Value::as_str) {
        if has_tag(sys) {
            return true;
        }
    }
    if let Some(msgs) = body.get("messages").and_then(Value::as_array) {
        for msg in msgs {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role != "system" && role != "user" {
                continue;
            }
            match msg.get("content") {
                Some(Value::String(s)) if has_tag(s) => return true,
                Some(Value::Array(parts)) => {
                    for p in parts {
                        if p.get("text").and_then(Value::as_str).is_some_and(has_tag) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    false
}

fn resolve_kiro_thinking_budget(
    body: &Value,
    raw_headers: &std::collections::BTreeMap<String, String>,
    model: &str,
) -> Option<i64> {
    if let Some(cfg) = extract_thinking_intent(body) {
        return match cfg.mode {
            ThinkingMode::None => None,
            ThinkingMode::Level(ref l) if l == "disabled" => None,
            ThinkingMode::Budget(b) => Some(b),
            ThinkingMode::Level(ref l) => {
                Some(effort_to_budget(l).unwrap_or(KIRO_THINKING_BUDGET_DEFAULT))
            }
            ThinkingMode::Auto => Some(KIRO_THINKING_BUDGET_DEFAULT),
        };
    }

    for (k, v) in raw_headers {
        if k.eq_ignore_ascii_case("anthropic-beta")
            && v.to_ascii_lowercase().contains("interleaved-thinking")
        {
            return Some(KIRO_THINKING_BUDGET_DEFAULT);
        }
    }

    if contains_thinking_mode_tag(body) {
        return Some(KIRO_THINKING_BUDGET_DEFAULT);
    }

    let m = model.to_ascii_lowercase();
    if m.contains("thinking") || m.contains("-reason") {
        return Some(KIRO_THINKING_BUDGET_DEFAULT);
    }
    None
}

fn clamp_kiro_thinking_budget(budget: i64) -> i64 {
    let base = if budget <= 0 {
        KIRO_THINKING_BUDGET_DEFAULT
    } else {
        budget
    };
    base.clamp(1, KIRO_THINKING_BUDGET_MAX)
}

fn build_thinking_system_prefix(budget: i64) -> String {
    let safe = clamp_kiro_thinking_budget(budget);
    format!(
        "<thinking_mode>enabled</thinking_mode>\n<max_thinking_length>{safe}</max_thinking_length>"
    )
}

fn parse_claude_version(model: &str) -> Option<(u32, Option<u32>)> {
    let normalized = model.to_ascii_lowercase().replace('-', ".");
    let caps = CLAUDE_VER_RE.as_ref()?.captures(&normalized)?;
    let major = caps.get(1)?.as_str().parse::<u32>().ok()?;
    let minor = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
    Some((major, minor))
}

fn kiro_model_lacks_xhigh(model: &str) -> bool {
    match parse_claude_version(model) {
        None => true,
        Some((4, Some(minor))) if minor <= 6 => true,
        _ => false,
    }
}

fn resolve_kiro_effort_path(model: &str) -> Option<&'static str> {
    let normalized = model.to_ascii_lowercase().replace('-', ".");
    if GPT_56_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&normalized))
    {
        return Some("reasoning");
    }
    if !normalized.contains("claude") {
        return None;
    }
    let (major, minor) = parse_claude_version(model)?;
    let date_suffix_minor = minor.is_some_and(|m| m >= 1000);
    if major < 4
        || (major == 4 && (minor.is_none() || minor.is_some_and(|m| m <= 5) || date_suffix_minor))
    {
        None
    } else {
        Some("output_config")
    }
}

fn raw_effort_str(body: &Value) -> Option<&str> {
    body.get("output_config")
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
        .or_else(|| body.get("reasoning_effort").and_then(Value::as_str))
        .or_else(|| {
            body.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        })
}

fn extract_kiro_effort_level(body: &Value, model: &str) -> Option<String> {
    let normalized = raw_effort_str(body)?.to_ascii_lowercase();
    match normalized.as_str() {
        "none" | "off" | "disabled" => None,
        "xhigh" => Some(if kiro_model_lacks_xhigh(model) {
            "high".to_string()
        } else {
            "xhigh".to_string()
        }),
        "max" | "low" | "medium" | "high" => Some(normalized),
        _ => None,
    }
}

fn extract_kiro_gpt_effort_level(body: &Value) -> Option<String> {
    let normalized = raw_effort_str(body)?.to_ascii_lowercase();
    match normalized.as_str() {
        "max" => Some("xhigh".to_string()),
        "low" | "medium" | "high" | "xhigh" => Some(normalized),
        _ => None,
    }
}

fn uses_kiro_native_gpt_effort(body: &Value, model: &str) -> bool {
    resolve_kiro_effort_path(model) == Some("reasoning")
        && extract_kiro_gpt_effort_level(body).is_some()
}

fn build_kiro_additional_model_request_fields(body: &Value, model: &str) -> Option<Value> {
    let effort_path = resolve_kiro_effort_path(model)?;
    if effort_path == "reasoning" {
        let effort = extract_kiro_gpt_effort_level(body)?;
        return Some(json!({ "reasoning": { "effort": effort } }));
    }
    let effort = extract_kiro_effort_level(body, model)?;
    if body
        .get("output_config")
        .and_then(|o| o.get("effort"))
        .is_some_and(|v| !v.is_null())
    {
        return Some(json!({
            "thinking": { "type": "adaptive", "display": "summarized" },
            "output_config": { "effort": effort },
        }));
    }
    let budget = resolve_kiro_thinking_budget(body, &std::collections::BTreeMap::new(), model)
        .unwrap_or(KIRO_THINKING_BUDGET_DEFAULT);
    Some(json!({
        "thinking": {
            "type": "enabled",
            "budget_tokens": clamp_kiro_thinking_budget(budget),
        }
    }))
}

fn resolve_default_profile_arn(auth_method: &str) -> &'static str {
    if matches!(auth_method, "google" | "github") {
        KIRO_DEFAULT_SOCIAL_PROFILE_ARN
    } else {
        KIRO_DEFAULT_BUILDER_PROFILE_ARN
    }
}

/// Resolve `profileArn` for Kiro requests: NEVER inject the shared builder/social default ARN
/// for account-bound auth methods (`api_key`, `idc`, `external_idp`).
pub fn resolve_kiro_profile_arn(auth_method: &str, stored_arn: Option<&str>) -> Option<String> {
    let explicit = stored_arn.map(str::trim).filter(|s| !s.is_empty());
    if let Some(arn) = explicit {
        return Some(arn.to_string());
    }
    let account_bound = matches!(auth_method, "api_key" | "idc" | "external_idp");
    if account_bound {
        None
    } else {
        Some(resolve_default_profile_arn(auth_method).to_string())
    }
}

fn kiro_empty_user_content(has_tool_results: bool) -> &'static str {
    if has_tool_results {
        KIRO_TOOL_RESULTS_PLACEHOLDER
    } else {
        KIRO_EMPTY_USER_PLACEHOLDER
    }
}

fn trim_code_points(s: &str, limit: usize) -> String {
    s.chars().take(limit).collect()
}

fn unique_tool_name(raw_name: &str, index: usize, used_names: &mut HashSet<String>) -> String {
    let cleaned: String = raw_name
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    let base_raw = if trimmed.is_empty() {
        format!("tool_{}", index + 1)
    } else {
        trimmed.to_string()
    };
    let base = trim_code_points(&base_raw, KIRO_TOOL_NAME_MAX_LENGTH);
    let mut candidate = base.clone();
    let mut suffix = 2usize;
    while used_names.contains(&candidate) {
        let tail = format!("_{suffix}");
        suffix += 1;
        let max_prefix = KIRO_TOOL_NAME_MAX_LENGTH.saturating_sub(tail.len());
        candidate = format!("{}{}", trim_code_points(&base, max_prefix), tail);
    }
    used_names.insert(candidate.clone());
    candidate
}

fn clean_schema_value(value: Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.into_iter().map(clean_schema_value).collect()),
        Value::Object(map) => {
            let mut cleaned = Map::new();
            for (k, v) in map {
                if k == "additionalProperties" {
                    continue;
                }
                if k == "required" && v.as_array().is_some_and(Vec::is_empty) {
                    continue;
                }
                cleaned.insert(k, clean_schema_value(v));
            }
            Value::Object(cleaned)
        }
        other => other,
    }
}

fn normalize_root_schema(schema: Value) -> Value {
    let mut cleaned = match clean_schema_value(schema) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    cleaned.insert("type".into(), json!("object"));
    if !cleaned.get("properties").is_some_and(Value::is_object) {
        cleaned.insert("properties".into(), json!({}));
    }
    let prop_keys: HashSet<String> = cleaned
        .get("properties")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    if let Some(Value::Array(req)) = cleaned.get("required") {
        let mut seen = HashSet::new();
        let filtered: Vec<Value> = req
            .iter()
            .filter_map(Value::as_str)
            .filter(|k| prop_keys.contains(*k) && seen.insert((*k).to_string()))
            .map(|k| Value::String(k.to_string()))
            .collect();
        if filtered.is_empty() {
            cleaned.remove("required");
        } else {
            cleaned.insert("required".into(), Value::Array(filtered));
        }
    }
    Value::Object(cleaned)
}

fn normalize_kiro_tool_specs(tools: &[Value]) -> (Vec<Value>, IndexMap<String, String>) {
    let mut specs = Vec::new();
    // forward_map: original -> sanitized
    let mut forward_map = IndexMap::new();
    let mut used_names = HashSet::new();

    for (index, t) in tools.iter().enumerate() {
        if !t.is_object() {
            continue;
        }
        let func = t.get("function").filter(|v| v.is_object());
        let raw_name = func
            .and_then(|f| f.get("name"))
            .or_else(|| t.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if raw_name.trim().is_empty() || forward_map.contains_key(raw_name) {
            continue;
        }
        let name = unique_tool_name(raw_name, index, &mut used_names);
        forward_map.insert(raw_name.to_string(), name.clone());

        let raw_desc = func
            .and_then(|f| f.get("description"))
            .or_else(|| t.get("description"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Tool: {raw_name}"));
        let desc = trim_code_points(&raw_desc, KIRO_TOOL_DESCRIPTION_MAX_LENGTH);

        let schema = func
            .and_then(|f| f.get("parameters"))
            .or_else(|| t.get("parameters"))
            .or_else(|| t.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({}));

        specs.push(json!({
            "toolSpecification": {
                "name": name,
                "description": desc,
                "inputSchema": { "json": normalize_root_schema(schema) }
            }
        }));
    }

    (specs, forward_map)
}

fn extract_text_and_images(
    content: Option<&Value>,
    pending_images: &mut Vec<Value>,
    pending_tool_results: &mut Vec<Value>,
) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut text_parts = Vec::new();
            for part in arr {
                if let Some(s) = part.as_str() {
                    text_parts.push(s.to_string());
                    continue;
                }
                let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
                if ptype == "text" || (ptype.is_empty() && part.get("text").is_some()) {
                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                } else if ptype == "image_url" {
                    let url = part
                        .get("image_url")
                        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                        .unwrap_or("");
                    if let Some((mime, b64)) = parse_data_uri(url) {
                        let fmt = mime.split('/').nth(1).unwrap_or(&mime);
                        pending_images.push(json!({
                            "format": fmt,
                            "source": { "bytes": b64 }
                        }));
                    } else if url.starts_with("http://") || url.starts_with("https://") {
                        text_parts.push(format!("[Image: {url}]"));
                    }
                } else if ptype == "image" {
                    if let Some(src) = part.get("source") {
                        if let Some(b64) = src.get("data").and_then(Value::as_str) {
                            let mime = src
                                .get("media_type")
                                .and_then(Value::as_str)
                                .unwrap_or("image/png");
                            let fmt = mime.split('/').nth(1).unwrap_or(mime);
                            pending_images.push(json!({
                                "format": fmt,
                                "source": { "bytes": b64 }
                            }));
                        }
                    }
                } else if ptype == "tool_result" {
                    let tcid = part
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let res_text = match part.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Array(items)) => items
                            .iter()
                            .filter_map(|c| c.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    let is_err = part.get("is_error") == Some(&Value::Bool(true));
                    pending_tool_results.push(json!({
                        "toolUseId": tcid,
                        "status": if is_err { "error" } else { "success" },
                        "content": [{ "text": res_text }]
                    }));
                }
            }
            text_parts.join("\n")
        }
        _ => String::new(),
    }
}

fn value_to_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        None | Some(Value::Null) => String::new(),
        Some(other) => other.to_string(),
    }
}

fn append_turn_text(target: &mut Map<String, Value>, extra: &str) {
    if extra.is_empty() {
        return;
    }
    let existing = target
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let combined = if existing.is_empty() {
        extra.to_string()
    } else {
        format!("{existing}\n\n{extra}")
    };
    target.insert("content".into(), Value::String(combined));
}

fn tool_call_text(name: &str, input: Option<&Value>) -> String {
    let display_name = if name.is_empty() { "unknown" } else { name };
    let input_str = input
        .map(|v| v.to_string())
        .unwrap_or_else(|| "{}".to_string());
    format!("[Tool call: {display_name}({input_str})]")
}

fn tool_result_text(tr: &Value) -> String {
    let content = match tr.get("content") {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| {
                let t = value_to_text(p.get("text").or(Some(p)));
                if t.is_empty() {
                    None
                } else {
                    Some(t)
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => value_to_text(other),
    };
    let suffix = if tr.get("status").and_then(Value::as_str) == Some("error") {
        " (error)"
    } else {
        ""
    };
    format!("[Tool result{suffix}: {content}]")
}

fn clean_user_context(user_msg: &mut Map<String, Value>) {
    let remove_ctx = if let Some(ctx) = user_msg
        .get_mut("userInputMessageContext")
        .and_then(Value::as_object_mut)
    {
        if ctx
            .get("toolResults")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            ctx.remove("toolResults");
        }
        if ctx
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            ctx.remove("tools");
        }
        ctx.is_empty()
    } else {
        false
    };
    if remove_ctx {
        user_msg.remove("userInputMessageContext");
    }
}

fn reserve_tool_id(
    raw: &str,
    turn_index: usize,
    call_index: usize,
    name: &str,
    used_ids: &mut HashSet<String>,
) -> String {
    let sanitized: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let fallback = format!(
        "call_msg{turn_index}_tc{call_index}_{}",
        if name.is_empty() { "tool" } else { name }
    );
    let base = trim_code_points(
        if !sanitized.is_empty() {
            &sanitized
        } else {
            &fallback
        },
        KIRO_TOOL_ID_MAX_LENGTH,
    );
    let mut candidate = base.clone();
    let mut suffix = 2usize;
    while used_ids.contains(&candidate) {
        let tail = format!("_{suffix}");
        suffix += 1;
        let max_prefix = KIRO_TOOL_ID_MAX_LENGTH.saturating_sub(tail.len());
        candidate = format!("{}{}", trim_code_points(&base, max_prefix), tail);
    }
    used_ids.insert(candidate.clone());
    candidate
}

fn normalize_tool_input(input: Option<&Value>) -> Option<Value> {
    match input {
        None | Some(Value::Null) => Some(json!({})),
        Some(Value::Object(m)) => Some(Value::Object(m.clone())),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(Value::Object(m)) => Some(Value::Object(m)),
            _ => None,
        },
        _ => None,
    }
}

fn normalize_tool_result(tr: &Value) -> Value {
    let content: Vec<Value> = match tr.get("content") {
        Some(Value::Array(arr)) if !arr.is_empty() => arr
            .iter()
            .map(|p| json!({ "text": value_to_text(p.get("text").or(Some(p))) }))
            .collect(),
        other => vec![json!({ "text": value_to_text(other) })],
    };
    json!({
        "toolUseId": tr.get("toolUseId").and_then(Value::as_str).unwrap_or(""),
        "status": if tr.get("status").and_then(Value::as_str) == Some("error") { "error" } else { "success" },
        "content": content,
    })
}

fn merge_user_turn(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    if let Some(c) = source.get("content").and_then(Value::as_str) {
        append_turn_text(target, c);
    }
    if let Some(Value::Array(imgs)) = source.get("images") {
        if !imgs.is_empty() {
            let entry = target
                .entry("images".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                arr.extend(imgs.iter().cloned());
            }
        }
    }
    if let Some(Value::Array(trs)) = source
        .get("userInputMessageContext")
        .and_then(|c| c.get("toolResults"))
    {
        if !trs.is_empty() {
            let ctx = target
                .entry("userInputMessageContext".to_string())
                .or_insert_with(|| json!({}));
            if let Some(cobj) = ctx.as_object_mut() {
                let entry = cobj
                    .entry("toolResults".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if let Some(arr) = entry.as_array_mut() {
                    arr.extend(trs.iter().cloned());
                }
            }
        }
    }
}

fn merge_assistant_turn(target: &mut Map<String, Value>, source: &Map<String, Value>) {
    if let Some(c) = source.get("content").and_then(Value::as_str) {
        append_turn_text(target, c);
    }
    if let Some(Value::Array(tus)) = source.get("toolUses") {
        if !tus.is_empty() {
            let entry = target
                .entry("toolUses".to_string())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                arr.extend(tus.iter().cloned());
            }
        }
    }
}

fn validate_kiro_conversation(
    history: &[Value],
    current_message: &Value,
    tool_specs: &[Value],
) -> Vec<String> {
    let mut errors = Vec::new();
    let mut turns: Vec<&Value> = history.iter().collect();
    turns.push(current_message);
    let spec_names: HashSet<&str> = tool_specs
        .iter()
        .filter_map(|s| {
            s.get("toolSpecification")
                .and_then(|ts| ts.get("name"))
                .and_then(Value::as_str)
        })
        .collect();
    let mut used_ids: HashSet<String> = HashSet::new();

    for (index, turn) in turns.iter().enumerate() {
        let expected_user = index % 2 == 0;
        let is_user = turn.get("userInputMessage").is_some();
        if is_user != expected_user {
            errors.push(format!("role:{index}"));
        }
        if !is_user {
            let calls = turn
                .get("assistantResponseMessage")
                .and_then(|a| a.get("toolUses"))
                .and_then(Value::as_array);
            let next_results = turns
                .get(index + 1)
                .and_then(|t| t.get("userInputMessage"))
                .and_then(|u| u.get("userInputMessageContext"))
                .and_then(|c| c.get("toolResults"))
                .and_then(Value::as_array);
            let call_list = calls.map(Vec::as_slice).unwrap_or(&[]);
            let res_list = next_results.map(Vec::as_slice).unwrap_or(&[]);
            let res_ids: Vec<&str> = res_list
                .iter()
                .filter_map(|r| r.get("toolUseId").and_then(Value::as_str))
                .collect();
            if call_list.len() != res_list.len()
                || call_list.iter().any(|c| {
                    let cid = c.get("toolUseId").and_then(Value::as_str).unwrap_or("");
                    !res_ids.contains(&cid)
                })
            {
                errors.push(format!("pair:{index}"));
            }
            for call in call_list {
                let cid = call.get("toolUseId").and_then(Value::as_str).unwrap_or("");
                if cid.is_empty() || !used_ids.insert(cid.to_string()) {
                    errors.push(format!("id:{index}"));
                }
                let cname = call.get("name").and_then(Value::as_str).unwrap_or("");
                if !spec_names.contains(cname) {
                    errors.push(format!("spec:{index}"));
                }
            }
        } else if index == 0 {
            let has_leading = turn
                .get("userInputMessage")
                .and_then(|u| u.get("userInputMessageContext"))
                .and_then(|c| c.get("toolResults"))
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            if has_leading {
                errors.push("orphan:0".to_string());
            }
        }
    }
    let current_ok = current_message
        .get("userInputMessage")
        .and_then(|u| u.get("content"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    if !current_ok {
        errors.push("current".to_string());
    }
    errors
}

fn flatten_all_structured_tools(turns: &mut [Value]) {
    for turn in turns {
        if let Some(aobj) = turn
            .get_mut("assistantResponseMessage")
            .and_then(Value::as_object_mut)
        {
            if let Some(Value::Array(calls)) = aobj.remove("toolUses") {
                for call in calls {
                    let name = call
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    append_turn_text(aobj, &tool_call_text(name, call.get("input")));
                }
            }
        }
        if let Some(uobj) = turn
            .get_mut("userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let results = uobj
                .get_mut("userInputMessageContext")
                .and_then(Value::as_object_mut)
                .and_then(|ctx| ctx.remove("toolResults"));
            if let Some(Value::Array(trs)) = results {
                for tr in trs {
                    append_turn_text(uobj, &tool_result_text(&tr));
                }
            }
            clean_user_context(uobj);
        }
    }
}

/// Produce a strict Kiro conversation: alternating user/assistant turns, valid current user
/// message, adjacent one-to-one toolUse/toolResult pairs, and toolSpecs only on `currentMessage`
/// (`canonicalizeKiroConversation` in `open-sse/translator/concerns/kiroConversation.js`).
pub fn canonicalize_kiro_conversation(
    raw_turns: Vec<Value>,
    model_id: &str,
    tool_specs: &[Value],
    forward_name_map: &IndexMap<String, String>,
) -> Result<(Vec<Value>, Value), TranslateError> {
    let mut turns: Vec<Value> = Vec::new();
    for raw in raw_turns {
        let is_user = raw.get("userInputMessage").is_some();
        let is_assistant = raw.get("assistantResponseMessage").is_some();
        if is_user == is_assistant {
            continue;
        }
        if is_user {
            let can_merge = turns
                .last()
                .is_some_and(|prev| prev.get("userInputMessage").is_some());
            if can_merge {
                if let (Some(prev_u), Some(cur_u)) = (
                    turns
                        .last_mut()
                        .and_then(|p| p.get_mut("userInputMessage"))
                        .and_then(Value::as_object_mut),
                    raw.get("userInputMessage").and_then(Value::as_object),
                ) {
                    merge_user_turn(prev_u, cur_u);
                }
            } else {
                turns.push(raw);
            }
        } else {
            let can_merge = turns
                .last()
                .is_some_and(|prev| prev.get("assistantResponseMessage").is_some());
            if can_merge {
                if let (Some(prev_a), Some(cur_a)) = (
                    turns
                        .last_mut()
                        .and_then(|p| p.get_mut("assistantResponseMessage"))
                        .and_then(Value::as_object_mut),
                    raw.get("assistantResponseMessage")
                        .and_then(Value::as_object),
                ) {
                    merge_assistant_turn(prev_a, cur_a);
                }
            } else {
                turns.push(raw);
            }
        }
    }

    if turns
        .first()
        .is_some_and(|t| t.get("assistantResponseMessage").is_some())
    {
        turns.insert(
            0,
            json!({ "userInputMessage": { "content": KIRO_EMPTY_USER_PLACEHOLDER, "modelId": model_id } }),
        );
    }
    if turns.is_empty()
        || turns
            .last()
            .is_some_and(|t| t.get("assistantResponseMessage").is_some())
    {
        turns.push(
            json!({ "userInputMessage": { "content": KIRO_EMPTY_USER_PLACEHOLDER, "modelId": model_id } }),
        );
    }

    for turn in &mut turns {
        if let Some(uobj) = turn
            .get_mut("userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let has_tr = uobj
                .get("userInputMessageContext")
                .and_then(|c| c.get("toolResults"))
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let trimmed = value_to_text(uobj.get("content")).trim().to_string();
            let content = if trimmed.is_empty() {
                kiro_empty_user_content(has_tr).to_string()
            } else {
                trimmed
            };
            uobj.insert("content".into(), Value::String(content));
            if uobj
                .get("modelId")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                uobj.insert("modelId".into(), Value::String(model_id.to_string()));
            }
            if let Some(ctx) = uobj
                .get_mut("userInputMessageContext")
                .and_then(Value::as_object_mut)
            {
                ctx.remove("tools");
            }
        } else if let Some(aobj) = turn
            .get_mut("assistantResponseMessage")
            .and_then(Value::as_object_mut)
        {
            let trimmed = value_to_text(aobj.get("content")).trim().to_string();
            let content = if trimmed.is_empty() {
                "...".to_string()
            } else {
                trimmed
            };
            aobj.insert("content".into(), Value::String(content));
        }
    }

    let spec_names: HashSet<String> = tool_specs
        .iter()
        .filter_map(|s| {
            s.get("toolSpecification")
                .and_then(|ts| ts.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let mut used_ids: HashSet<String> = HashSet::new();

    // Index 0 leading orphan toolResults must be flattened
    if let Some(uobj) = turns
        .first_mut()
        .and_then(|t| t.get_mut("userInputMessage"))
        .and_then(Value::as_object_mut)
    {
        if let Some(Value::Array(leading)) = uobj
            .get_mut("userInputMessageContext")
            .and_then(Value::as_object_mut)
            .and_then(|c| c.remove("toolResults"))
        {
            for tr in leading {
                append_turn_text(uobj, &tool_result_text(&tr));
            }
            clean_user_context(uobj);
        }
    }

    // Reconcile every (assistant at 2k+1, next_user at 2k+2) pair
    let mut index = 0usize;
    while index + 2 < turns.len() {
        let (left, right) = turns.split_at_mut(index + 2);
        let assistant_opt = left
            .get_mut(index + 1)
            .and_then(|t| t.get_mut("assistantResponseMessage"))
            .and_then(Value::as_object_mut);
        let next_user_opt = right
            .first_mut()
            .and_then(|t| t.get_mut("userInputMessage"))
            .and_then(Value::as_object_mut);

        if let (Some(assistant), Some(user)) = (assistant_opt, next_user_opt) {
            let calls: Vec<Value> = assistant
                .get("toolUses")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = user
                .get("userInputMessageContext")
                .and_then(|c| c.get("toolResults"))
                .and_then(Value::as_array)
                .map(|arr| arr.iter().map(normalize_tool_result).collect())
                .unwrap_or_default();

            if calls.is_empty() {
                for r in &results {
                    append_turn_text(user, &tool_result_text(r));
                }
                if let Some(ctx) = user
                    .get_mut("userInputMessageContext")
                    .and_then(Value::as_object_mut)
                {
                    ctx.remove("toolResults");
                }
                clean_user_context(user);
            } else {
                // Match each result to the first unmatched call with the same toolUseId
                let mut matched_results: Vec<Option<Value>> = vec![None; calls.len()];
                let mut call_queues: HashMap<String, Vec<usize>> = HashMap::new();
                for (ci, call) in calls.iter().enumerate() {
                    let key = call
                        .get("toolUseId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    call_queues.entry(key).or_default().push(ci);
                }

                let mut orphan_results = Vec::new();
                for res in results {
                    let rid = res
                        .get("toolUseId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let slot = call_queues.get(&rid).and_then(|q| {
                        q.iter()
                            .copied()
                            .find(|&ci| matched_results.get(ci).is_some_and(Option::is_none))
                    });
                    if let Some(ci) = slot {
                        if let Some(entry) = matched_results.get_mut(ci) {
                            *entry = Some(res);
                        }
                    } else {
                        orphan_results.push(res);
                    }
                }

                let mut kept_calls = Vec::new();
                let mut kept_results = Vec::new();
                for (ci, call) in calls.iter().enumerate() {
                    let raw_name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    let mapped_name = forward_name_map
                        .get(raw_name)
                        .map(String::as_str)
                        .unwrap_or(raw_name);
                    let input_opt = normalize_tool_input(call.get("input"));
                    let res_opt = matched_results.get_mut(ci).and_then(Option::take);
                    let has_spec = spec_names.contains(mapped_name);
                    match (res_opt, input_opt) {
                        (Some(mut res), Some(input)) => {
                            if has_spec {
                                let key =
                                    call.get("toolUseId").and_then(Value::as_str).unwrap_or("");
                                let tid =
                                    reserve_tool_id(key, index + 1, ci, mapped_name, &mut used_ids);
                                kept_calls.push(json!({
                                    "toolUseId": tid,
                                    "name": mapped_name,
                                    "input": input,
                                }));
                                if let Some(robj) = res.as_object_mut() {
                                    robj.insert("toolUseId".into(), Value::String(tid));
                                }
                                kept_results.push(res);
                            } else {
                                append_turn_text(
                                    assistant,
                                    &tool_call_text(mapped_name, call.get("input")),
                                );
                                append_turn_text(user, &tool_result_text(&res));
                            }
                        }
                        (res_opt, _) => {
                            append_turn_text(
                                assistant,
                                &tool_call_text(mapped_name, call.get("input")),
                            );
                            if let Some(res) = res_opt {
                                append_turn_text(user, &tool_result_text(&res));
                            }
                        }
                    }
                }

                for orphan in orphan_results {
                    append_turn_text(user, &tool_result_text(&orphan));
                }

                if kept_calls.is_empty() {
                    assistant.remove("toolUses");
                } else {
                    assistant.insert("toolUses".into(), Value::Array(kept_calls));
                }
                if kept_results.is_empty() {
                    if let Some(ctx) = user
                        .get_mut("userInputMessageContext")
                        .and_then(Value::as_object_mut)
                    {
                        ctx.remove("toolResults");
                    }
                } else {
                    let ctx = user
                        .entry("userInputMessageContext".to_string())
                        .or_insert_with(|| json!({}));
                    if let Some(cobj) = ctx.as_object_mut() {
                        cobj.insert("toolResults".into(), Value::Array(kept_results));
                    }
                }
                clean_user_context(user);
            }
        }
        index += 2;
    }

    // Attach toolSpecs only on currentMessage (last turn)
    if let Some(last_u) = turns
        .last_mut()
        .and_then(|t| t.get_mut("userInputMessage"))
        .and_then(Value::as_object_mut)
    {
        if !tool_specs.is_empty() {
            let ctx = last_u
                .entry("userInputMessageContext".to_string())
                .or_insert_with(|| json!({}));
            if let Some(cobj) = ctx.as_object_mut() {
                cobj.insert("tools".into(), Value::Array(tool_specs.to_vec()));
            }
        }
        clean_user_context(last_u);
    }

    let mut current = turns.pop().unwrap_or_else(|| {
        json!({ "userInputMessage": { "content": KIRO_EMPTY_USER_PLACEHOLDER, "modelId": model_id } })
    });
    let mut errors = validate_kiro_conversation(&turns, &current, tool_specs);
    if !errors.is_empty() {
        turns.push(current);
        flatten_all_structured_tools(&mut turns);
        if let Some(last_u) = turns
            .last_mut()
            .and_then(|t| t.get_mut("userInputMessage"))
            .and_then(Value::as_object_mut)
        {
            if !tool_specs.is_empty() {
                let ctx = last_u
                    .entry("userInputMessageContext".to_string())
                    .or_insert_with(|| json!({}));
                if let Some(cobj) = ctx.as_object_mut() {
                    cobj.insert("tools".into(), Value::Array(tool_specs.to_vec()));
                }
            }
            clean_user_context(last_u);
        }
        current = turns.pop().unwrap_or_else(|| {
            json!({ "userInputMessage": { "content": KIRO_EMPTY_USER_PLACEHOLDER, "modelId": model_id } })
        });
        errors = validate_kiro_conversation(&turns, &current, tool_specs);
        if !errors.is_empty() {
            return Err(TranslateError::Invalid(format!(
                "Invalid Kiro conversation after repair: {}",
                errors.join(", ")
            )));
        }
    }

    Ok((turns, current))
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

    let model_intent = resolve_kiro_model_intent(model);
    let upstream_model = &model_intent.upstream;
    let thinking_body =
        apply_kiro_thinking_override(&body, model_intent.thinking_override.as_ref());
    let empty_headers = std::collections::BTreeMap::new();
    let raw_headers = ctx
        .credentials
        .as_deref()
        .map(|c| &c.raw_headers)
        .unwrap_or(&empty_headers);
    let thinking_budget =
        resolve_kiro_thinking_budget(&thinking_body, raw_headers, &model_intent.clean_model);
    let additional_fields =
        build_kiro_additional_model_request_fields(&thinking_body, upstream_model);
    let uses_native_gpt = uses_kiro_native_gpt_effort(&thinking_body, upstream_model);

    let (tool_specs, forward_map) = normalize_kiro_tool_specs(&tools);
    let mut reverse_map = IndexMap::new();
    for (orig, sanitized) in &forward_map {
        if orig != sanitized {
            reverse_map.insert(sanitized.clone(), orig.clone());
        }
    }

    // Build initial raw turns from OpenAI messages
    let mut raw_turns: Vec<Value> = Vec::new();
    let mut pending_user_content: Vec<String> = Vec::new();
    let mut pending_assistant_content: Vec<String> = Vec::new();
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let mut pending_images: Vec<Value> = Vec::new();
    let mut current_role: Option<&str> = None;

    // Top-level Claude-style `system` if present
    if let Some(sys) = body.get("system") {
        let mut dummy_img = Vec::new();
        let mut dummy_tr = Vec::new();
        let t = extract_text_and_images(Some(sys), &mut dummy_img, &mut dummy_tr);
        if !t.trim().is_empty() {
            pending_user_content.push(format!("<instructions>\n{t}\n</instructions>"));
            current_role = Some("user");
        }
    }

    let flush_pending = |current_role: &mut Option<&str>,
                         raw_turns: &mut Vec<Value>,
                         pending_user_content: &mut Vec<String>,
                         pending_assistant_content: &mut Vec<String>,
                         pending_tool_results: &mut Vec<Value>,
                         pending_images: &mut Vec<Value>| {
        match *current_role {
            Some("user") => {
                let joined = pending_user_content.join("\n\n");
                let trimmed = joined.trim();
                let content = if trimmed.is_empty() {
                    kiro_empty_user_content(!pending_tool_results.is_empty()).to_string()
                } else {
                    trimmed.to_string()
                };
                let mut uobj = Map::new();
                uobj.insert("content".into(), Value::String(content));
                uobj.insert("modelId".into(), Value::String(upstream_model.to_string()));
                if !pending_images.is_empty() {
                    uobj.insert(
                        "images".into(),
                        Value::Array(std::mem::take(pending_images)),
                    );
                }
                if !pending_tool_results.is_empty() {
                    uobj.insert(
                        "userInputMessageContext".into(),
                        json!({ "toolResults": std::mem::take(pending_tool_results) }),
                    );
                }
                raw_turns.push(json!({ "userInputMessage": Value::Object(uobj) }));
                pending_user_content.clear();
            }
            Some("assistant") => {
                let joined = pending_assistant_content.join("\n\n");
                let trimmed = joined.trim();
                let content = if trimmed.is_empty() {
                    "...".to_string()
                } else {
                    trimmed.to_string()
                };
                raw_turns.push(json!({ "assistantResponseMessage": { "content": content } }));
                pending_assistant_content.clear();
            }
            _ => {}
        }
        *current_role = None;
    };

    for msg in &messages {
        let orig_role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        let was_system = matches!(orig_role, "system" | "developer");
        let norm_role = if matches!(orig_role, "system" | "developer" | "tool") {
            "user"
        } else if orig_role == "assistant" {
            "assistant"
        } else {
            "user"
        };

        if current_role.is_some() && current_role != Some(norm_role) {
            flush_pending(
                &mut current_role,
                &mut raw_turns,
                &mut pending_user_content,
                &mut pending_assistant_content,
                &mut pending_tool_results,
                &mut pending_images,
            );
        }
        current_role = Some(norm_role);

        if norm_role == "user" {
            if orig_role == "tool" {
                let tcid = msg
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let content = value_to_text(msg.get("content"));
                let is_err = msg.get("is_error") == Some(&Value::Bool(true))
                    || msg.get("status").and_then(Value::as_str) == Some("error");
                pending_tool_results.push(json!({
                    "toolUseId": tcid,
                    "status": if is_err { "error" } else { "success" },
                    "content": [{ "text": content }]
                }));
            } else {
                let text = extract_text_and_images(
                    msg.get("content"),
                    &mut pending_images,
                    &mut pending_tool_results,
                );
                if !text.is_empty() {
                    if was_system {
                        pending_user_content
                            .push(format!("<instructions>\n{text}\n</instructions>"));
                    } else {
                        pending_user_content.push(text);
                    }
                }
            }
        } else {
            // Assistant turn
            let mut text_parts = Vec::new();
            let mut tool_uses = Vec::new();
            match msg.get("content") {
                Some(Value::String(s)) => {
                    if !s.trim().is_empty() {
                        text_parts.push(s.trim().to_string());
                    }
                }
                Some(Value::Array(blocks)) => {
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    if !t.trim().is_empty() {
                                        text_parts.push(t.trim().to_string());
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                                let mapped =
                                    forward_map.get(name).map(String::as_str).unwrap_or(name);
                                tool_uses.push(json!({
                                    "toolUseId": b.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                                    "name": mapped,
                                    "input": b.get("input").cloned().unwrap_or_else(|| json!({})),
                                }));
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
                if !tcs.is_empty() {
                    tool_uses.clear();
                    for tc in tcs {
                        let func = tc.get("function").unwrap_or(tc);
                        let raw_name = func.get("name").and_then(Value::as_str).unwrap_or("");
                        let mapped = forward_map
                            .get(raw_name)
                            .map(String::as_str)
                            .unwrap_or(raw_name);
                        let input = match func.get("arguments").or_else(|| tc.get("input")) {
                            Some(Value::String(s)) => {
                                serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                            }
                            Some(Value::Object(m)) => Value::Object(m.clone()),
                            _ => json!({}),
                        };
                        tool_uses.push(json!({
                            "toolUseId": tc.get("id").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
                            "name": mapped,
                            "input": input,
                        }));
                    }
                }
            }
            if !text_parts.is_empty() {
                pending_assistant_content.push(text_parts.join("\n"));
            }
            if !tool_uses.is_empty() {
                flush_pending(
                    &mut current_role,
                    &mut raw_turns,
                    &mut pending_user_content,
                    &mut pending_assistant_content,
                    &mut pending_tool_results,
                    &mut pending_images,
                );
                if let Some(aobj) = raw_turns
                    .last_mut()
                    .and_then(|t| t.get_mut("assistantResponseMessage"))
                    .and_then(Value::as_object_mut)
                {
                    aobj.insert("toolUses".into(), Value::Array(tool_uses));
                }
            }
        }
    }

    if current_role.is_some() {
        flush_pending(
            &mut current_role,
            &mut raw_turns,
            &mut pending_user_content,
            &mut pending_assistant_content,
            &mut pending_tool_results,
            &mut pending_images,
        );
    }

    // Build Kiro thinking/agentic/time content prefix for first user turn
    let mut prefix_parts = Vec::new();
    if let Some(budget) = thinking_budget {
        if !uses_native_gpt {
            prefix_parts.push(build_thinking_system_prefix(budget));
        }
    }
    if model_intent.agentic {
        prefix_parts.push(KIRO_AGENTIC_SYSTEM_PROMPT.to_string());
    }
    let timestamp = chrono::Utc::now().to_rfc3339();
    prefix_parts.push(format!("[Context: Current time is {timestamp}]"));
    let content_prefix = prefix_parts.join("\n\n");

    let (mut history, mut current_message) =
        canonicalize_kiro_conversation(raw_turns, upstream_model, &tool_specs, &forward_map)?;

    // Prepend content_prefix to the first user turn (history[0] or current_message)
    if !content_prefix.is_empty() {
        let first_user = history
            .iter_mut()
            .find(|t| t.get("userInputMessage").is_some())
            .unwrap_or(&mut current_message);
        if let Some(uobj) = first_user
            .get_mut("userInputMessage")
            .and_then(Value::as_object_mut)
        {
            let existing = uobj
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let combined = if existing.is_empty() {
                content_prefix
            } else {
                format!("{content_prefix}\n\n{existing}")
            };
            uobj.insert("content".into(), Value::String(combined));
        }
    }

    // Stamp `origin: "AI_EDITOR"` and `modelId` on currentMessage
    if let Some(uobj) = current_message
        .get_mut("userInputMessage")
        .and_then(Value::as_object_mut)
    {
        uobj.insert("modelId".into(), Value::String(upstream_model.to_string()));
        uobj.insert("origin".into(), Value::String("AI_EDITOR".to_string()));
    }

    let conversation_id = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.client_session_id.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut payload = Map::new();
    payload.insert(
        "conversationState".into(),
        json!({
            "chatTriggerType": "MANUAL",
            "conversationId": conversation_id,
            "currentMessage": current_message,
            "history": history,
        }),
    );

    let auth_method = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.psd_str("authMethod"))
        .unwrap_or("");
    let stored_arn = ctx
        .credentials
        .as_deref()
        .and_then(|c| c.psd_str("profileArn"));
    if let Some(profile_arn) = resolve_kiro_profile_arn(auth_method, stored_arn) {
        payload.insert("profileArn".into(), Value::String(profile_arn));
    }

    if let Some(fields) = additional_fields {
        payload.insert("additionalModelRequestFields".into(), fields);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Credentials;

    #[test]
    fn normalizes_kiro_model_ids_and_synthetic_suffixes() {
        assert_eq!(
            normalize_kiro_upstream_model_id("claude-sonnet-4-5-20250929"),
            "claude-sonnet-4.5"
        );
        assert_eq!(
            normalize_kiro_upstream_model_id("claude-opus-4-6-20260101"),
            "claude-opus-4.6"
        );
        assert_eq!(
            normalize_kiro_upstream_model_id("claude-haiku-4-5-20251001"),
            "claude-haiku-4.5"
        );
        let intent = resolve_kiro_model_intent("claude-sonnet-4.5-thinking-agentic");
        assert_eq!(intent.upstream, "claude-sonnet-4.5");
        assert!(intent.agentic);
        assert!(intent.thinking);
    }

    #[test]
    fn profile_arn_omitted_for_account_bound_auth_methods() {
        assert_eq!(resolve_kiro_profile_arn("api_key", None), None);
        assert_eq!(resolve_kiro_profile_arn("idc", None), None);
        assert_eq!(resolve_kiro_profile_arn("external_idp", None), None);
        assert_eq!(
            resolve_kiro_profile_arn(
                "idc",
                Some("arn:aws:codewhisperer:us-east-1:123:profile/ABC")
            ),
            Some("arn:aws:codewhisperer:us-east-1:123:profile/ABC".to_string())
        );
        assert_eq!(
            resolve_kiro_profile_arn("google", None),
            Some(KIRO_DEFAULT_SOCIAL_PROFILE_ARN.to_string())
        );
        assert_eq!(
            resolve_kiro_profile_arn("builder-id", None),
            Some(KIRO_DEFAULT_BUILDER_PROFILE_ARN.to_string())
        );
    }

    #[test]
    fn canonicalize_repairs_orphan_tool_results_and_injects_agentic_thinking() {
        let mut creds = Credentials::default();
        creds
            .provider_specific_data
            .insert("authMethod".into(), json!("api_key"));
        let mut ctx = RequestCtx::new(Some("kiro"));
        ctx.credentials = Some(&mut creds);

        let body = json!({
            "messages": [
                {"role": "tool", "tool_call_id": "orphan_1", "content": "dangling output"},
                {"role": "user", "content": "fix bug"},
                {
                    "role": "assistant",
                    "content": "calling",
                    "tool_calls": [
                        {"id": "tc_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}}
                    ]
                },
                {"role": "tool", "tool_call_id": "tc_1", "content": "fn main() {}"},
                {"role": "user", "content": "thanks"}
            ],
            "tools": [
                {"type": "function", "function": {"name": "read_file", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}, "additionalProperties": false}}}
            ],
            "output_config": { "effort": "high" }
        });

        let out = openai_to_kiro_request(
            "claude-sonnet-4-6-20260101-thinking-agentic",
            body,
            true,
            &mut ctx,
        )
        .unwrap();

        // api_key without explicit profileArn must NOT have profileArn
        assert!(out.get("profileArn").is_none());
        // Upstream model id normalized
        assert_eq!(
            out["conversationState"]["currentMessage"]["userInputMessage"]["modelId"],
            "claude-sonnet-4.6"
        );
        // Native effort fields set for Claude 4.6
        assert_eq!(
            out["additionalModelRequestFields"]["output_config"]["effort"],
            "high"
        );
        // Agentic + thinking prefix injected on first user turn
        let first_content = out["conversationState"]["history"][0]["userInputMessage"]["content"]
            .as_str()
            .unwrap();
        assert!(first_content.contains("<thinking_mode>enabled</thinking_mode>"));
        assert!(first_content.contains("CHUNKED WRITE PROTOCOL"));
        // Leading orphan tool result was flattened to text, not left in userInputMessageContext
        assert!(first_content.contains("[Tool result: dangling output]"));
        assert!(out["conversationState"]["history"][0]["userInputMessage"]
            .get("userInputMessageContext")
            .is_none());
        // Paired toolUse / toolResult preserved cleanly
        let current_trs = out["conversationState"]["currentMessage"]["userInputMessage"]
            ["userInputMessageContext"]["toolResults"]
            .as_array()
            .unwrap();
        assert_eq!(current_trs.len(), 1);
        assert_eq!(current_trs[0]["toolUseId"], "tc_1");
    }
}

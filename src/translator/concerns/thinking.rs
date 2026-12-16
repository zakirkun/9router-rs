//! Thinking / reasoning config normalisation
//! (reference: `open-sse/translator/concerns/thinking.js`,
//! `open-sse/translator/concerns/thinkingUnified.js`).
//!
//! OWNER: translator agent "pipeline".

use crate::formats::Format;
use crate::registry::capabilities::{
    get_capabilities_for_model, get_thinking_levels, Capabilities, ThinkingRange,
};
use crate::registry::{is_openai_compatible, transport};
use crate::translator::concerns::truthy;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

/// Discrete effort levels, ordered low → high (`EFFORT_LEVELS`).
pub const EFFORT_LEVELS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

/// Normalized thinking mode (`{ mode, budget?, level? }` in JS `thinkingUnified.js`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThinkingMode {
    None,
    Auto,
    Level(String),
    Budget(i64),
}

impl Default for ThinkingMode {
    fn default() -> Self {
        Self::Auto
    }
}

/// Thinking intent captured from the original (pre-translation) body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ThinkingIntent {
    pub mode: ThinkingMode,
    /// Optional Anthropic `thinking.display` (`"summarized"` | `"omitted"`).
    pub display: Option<String>,
}

impl ThinkingIntent {
    pub fn none() -> Self {
        Self {
            mode: ThinkingMode::None,
            display: None,
        }
    }

    pub fn auto() -> Self {
        Self {
            mode: ThinkingMode::Auto,
            display: None,
        }
    }

    pub fn level(level: impl Into<String>) -> Self {
        Self {
            mode: ThinkingMode::Level(level.into()),
            display: None,
        }
    }

    pub fn budget(budget: i64) -> Self {
        Self {
            mode: ThinkingMode::Budget(budget),
            display: None,
        }
    }

    /// Short display label for logs (e.g. `high`, `8192`, `auto`, `none`).
    pub fn label(&self) -> String {
        match &self.mode {
            ThinkingMode::None => "none".to_string(),
            ThinkingMode::Auto => "auto".to_string(),
            ThinkingMode::Level(l) => l.clone(),
            ThinkingMode::Budget(b) => b.to_string(),
        }
    }
}

/// `LEVEL_TO_BUDGET` / `effortToBudget(effort)`: returns `budget_tokens` for a known level.
pub fn effort_to_budget(effort: &str) -> Option<i64> {
    if effort.is_empty() {
        return None;
    }
    match effort.to_lowercase().as_str() {
        "none" => Some(0),
        "minimal" => Some(512),
        "low" => Some(1024),
        "medium" => Some(8192),
        "high" => Some(24576),
        "xhigh" => Some(32768),
        "max" => Some(128000),
        _ => None,
    }
}

/// `effortToThinkingLevel(effort)` (OpenAI effort → Gemini thinkingLevel).
pub fn effort_to_thinking_level(effort: &str) -> String {
    let e = effort.to_lowercase();
    let e = e.trim();
    if e == "none" || e == "off" {
        return "minimal".to_string();
    }
    if e == "max" {
        return "high".to_string();
    }
    e.to_string()
}

/// `budgetToLevel(budget)`: numeric budget → nearest discrete effort level.
pub fn budget_to_level(budget: i64) -> Option<&'static str> {
    if budget <= 0 {
        return None;
    }
    if budget <= 768 {
        Some("minimal")
    } else if budget <= 4096 {
        Some("low")
    } else if budget <= 16384 {
        Some("medium")
    } else if budget <= 28672 {
        Some("high")
    } else if budget <= 80384 {
        Some("xhigh")
    } else {
        Some("max")
    }
}

/// `budgetToEffort(budget)` (Gemini numeric thinkingBudget → OpenAI reasoning_effort).
pub fn budget_to_effort(budget: i64) -> Option<&'static str> {
    if budget <= 0 {
        return None;
    }
    if budget <= 2048 {
        Some("low")
    } else if budget <= 16384 {
        Some("medium")
    } else {
        Some("high")
    }
}

/// `stripThinkingSuffix(model)`: remove a trailing `(value)` override.
pub fn strip_thinking_suffix(model: &str) -> String {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^(.*)\([^()]+\)\s*$").ok());
    if let Some(re) = RE.as_ref() {
        if let Some(caps) = re.captures(model) {
            if let Some(base) = caps.get(1) {
                return base.as_str().trim().to_string();
            }
        }
    }
    model.to_string()
}

/// `parseSuffix(model)` → `(clean_model, override)`.
pub fn parse_suffix(model: &str) -> (String, Option<ThinkingIntent>) {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^(.*)\(([^()]+)\)\s*$").ok());
    let Some(caps) = RE.as_ref().and_then(|re| re.captures(model)) else {
        return (model.to_string(), None);
    };
    let clean_model = caps
        .get(1)
        .map(|m| m.as_str().trim().to_string())
        .unwrap_or_else(|| model.to_string());
    let raw = caps
        .get(2)
        .map(|m| m.as_str().trim().to_lowercase())
        .unwrap_or_default();

    if raw == "none" || raw == "off" {
        return (clean_model, Some(ThinkingIntent::none()));
    }
    if raw == "auto" {
        return (clean_model, Some(ThinkingIntent::auto()));
    }
    if raw == "ultra" {
        return (clean_model, Some(ThinkingIntent::level(raw)));
    }
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        if let Ok(budget) = raw.parse::<i64>() {
            return (clean_model, Some(ThinkingIntent::budget(budget)));
        }
    }
    if effort_to_budget(&raw).is_some() {
        return (clean_model, Some(ThinkingIntent::level(raw)));
    }
    (clean_model, None)
}

/// JS `Number(value)` coercion returning finite `f64` (matching `Number.isFinite(Number(v))`).
fn js_finite_number(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Null => Some(0.0),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(0.0)
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        Value::Array(_) | Value::Object(_) => None,
    }
}

/// Structured `extractThinking(body)` returning [`ThinkingIntent`].
pub fn extract_thinking_intent(body: &Value) -> Option<ThinkingIntent> {
    let obj = body.as_object()?;

    // 1. Claude output_config.effort (explicit) — priority over adaptive thinking
    if let Some(oc) = obj
        .get("output_config")
        .and_then(Value::as_object)
        .and_then(|o| o.get("effort"))
        .and_then(Value::as_str)
    {
        if !oc.is_empty() {
            let e = oc.to_lowercase();
            if e == "none" || e == "off" {
                return Some(ThinkingIntent::none());
            }
            if e == "auto" {
                return Some(ThinkingIntent::auto());
            }
            return Some(ThinkingIntent::level(e));
        }
    }

    // 2. OpenAI chat / Responses shape (`body.reasoning_effort ?? body.reasoning?.effort`)
    let effort_val = match obj.get("reasoning_effort") {
        Some(v) if !v.is_null() => Some(v),
        _ => obj
            .get("reasoning")
            .and_then(Value::as_object)
            .and_then(|r| r.get("effort")),
    };
    if let Some(effort) = effort_val.and_then(Value::as_str) {
        if !effort.is_empty() {
            let e = effort.to_lowercase();
            if e == "none" || e == "off" {
                return Some(ThinkingIntent::none());
            }
            if e == "auto" {
                return Some(ThinkingIntent::auto());
            }
            return Some(ThinkingIntent::level(e));
        }
    }

    // 3. Claude shape (`body.thinking`)
    if let Some(t) = obj.get("thinking").and_then(Value::as_object) {
        let kind = t.get("type").and_then(Value::as_str);
        if kind == Some("disabled") {
            return Some(ThinkingIntent::none());
        }
        if matches!(kind, Some("adaptive") | Some("enabled")) {
            if let Some(b) = js_finite_number(t.get("budget_tokens")) {
                if b > 0.0 {
                    return Some(ThinkingIntent::budget(b as i64));
                }
            }
            return Some(ThinkingIntent::auto());
        }
    }

    // 4. Gemini shape (top-level, generationConfig, or request envelope)
    let tc = obj
        .get("thinkingConfig")
        .filter(|v| truthy(Some(v)))
        .or_else(|| {
            obj.get("generationConfig")
                .and_then(Value::as_object)
                .and_then(|g| g.get("thinkingConfig"))
                .filter(|v| truthy(Some(v)))
        })
        .or_else(|| {
            obj.get("request")
                .and_then(Value::as_object)
                .and_then(|r| r.get("generationConfig"))
                .and_then(Value::as_object)
                .and_then(|g| g.get("thinkingConfig"))
                .filter(|v| truthy(Some(v)))
        })
        .and_then(Value::as_object);
    if let Some(tc) = tc {
        if let Some(tl) = tc.get("thinkingLevel").and_then(Value::as_str) {
            return Some(ThinkingIntent::level(tl.to_lowercase()));
        }
        if let Some(tb) = js_finite_number(tc.get("thinkingBudget")) {
            if tb == 0.0 {
                return Some(ThinkingIntent::none());
            }
            if tb < 0.0 {
                return Some(ThinkingIntent::auto());
            }
            return Some(ThinkingIntent::budget(tb as i64));
        }
    }

    // 5. Qwen shape (`enable_thinking` / `thinking_budget`)
    if obj.get("enable_thinking") == Some(&Value::Bool(false)) {
        return Some(ThinkingIntent::none());
    }
    if obj.get("enable_thinking") == Some(&Value::Bool(true)) {
        if let Some(tb) = js_finite_number(obj.get("thinking_budget")) {
            if tb > 0.0 {
                return Some(ThinkingIntent::budget(tb as i64));
            }
        }
        return Some(ThinkingIntent::auto());
    }

    None
}

/// `extractThinking(body)` → short label for logs (e.g. `high`, `8192`, `auto`, `none`).
pub fn extract_thinking(body: &Value) -> Option<String> {
    extract_thinking_intent(body).map(|i| i.label())
}

fn openai_thinking_display(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    if let Some(r) = obj.get("reasoning") {
        if r.is_object() || r.is_array() {
            let summary = r.get("summary").and_then(Value::as_str);
            return match summary {
                Some(s) if !s.is_empty() && s != "none" => Some("summarized".to_string()),
                _ => None,
            };
        }
    }
    if obj.get("reasoning_effort").is_some_and(Value::is_string) {
        return Some("summarized".to_string());
    }
    None
}

/// `captureThinking(body)`: capture thinking intent + OpenAI display preference
/// before format translation strips/renames the fields.
pub fn capture_thinking(body: &Value) -> Option<ThinkingIntent> {
    let mut cfg = extract_thinking_intent(body)?;
    if cfg.mode == ThinkingMode::None {
        return Some(cfg);
    }
    if let Some(display) = openai_thinking_display(body) {
        cfg.display = Some(display);
    }
    Some(cfg)
}

fn is_native_only_format(fmt: &str) -> bool {
    matches!(
        fmt,
        "gemini-level" | "gemini-budget" | "claude-budget" | "claude-adaptive" | "kiro"
    )
}

fn format_to_native(target: Format) -> &'static str {
    match target {
        Format::OpenAi | Format::OpenAiResponses | Format::OpenAiResponse | Format::Codex => {
            "openai"
        }
        Format::Claude => "claude-budget",
        Format::Gemini | Format::GeminiCli | Format::Vertex | Format::Antigravity => {
            "gemini-budget"
        }
        Format::Kiro => "kiro",
        Format::CommandCode => "commandcode",
        _ => "openai",
    }
}

fn resolve_format(target: Format, model: &str, provider: Option<&str>) -> String {
    if target == Format::CommandCode {
        return "commandcode".to_string();
    }
    if let Some(p) = provider.filter(|p| !p.is_empty()) {
        if let Some(t) = transport(p) {
            let target_str = target.as_str();
            if let Some(tf) = t
                .transports
                .iter()
                .find(|entry| entry.get("format").and_then(Value::as_str) == Some(target_str))
                .and_then(|entry| entry.get("thinkingFormat"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return tf.to_string();
            }
            if let Some(pf) = t.thinking_format.as_deref().filter(|s| !s.is_empty()) {
                return pf.to_string();
            }
        }
    }
    let caps = get_capabilities_for_model(provider.unwrap_or(""), model);
    if target == Format::Antigravity {
        if caps.thinking_format.as_deref() == Some("claude-adaptive") {
            return "gemini-level".to_string();
        }
        if caps.thinking_format.as_deref() == Some("claude-budget") {
            return "gemini-budget".to_string();
        }
    }
    let is_openai_wire = target == Format::OpenAi || target == Format::OpenAiResponses;
    if let Some(tf) = caps.thinking_format.as_deref().filter(|s| !s.is_empty()) {
        if !(is_openai_wire && is_native_only_format(tf)) {
            return tf.to_string();
        }
    }
    format_to_native(target).to_string()
}

fn to_budget(cfg: &ThinkingIntent, range: Option<ThinkingRange>) -> Option<i64> {
    let mut budget = match &cfg.mode {
        ThinkingMode::Budget(b) => *b,
        ThinkingMode::Level(l) => effort_to_budget(l)?,
        ThinkingMode::Auto => return Some(-1),
        ThinkingMode::None => return None,
    };
    if let Some(r) = range {
        if let Some(min) = r.min {
            if budget < min {
                budget = min;
            }
        }
        if let Some(max) = r.max {
            if budget > max {
                budget = max;
            }
        }
    }
    Some(budget)
}

fn to_level(cfg: &ThinkingIntent) -> Option<String> {
    match &cfg.mode {
        ThinkingMode::Level(l) => Some(l.clone()),
        ThinkingMode::Budget(b) => Some(budget_to_level(*b).unwrap_or("medium").to_string()),
        ThinkingMode::Auto => Some("auto".to_string()),
        ThinkingMode::None => None,
    }
}

fn has_level(supported: Option<&[String]>, needle: &str) -> bool {
    supported.is_some_and(|levels| levels.iter().any(|l| l == needle))
}

fn normalize_openai_level(level: &str, supported: Option<&[String]>) -> String {
    if level != "max" && level != "ultra" {
        return level.to_string();
    }
    if has_level(supported, level) {
        return level.to_string();
    }
    if level == "ultra" && has_level(supported, "max") {
        return "max".to_string();
    }
    "xhigh".to_string()
}

fn to_gemini_thinking_level(cfg: &ThinkingIntent, supported: Option<&[String]>) -> String {
    let raw = if cfg.mode == ThinkingMode::Auto {
        "high".to_string()
    } else {
        to_level(cfg)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "high".to_string())
            .to_lowercase()
    };
    let level = if raw == "ultra" {
        "max".to_string()
    } else {
        raw
    };
    if let Some(levels) = supported.filter(|s| !s.is_empty()) {
        if levels.iter().any(|l| l == &level) {
            return level;
        }
        if level == "max" && levels.iter().any(|l| l == "xhigh") {
            return "xhigh".to_string();
        }
        if (level == "max" || level == "xhigh") && levels.iter().any(|l| l == "high") {
            return "high".to_string();
        }
    }
    effort_to_thinking_level(&level)
}

fn to_kimi_reasoning_effort(cfg: &ThinkingIntent) -> Option<String> {
    let level = to_level(cfg)?;
    match level.as_str() {
        "auto" => Some("high".to_string()),
        "minimal" => Some("low".to_string()),
        "xhigh" => Some("max".to_string()),
        "low" | "medium" | "high" | "max" => Some(level),
        _ => None,
    }
}

fn gemini_budget_output_floor(budget: i64) -> i64 {
    if budget == -1 {
        return 32_768;
    }
    if budget <= 1024 {
        8_192
    } else if budget <= 8192 {
        16_384
    } else if budget <= 24576 {
        32_768
    } else {
        65_535
    }
}

fn gemini_level_output_floor(level: &str) -> i64 {
    match level {
        "minimal" => 4_096,
        "low" => 8_192,
        "medium" => 16_384,
        "high" => 65_535,
        _ => 65_535,
    }
}

fn get_gemini_generation_config(body: &mut Map<String, Value>) -> Option<&mut Map<String, Value>> {
    let target = if body.get("request").is_some_and(Value::is_object) {
        body.get_mut("request").and_then(Value::as_object_mut)?
    } else {
        body
    };
    if !target.get("generationConfig").is_some_and(Value::is_object) {
        target.insert("generationConfig".to_string(), Value::Object(Map::new()));
    }
    target
        .get_mut("generationConfig")
        .and_then(Value::as_object_mut)
}

fn set_gemini_thinking(body: &mut Map<String, Value>, tc: Value) {
    if let Some(gc) = get_gemini_generation_config(body) {
        gc.insert("thinkingConfig".to_string(), tc);
    }
}

fn ensure_gemini_output_floor(body: &mut Map<String, Value>, floor: i64, caps: &Capabilities) {
    let cap = caps.max_output_tokens.unwrap_or(floor);
    let target = floor.min(cap);
    let Some(gc) = get_gemini_generation_config(body) else {
        return;
    };
    let current = js_finite_number(gc.get("maxOutputTokens"));
    if current.is_none_or(|c| c < target as f64) {
        gc.insert("maxOutputTokens".to_string(), json!(target));
    }
}

fn strip_all(body: &mut Map<String, Value>) {
    body.shift_remove("thinking");
    body.shift_remove("reasoning_effort");
    body.shift_remove("reasoning");
    body.shift_remove("thinkingConfig");
    body.shift_remove("enable_thinking");
    body.shift_remove("thinking_budget");
    body.shift_remove("output_config");
    if let Some(Value::Object(gc)) = body.get_mut("generationConfig") {
        gc.shift_remove("thinkingConfig");
    }
    if let Some(Value::Object(req)) = body.get_mut("request") {
        if let Some(Value::Object(gc)) = req.get_mut("generationConfig") {
            gc.shift_remove("thinkingConfig");
        }
    }
    if let Some(Value::Object(params)) = body.get_mut("params") {
        params.shift_remove("reasoning_effort");
        params.shift_remove("thinking");
    }
}

#[allow(clippy::too_many_arguments)] // Mirrors reference JS applyFormat() parameter list 1:1.
fn apply_format(
    fmt: &str,
    body: &mut Map<String, Value>,
    cfg: &ThinkingIntent,
    caps: &Capabilities,
    supported_levels: Option<&[String]>,
    display: Option<&str>,
    model: &str,
    budget_passthrough: bool,
) {
    let none = cfg.mode == ThinkingMode::None;
    let can_disable = caps.thinking_can_disable != Some(false);
    let eff = if none && !can_disable {
        ThinkingIntent::level("minimal")
    } else {
        cfg.clone()
    };

    match fmt {
        "openai" => {
            if none && can_disable {
                body.insert("reasoning_effort".to_string(), json!("none"));
                return;
            }
            if let Some(level) = to_level(&eff) {
                body.insert(
                    "reasoning_effort".to_string(),
                    json!(normalize_openai_level(&level, supported_levels)),
                );
            }
        }
        "openai-responses" => {
            if none && can_disable {
                body.shift_remove("reasoning");
                return;
            }
            if let Some(level) = to_level(&eff) {
                let mut current = body
                    .get("reasoning")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                current.insert(
                    "effort".to_string(),
                    json!(normalize_openai_level(&level, supported_levels)),
                );
                if !truthy(current.get("summary")) {
                    current.insert("summary".to_string(), json!("auto"));
                }
                body.insert("reasoning".to_string(), Value::Object(current));
            }
            body.shift_remove("reasoning_effort");
        }
        "claude-adaptive" => {
            if none && can_disable {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            }
            let level = to_level(&eff);
            if can_disable {
                let mut t = Map::new();
                t.insert("type".to_string(), json!("adaptive"));
                if let Some(d) = display {
                    t.insert("display".to_string(), json!(d));
                }
                body.insert("thinking".to_string(), Value::Object(t));
            } else if let Some(d) = display.filter(|_| {
                level.as_deref() != Some("minimal") && model.to_lowercase().contains("claude")
            }) {
                body.insert(
                    "thinking".to_string(),
                    json!({ "type": "adaptive", "display": d }),
                );
            } else {
                body.shift_remove("thinking");
            }
            let out_effort = match level.as_deref() {
                Some("auto") => Some("high"),
                Some("minimal") => Some("low"),
                Some("xhigh") if !has_level(supported_levels, "xhigh") => Some("high"),
                other => other,
            };
            body.insert("output_config".to_string(), json!({ "effort": out_effort }));
        }
        "claude-budget" => {
            if none && can_disable {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            }
            let budget = to_budget(&eff, caps.thinking_range);
            let mut t = Map::new();
            t.insert("type".to_string(), json!("enabled"));
            if budget != Some(-1) {
                let b = budget.filter(|&v| v != 0).unwrap_or(8192);
                t.insert("budget_tokens".to_string(), json!(b));
            }
            if let Some(d) = display {
                t.insert("display".to_string(), json!(d));
            }
            body.insert("thinking".to_string(), Value::Object(t));
        }
        "gemini-level" => {
            let mut level = if none {
                "minimal".to_string()
            } else {
                to_gemini_thinking_level(&eff, supported_levels)
            };
            if let Some(levels) = supported_levels.filter(|s| !s.is_empty()) {
                if let Some(lowest) = levels.iter().find(|l| l.as_str() != "none") {
                    if !levels.iter().any(|l| l == &level) {
                        level = lowest.clone();
                    }
                }
            }
            let include_thoughts = level != "minimal";
            set_gemini_thinking(
                body,
                json!({ "thinkingLevel": level, "includeThoughts": include_thoughts }),
            );
            ensure_gemini_output_floor(body, gemini_level_output_floor(&level), caps);
        }
        "gemini-budget" => {
            if none && can_disable {
                set_gemini_thinking(
                    body,
                    json!({ "thinkingBudget": 0, "includeThoughts": false }),
                );
                return;
            }
            let budget = to_budget(&eff, caps.thinking_range).unwrap_or(-1);
            set_gemini_thinking(
                body,
                json!({ "thinkingBudget": budget, "includeThoughts": true }),
            );
            ensure_gemini_output_floor(body, gemini_budget_output_floor(budget), caps);
        }
        "zai" => {
            if none && can_disable {
                body.insert("enable_thinking".to_string(), json!(false));
                body.shift_remove("thinking");
                return;
            }
            body.insert("thinking".to_string(), json!({ "type": "enabled" }));
            if caps.thinking_effort_supported {
                let zai_lvl = to_level(&eff);
                let effort = match zai_lvl.as_deref() {
                    Some("low") | Some("minimal") => "low",
                    Some("high") | Some("medium") => "high",
                    _ => "max",
                };
                body.insert("reasoning_effort".to_string(), json!(effort));
            }
        }
        "qwen" => {
            if none && can_disable {
                body.insert("enable_thinking".to_string(), json!(false));
                return;
            }
            body.insert("enable_thinking".to_string(), json!(true));
            if let Some(budget) = to_budget(&eff, caps.thinking_range) {
                if budget > 0 {
                    body.insert("thinking_budget".to_string(), json!(budget));
                }
            }
        }
        "deepseek" => {
            if none && can_disable {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            }
            let thinking_val = match cfg.mode {
                ThinkingMode::Budget(b) if budget_passthrough && b > 0 => {
                    json!({ "type": "enabled", "budget_tokens": b })
                }
                _ => json!({ "type": "enabled" }),
            };
            body.insert("thinking".to_string(), thinking_val);

            let level = to_level(&eff);
            let want = if matches!(level.as_deref(), Some("xhigh") | Some("max")) {
                "max"
            } else if matches!(level.as_deref(), Some("low") | Some("minimal"))
                && has_level(supported_levels, "low")
            {
                "low"
            } else {
                "high"
            };
            let final_effort = if want == "max"
                && supported_levels.is_some()
                && !has_level(supported_levels, "max")
            {
                "high"
            } else {
                want
            };
            body.insert("reasoning_effort".to_string(), json!(final_effort));
        }
        "kimi" => {
            if none && can_disable {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            }
            if let Some(effort) = to_kimi_reasoning_effort(&eff) {
                body.insert("reasoning_effort".to_string(), json!(effort));
            }
        }
        "minimax" => {
            let kind = if none && can_disable {
                "disabled"
            } else {
                "adaptive"
            };
            body.insert("thinking".to_string(), json!({ "type": kind }));
        }
        "hunyuan" => {
            if none && can_disable {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            }
            let budget = to_budget(&eff, caps.thinking_range);
            let val = if budget == Some(-1) {
                json!({ "type": "enabled" })
            } else {
                json!({ "type": "enabled", "budget_tokens": budget.filter(|&b| b != 0).unwrap_or(8192) })
            };
            body.insert("thinking".to_string(), val);
        }
        "step" => {
            if none && can_disable {
                return;
            }
            if let Some(level) = to_level(&eff) {
                let v = if level == "xhigh" || level == "max" {
                    "high"
                } else {
                    level.as_str()
                };
                body.insert("reasoning_effort".to_string(), json!(v));
            }
        }
        "nous" => {
            if none && can_disable {
                return;
            }
            let level = if eff.mode == ThinkingMode::Auto {
                Some("medium".to_string())
            } else {
                to_level(&eff)
            };
            let mut r = Map::new();
            r.insert("enabled".to_string(), json!(true));
            if let Some(l) = level {
                r.insert("effort".to_string(), json!(l));
            }
            body.insert("reasoning".to_string(), Value::Object(r));
        }
        "tokenrouter" => {
            if none || eff.mode == ThinkingMode::Auto {
                return;
            }
            if let Some(level) = to_level(&eff) {
                body.insert("reasoning_effort".to_string(), json!(level));
            }
        }
        "kiro" => {}
        "commandcode" => {
            if !body.get("params").is_some_and(Value::is_object) {
                body.insert("params".to_string(), Value::Object(Map::new()));
            }
            if let Some(Value::Object(params)) = body.get_mut("params") {
                if none && can_disable {
                    params.shift_remove("reasoning_effort");
                    return;
                }
                let raw_level = to_level(&eff);
                let level = match raw_level.as_deref() {
                    Some("auto") => Some("high"),
                    Some("minimal") => Some("low"),
                    other => other,
                };
                if let Some(lvl) = level
                    .filter(|l| matches!(*l, "off" | "low" | "medium" | "high" | "xhigh" | "max"))
                {
                    params.insert("reasoning_effort".to_string(), json!(lvl));
                }
            }
        }
        _ => {}
    }
}

/// `applyThinking(targetFormat, model, body, provider, intent)`:
/// normalize thinking in place for the resolved target format.
pub fn apply_thinking(
    target: Format,
    model: &str,
    body: &mut Value,
    provider: Option<&str>,
    intent: Option<&ThinkingIntent>,
) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };

    let (clean_model, override_cfg) = parse_suffix(model);
    let extracted = if override_cfg.is_none() && intent.is_none() {
        extract_thinking_intent(&Value::Object(obj.clone()))
    } else {
        None
    };
    let cfg = override_cfg
        .as_ref()
        .or(intent)
        .or(extracted.as_ref())
        .cloned();

    let caps = get_capabilities_for_model(provider.unwrap_or(""), &clean_model);
    if !caps.reasoning {
        strip_all(obj);
        return;
    }
    let Some(cfg) = cfg else {
        return;
    };

    let fmt = resolve_format(target, &clean_model, provider);
    let supported_levels = get_thinking_levels(provider, &clean_model);

    // Body's explicit thinking.display (if string) wins over captured intent display.
    let display = match obj
        .get("thinking")
        .and_then(Value::as_object)
        .and_then(|t| t.get("display"))
        .and_then(Value::as_str)
    {
        Some(s) => (!s.is_empty()).then(|| s.to_string()),
        None => intent
            .and_then(|i| i.display.clone())
            .filter(|s| !s.is_empty()),
    };

    strip_all(obj);
    apply_format(
        &fmt,
        obj,
        &cfg,
        &caps,
        supported_levels.as_deref(),
        display.as_deref(),
        &clean_model,
        provider.is_some_and(is_openai_compatible),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_and_effort_maps() {
        assert_eq!(effort_to_budget("none"), Some(0));
        assert_eq!(effort_to_budget("minimal"), Some(512));
        assert_eq!(effort_to_budget("low"), Some(1024));
        assert_eq!(effort_to_budget("medium"), Some(8192));
        assert_eq!(effort_to_budget("high"), Some(24576));
        assert_eq!(effort_to_budget("xhigh"), Some(32768));
        assert_eq!(effort_to_budget("max"), Some(128000));
        assert_eq!(effort_to_budget("bogus"), None);

        assert_eq!(budget_to_level(0), None);
        assert_eq!(budget_to_level(512), Some("minimal"));
        assert_eq!(budget_to_level(4096), Some("low"));
        assert_eq!(budget_to_level(16384), Some("medium"));
        assert_eq!(budget_to_level(28672), Some("high"));
        assert_eq!(budget_to_level(80384), Some("xhigh"));
        assert_eq!(budget_to_level(80385), Some("max"));
        assert_eq!(budget_to_level(98304), Some("max"));

        assert_eq!(effort_to_thinking_level("none"), "minimal");
        assert_eq!(effort_to_thinking_level("off"), "minimal");
        assert_eq!(effort_to_thinking_level("max"), "high");
        assert_eq!(effort_to_thinking_level("xhigh"), "xhigh");
    }

    #[test]
    fn suffix_parsing_and_stripping() {
        assert_eq!(strip_thinking_suffix("gpt-5(high)"), "gpt-5");
        assert_eq!(strip_thinking_suffix("  gpt-5 (high)  "), "gpt-5");
        assert_eq!(strip_thinking_suffix("gpt-5"), "gpt-5");

        assert_eq!(
            parse_suffix("gpt-5(high)"),
            ("gpt-5".into(), Some(ThinkingIntent::level("high")))
        );
        assert_eq!(
            parse_suffix("gpt-5(8192)"),
            ("gpt-5".into(), Some(ThinkingIntent::budget(8192)))
        );
        assert_eq!(
            parse_suffix("gpt-5(none)"),
            ("gpt-5".into(), Some(ThinkingIntent::none()))
        );
        assert_eq!(
            parse_suffix("gpt-5(ultra)"),
            ("gpt-5".into(), Some(ThinkingIntent::level("ultra")))
        );
        assert_eq!(parse_suffix("gpt-5(weird)"), ("gpt-5".into(), None));
    }

    #[test]
    fn capture_and_extract_shapes() {
        let cap = capture_thinking(&json!({"reasoning_effort": "high"})).unwrap();
        assert_eq!(cap.mode, ThinkingMode::Level("high".into()));
        assert_eq!(cap.display.as_deref(), Some("summarized"));

        let cap_none = capture_thinking(&json!({"reasoning_effort": "none"})).unwrap();
        assert_eq!(cap_none.mode, ThinkingMode::None);
        assert_eq!(cap_none.display, None);

        let cap_resp =
            capture_thinking(&json!({"reasoning": {"effort": "medium", "summary": "auto"}}))
                .unwrap();
        assert_eq!(cap_resp.mode, ThinkingMode::Level("medium".into()));
        assert_eq!(cap_resp.display.as_deref(), Some("summarized"));

        let cap_resp_nosum =
            capture_thinking(&json!({"reasoning": {"effort": "medium", "summary": "none"}}))
                .unwrap();
        assert_eq!(cap_resp_nosum.display, None);

        assert_eq!(
            extract_thinking(&json!({"thinking": {"type": "enabled", "budget_tokens": 8000}})),
            Some("8000".into())
        );
        assert_eq!(
            extract_thinking(&json!({"output_config": {"effort": "max"}})),
            Some("max".into())
        );
        assert_eq!(
            extract_thinking(&json!({"enable_thinking": false})),
            Some("none".into())
        );
    }

    #[test]
    fn apply_openai_clamps_max_and_preserves_codex_max() {
        let mut body = json!({"output_config": {"effort": "max"}});
        apply_thinking(Format::OpenAi, "gpt-5", &mut body, Some("openai"), None);
        assert_eq!(body, json!({"reasoning_effort": "xhigh"}));

        let mut body2 = json!({"thinking": {"type": "enabled", "budget_tokens": 98304}});
        apply_thinking(
            Format::OpenAiResponses,
            "gpt-5.6-sol",
            &mut body2,
            Some("codex"),
            None,
        );
        assert_eq!(body2["reasoning_effort"], json!("max"));

        // OpenAI-compatible node keeps max for GPT-6
        let mut body3 = json!({"reasoning_effort": "max"});
        apply_thinking(
            Format::OpenAi,
            "gpt-6-astra",
            &mut body3,
            Some("openai-compatible-chat-1"),
            None,
        );
        assert_eq!(body3["reasoning_effort"], json!("max"));
    }

    #[test]
    fn apply_deepseek_budget_and_opencode_responses() {
        let mut body =
            json!({"thinking": {"type": "enabled", "budget_tokens": 2048}, "max_tokens": 131072});
        apply_thinking(
            Format::OpenAi,
            "deepseek-v4-flash",
            &mut body,
            Some("openai-compatible-chat-test"),
            None,
        );
        assert_eq!(
            body["thinking"],
            json!({"type": "enabled", "budget_tokens": 2048})
        );
        assert_eq!(body["reasoning_effort"], json!("high"));

        // Registered deepseek omits budget_tokens
        let mut body_ds = json!({"thinking": {"type": "enabled", "budget_tokens": 2048}});
        apply_thinking(
            Format::OpenAi,
            "deepseek-v4-flash",
            &mut body_ds,
            Some("deepseek"),
            None,
        );
        assert_eq!(body_ds["thinking"], json!({"type": "enabled"}));

        // opencode-go Responses transport uses nested reasoning
        let mut body_oc = json!({"thinking": {"type": "enabled", "budget_tokens": 2048}});
        apply_thinking(
            Format::OpenAiResponses,
            "deepseek-v4.1-flash",
            &mut body_oc,
            Some("opencode-go"),
            None,
        );
        assert!(body_oc.get("thinking").is_none());
        assert_eq!(
            body_oc["reasoning"],
            json!({"effort": "low", "summary": "auto"})
        );
    }

    #[test]
    fn apply_glm53_cannot_disable_and_non_reasoning_strips() {
        let mut body = json!({"reasoning_effort": "none"});
        apply_thinking(
            Format::Claude,
            "glm-5.3-flash",
            &mut body,
            Some("glm"),
            None,
        );
        assert!(body.get("enable_thinking").is_none());
        assert_eq!(body["thinking"], json!({"type": "enabled"}));

        let mut body_51 = json!({"reasoning_effort": "none"});
        apply_thinking(Format::Claude, "glm-5.1", &mut body_51, Some("glm"), None);
        assert_eq!(body_51["enable_thinking"], json!(false));

        // Non-reasoning model strips all thinking fields
        let mut non_r =
            json!({"reasoning_effort": "high", "thinking": {"type": "enabled"}, "model": "gpt-4o"});
        apply_thinking(Format::OpenAi, "gpt-4o", &mut non_r, Some("openai"), None);
        assert_eq!(non_r, json!({"model": "gpt-4o"}));
    }

    #[test]
    fn apply_claude_adaptive_xhigh_clamp_and_display() {
        let mut b46 = json!({"messages": []});
        apply_thinking(
            Format::Claude,
            "claude-opus-4.6(xhigh)",
            &mut b46,
            Some("claude"),
            None,
        );
        assert_eq!(b46["output_config"], json!({"effort": "high"}));
        assert_eq!(b46["thinking"], json!({"type": "adaptive"}));

        let mut b55 = json!({"messages": []});
        apply_thinking(
            Format::Claude,
            "claude-opus-5.5(xhigh)",
            &mut b55,
            Some("claude"),
            None,
        );
        assert_eq!(b55["output_config"], json!({"effort": "xhigh"}));
        assert!(b55.get("thinking").is_none());

        // Captured OpenAI display preserves thinking.display: "summarized" on Claude always-on
        let intent = capture_thinking(&json!({"reasoning_effort": "high"})).unwrap();
        let mut b55_oai = json!({"messages": []});
        apply_thinking(
            Format::Claude,
            "claude-opus-5.5",
            &mut b55_oai,
            Some("claude"),
            Some(&intent),
        );
        assert_eq!(
            b55_oai["thinking"],
            json!({"type": "adaptive", "display": "summarized"})
        );
    }

    #[test]
    fn apply_gemini_level_and_budget() {
        let mut g4 = json!({"contents": []});
        apply_thinking(
            Format::Gemini,
            "gemini-4-argon(none)",
            &mut g4,
            Some("gemini"),
            None,
        );
        assert_eq!(
            g4["generationConfig"]["thinkingConfig"],
            json!({"thinkingLevel": "low", "includeThoughts": true})
        );
        assert_eq!(g4["generationConfig"]["maxOutputTokens"], json!(8192));

        let mut g25 = json!({"request": {"contents": []}});
        apply_thinking(
            Format::GeminiCli,
            "gemini-2.5-pro(max)",
            &mut g25,
            Some("gemini-cli"),
            None,
        );
        // Clamped to thinkingRange.max = 24576
        assert_eq!(
            g25["request"]["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget": 24576, "includeThoughts": true})
        );
        assert_eq!(
            g25["request"]["generationConfig"]["maxOutputTokens"],
            json!(32768)
        );
    }

    #[test]
    fn apply_other_provider_formats() {
        // Kimi
        let mut kimi = json!({});
        apply_thinking(Format::OpenAi, "kimi-k2.5(none)", &mut kimi, None, None);
        assert_eq!(kimi["thinking"], json!({"type": "disabled"}));

        let mut kimi_k3 = json!({});
        apply_thinking(Format::OpenAi, "kimi-k3(none)", &mut kimi_k3, None, None);
        assert_eq!(kimi_k3["reasoning_effort"], json!("low"));

        // MiniMax
        let mut mm = json!({});
        apply_thinking(Format::OpenAi, "minimax-m3(none)", &mut mm, None, None);
        assert_eq!(mm["thinking"], json!({"type": "disabled"}));

        let mut mm2 = json!({});
        apply_thinking(Format::OpenAi, "minimax-m2.5(none)", &mut mm2, None, None);
        assert_eq!(mm2["thinking"], json!({"type": "adaptive"}));

        // Hunyuan
        let mut hy = json!({});
        apply_thinking(Format::OpenAi, "hunyuan-t1(medium)", &mut hy, None, None);
        assert_eq!(
            hy["thinking"],
            json!({"type": "enabled", "budget_tokens": 8192})
        );

        // Step
        let mut step = json!({});
        apply_thinking(
            Format::OpenAi,
            "step-3.5-flash(xhigh)",
            &mut step,
            None,
            None,
        );
        assert_eq!(step["reasoning_effort"], json!("high"));

        // Nous
        let mut nous = json!({});
        apply_thinking(
            Format::OpenAi,
            "meituan/longcat-2.0:free(auto)",
            &mut nous,
            Some("nous"),
            None,
        );
        assert_eq!(
            nous["reasoning"],
            json!({"enabled": true, "effort": "medium"})
        );

        // TokenRouter omits auto/none and preserves max
        let mut tr_none = json!({"reasoning_effort": "none"});
        apply_thinking(
            Format::OpenAi,
            "gpt-5",
            &mut tr_none,
            Some("tokenrouter"),
            None,
        );
        assert!(tr_none.get("reasoning_effort").is_none());

        let mut tr_max = json!({});
        apply_thinking(
            Format::OpenAi,
            "gpt-5(max)",
            &mut tr_max,
            Some("tokenrouter"),
            None,
        );
        assert_eq!(tr_max["reasoning_effort"], json!("max"));

        // CommandCode nests inside params
        let mut cmc = json!({});
        apply_thinking(
            Format::CommandCode,
            "deepseek/deepseek-v4.1-flash(auto)",
            &mut cmc,
            Some("commandcode"),
            None,
        );
        assert_eq!(cmc["params"]["reasoning_effort"], json!("high"));

        // Antigravity maps claude-budget -> gemini-budget
        let mut ag = json!({"request": {}});
        apply_thinking(
            Format::Antigravity,
            "claude-sonnet-4(medium)",
            &mut ag,
            Some("antigravity"),
            None,
        );
        assert_eq!(
            ag["request"]["generationConfig"]["thinkingConfig"],
            json!({"thinkingBudget": 8192, "includeThoughts": true})
        );
    }
}

//! Thinking-replay policy resolution
//! (reference: `resolveThinkingReplay` in `open-sse/providers/schema.js`).
//!
//! A provider declares `thinkingReplay` on its transport and/or per endpoint;
//! endpoint settings win over provider settings, which win over the
//! wire-format defaults below.

use crate::formats::Format;
use crate::registry::transport;
use regex::Regex;
use std::sync::LazyLock;

/// `REPLAY_FORMATS[format]` — the wire adapter a format replays through.
fn replay_adapter(format: Format) -> Option<&'static str> {
    match format {
        Format::OpenAi => Some("chat"),
        Format::OpenAiResponses => Some("responses"),
        Format::Claude => Some("claude"),
        Format::Gemini | Format::GeminiCli | Format::Vertex | Format::Antigravity => Some("gemini"),
        _ => None,
    }
}

/// Google's documented marker for imported tool history.
pub const GEMINI_IMPORTED_HISTORY: &str = "skip_thought_signature_validator";

static SIGNED_TOOL_MODEL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|/)gemini-(?:3|4|helium)(?:$|[-.(])").ok());

/// `geminiToolFallback(model)`.
pub fn gemini_tool_fallback(model: &str) -> Option<&'static str> {
    SIGNED_TOOL_MODEL
        .as_ref()
        .filter(|re| re.is_match(model))
        .map(|_| GEMINI_IMPORTED_HISTORY)
}

/// `antigravityToolFallback(model)`.
pub fn antigravity_tool_fallback(model: &str) -> Option<&'static str> {
    if model == "gemini-pro-agent" {
        Some(GEMINI_IMPORTED_HISTORY)
    } else {
        gemini_tool_fallback(model)
    }
}

static DEEPSEEK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)^deepseek-").ok());
static LEVEL_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\([^()]+\)\s*$").ok());

/// `isDeepSeekModel(modelId)` (`open-sse/providers/models/helpers.js`).
pub fn is_deepseek_model(model_id: &str) -> bool {
    if model_id.is_empty() {
        return false;
    }
    let clean = match LEVEL_SUFFIX_RE.as_ref() {
        Some(re) => re.replace(model_id, "").trim().to_string(),
        None => model_id.trim().to_string(),
    };
    let base = clean.rsplit('/').next().unwrap_or(&clean);
    DEEPSEEK_RE.as_ref().is_some_and(|re| re.is_match(base))
}

/// Resolved replay policy for one provider + endpoint + model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingReplay {
    pub enabled: bool,
    /// `"connection"` (default) or `"session"`.
    pub scope: String,
    /// `"none"` (default) or `"retry"`.
    pub recovery: String,
    /// `"anthropic"`, `"codex"`, `"grok"`, ...
    pub protocol: Option<String>,
    /// Provider keeps text-only thinking (no signatures).
    pub text_only: bool,
    pub preserve_details: bool,
    pub capture_in_executor: bool,
    /// Marker injected for imported tool history, when the model needs one.
    pub imported_tool_fallback: Option<&'static str>,
    pub adapter: Option<&'static str>,
}

impl Default for ThinkingReplay {
    fn default() -> Self {
        Self {
            enabled: false,
            scope: "connection".to_string(),
            recovery: "none".to_string(),
            protocol: None,
            text_only: false,
            preserve_details: false,
            capture_in_executor: false,
            imported_tool_fallback: None,
            adapter: None,
        }
    }
}

fn merge(policy: &mut ThinkingReplay, src: &serde_json::Map<String, serde_json::Value>) {
    use serde_json::Value;
    let truthy = |v: Option<&Value>| match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    };
    if let Some(v) = src.get("scope").and_then(Value::as_str) {
        policy.scope = v.to_string();
    }
    if let Some(v) = src.get("recovery").and_then(Value::as_str) {
        policy.recovery = v.to_string();
    }
    if let Some(v) = src.get("protocol").and_then(Value::as_str) {
        policy.protocol = Some(v.to_string());
    }
    if src.contains_key("textOnly") {
        policy.text_only = truthy(src.get("textOnly"));
    }
    if src.contains_key("preserveDetails") {
        policy.preserve_details = truthy(src.get("preserveDetails"));
    }
    if src.contains_key("captureInExecutor") {
        policy.capture_in_executor = truthy(src.get("captureInExecutor"));
    }
}

/// `resolveThinkingReplay(transport, format, model)`.
///
/// Function-valued registry fields (`textOnly`, `importedToolFallback`) are
/// dropped by the JSON snapshot, so they are derived from the provider id here.
pub fn resolve_thinking_replay(provider: &str, format: Format, model: &str) -> ThinkingReplay {
    let adapter = replay_adapter(format);
    let mut policy = ThinkingReplay {
        enabled: adapter.is_some(),
        adapter,
        ..ThinkingReplay::default()
    };
    let Some(transport) = transport(provider) else {
        return policy;
    };
    if !transport.thinking_replay.is_empty() {
        merge(&mut policy, &transport.thinking_replay);
    }
    let endpoint_key = format.as_str();
    if let Some(endpoint) = transport
        .transports
        .iter()
        .find(|t| t.get("format").and_then(serde_json::Value::as_str) == Some(endpoint_key))
    {
        if let Some(map) = endpoint
            .get("thinkingReplay")
            .and_then(serde_json::Value::as_object)
        {
            merge(&mut policy, map);
        }
    }

    match provider {
        "gemini" | "gemini-cli" | "vertex" => {
            policy.imported_tool_fallback = gemini_tool_fallback(model);
        }
        "antigravity" => {
            policy.imported_tool_fallback = antigravity_tool_fallback(model);
        }
        // `textOnly: isDeepSeekModel` on OpenCode Go's Claude endpoint.
        "opencode-go" if format == Format::Claude => {
            policy.text_only = is_deepseek_model(model);
        }
        _ => {}
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_endpoint_is_claude_native() {
        let p = resolve_thinking_replay("anthropic", Format::Claude, "claude-sonnet-4");
        assert!(p.enabled);
        assert_eq!(p.protocol.as_deref(), Some("anthropic"));
        assert_eq!(p.adapter, Some("claude"));
        assert!(!p.text_only);
    }

    #[test]
    fn codex_endpoint_replays_per_session() {
        let p = resolve_thinking_replay("codex", Format::OpenAiResponses, "gpt-6.3");
        assert_eq!(p.scope, "session");
        assert_eq!(p.protocol.as_deref(), Some("codex"));
        assert!(p.capture_in_executor);
    }

    #[test]
    fn deepseek_text_only_is_derived_per_model() {
        let p = resolve_thinking_replay("opencode-go", Format::Claude, "deepseek-v4.1-flash");
        assert!(p.text_only);
        let q = resolve_thinking_replay("opencode-go", Format::Claude, "gpt-6.3-luna");
        assert!(!q.text_only);
    }

    #[test]
    fn gemini_imported_history_marker() {
        assert_eq!(
            gemini_tool_fallback("gemini-3.8-flash"),
            Some(GEMINI_IMPORTED_HISTORY)
        );
        assert_eq!(gemini_tool_fallback("gemini-2.5-pro"), None);
        assert_eq!(
            antigravity_tool_fallback("gemini-pro-agent"),
            Some(GEMINI_IMPORTED_HISTORY)
        );
    }
}

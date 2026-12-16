//! Client tool detection and native passthrough rules
//! (reference: `open-sse/utils/clientDetector.js`).
//!
//! OWNER: translator agent "pipeline".

use crate::types::RawHeaders;
use serde_json::Value;

fn get_header_lower(headers: &RawHeaders, name: &str) -> String {
    headers
        .get(name)
        .or_else(|| {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v)
        })
        .map(|s| s.to_lowercase())
        .unwrap_or_default()
}

/// `detectClientTool(headers, body)` → e.g. `antigravity`, `github-copilot`,
/// `claude`, `gemini-cli`, `codex`, `deepseek-tui`.
pub fn detect_client_tool(headers: &RawHeaders, body: &Value) -> Option<String> {
    let ua = get_header_lower(headers, "user-agent");
    let x_app = get_header_lower(headers, "x-app");
    let openai_intent = get_header_lower(headers, "openai-intent");
    let initiator = get_header_lower(headers, "x-initiator");
    let originator = get_header_lower(headers, "originator");

    // Antigravity: detected via body field (not header)
    if body.get("userAgent").and_then(Value::as_str) == Some("antigravity") {
        return Some("antigravity".to_string());
    }

    // GitHub Copilot / OAI compatible extension using Copilot chat headers
    if ua.contains("githubcopilotchat")
        || openai_intent == "conversation-panel"
        || initiator == "user"
    {
        return Some("github-copilot".to_string());
    }

    // Claude Code / Claude CLI
    if ua.contains("claude-cli") || ua.contains("claude-code") || x_app == "cli" {
        return Some("claude".to_string());
    }

    // Gemini CLI
    if ua.contains("gemini-cli") {
        return Some("gemini-cli".to_string());
    }

    // Codex CLI/Desktop
    if ua.contains("codex-tui")
        || ua.contains("codex-cli")
        || ua.contains("codex_cli_rs")
        || ua.contains("codex desktop")
        || originator.starts_with("codex_")
    {
        return Some("codex".to_string());
    }

    // DeepSeek TUI
    if ua.contains("deepseek-tui") {
        return Some("deepseek-tui".to_string());
    }

    None
}

/// `isNativePassthrough(clientTool, provider)`.
pub fn is_native_passthrough(client_tool: Option<&str>, provider: &str) -> bool {
    let Some(tool) = client_tool.filter(|t| !t.is_empty()) else {
        return false;
    };
    let normalized_provider = if provider.starts_with("anthropic-compatible") {
        "anthropic"
    } else {
        provider
    };
    match tool {
        "claude" => matches!(normalized_provider, "claude" | "anthropic"),
        "gemini-cli" => normalized_provider == "gemini-cli",
        "antigravity" => normalized_provider == "antigravity",
        "codex" => normalized_provider == "codex",
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_cli_clients_in_priority_order() {
        let empty = RawHeaders::new();
        assert_eq!(
            detect_client_tool(&empty, &json!({"userAgent": "antigravity"})),
            Some("antigravity".into())
        );

        let mut h = RawHeaders::new();
        h.insert("X-Initiator".into(), "user".into());
        assert_eq!(
            detect_client_tool(&h, &json!({})),
            Some("github-copilot".into())
        );

        let mut h_cc = RawHeaders::new();
        h_cc.insert("user-agent".into(), "claude-cli/2.1.0".into());
        assert_eq!(detect_client_tool(&h_cc, &json!({})), Some("claude".into()));

        let mut h_app = RawHeaders::new();
        h_app.insert("x-app".into(), "cli".into());
        assert_eq!(
            detect_client_tool(&h_app, &json!({})),
            Some("claude".into())
        );

        let mut h_gem = RawHeaders::new();
        h_gem.insert("user-agent".into(), "Gemini-CLI/1.0".into());
        assert_eq!(
            detect_client_tool(&h_gem, &json!({})),
            Some("gemini-cli".into())
        );

        let mut h_codex = RawHeaders::new();
        h_codex.insert("originator".into(), "codex_work_desktop".into());
        assert_eq!(
            detect_client_tool(&h_codex, &json!({})),
            Some("codex".into())
        );

        let mut h_ds = RawHeaders::new();
        h_ds.insert("user-agent".into(), "deepseek-tui/0.4".into());
        assert_eq!(
            detect_client_tool(&h_ds, &json!({})),
            Some("deepseek-tui".into())
        );

        assert_eq!(detect_client_tool(&empty, &json!({})), None);
    }

    #[test]
    fn native_passthrough_pairs() {
        assert!(is_native_passthrough(Some("claude"), "claude"));
        assert!(is_native_passthrough(Some("claude"), "anthropic"));
        assert!(is_native_passthrough(
            Some("claude"),
            "anthropic-compatible-custom-1"
        ));
        assert!(!is_native_passthrough(Some("claude"), "openai"));
        assert!(is_native_passthrough(Some("codex"), "codex"));
        assert!(is_native_passthrough(Some("gemini-cli"), "gemini-cli"));
        assert!(is_native_passthrough(Some("antigravity"), "antigravity"));
        assert!(!is_native_passthrough(Some("github-copilot"), "github"));
        assert!(!is_native_passthrough(None, "claude"));
    }
}

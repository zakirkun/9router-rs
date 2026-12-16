//! finish_reason / stop_reason mapping (reference: `concerns/finishReason.js`).

use crate::translator::schema::{claude_stop, gemini_finish, openai_finish};

/// Upstream finish/stop reason → OpenAI `finish_reason`.
pub fn to_openai_finish(reason: Option<&str>, format: &str) -> String {
    match format {
        "claude" => match reason {
            Some(claude_stop::END_TURN) => openai_finish::STOP,
            Some(claude_stop::MAX_TOKENS) => openai_finish::LENGTH,
            Some(claude_stop::TOOL_USE) => openai_finish::TOOL_CALLS,
            Some(claude_stop::STOP_SEQUENCE) => openai_finish::STOP,
            Some(claude_stop::REFUSAL) => openai_finish::CONTENT_FILTER,
            _ => openai_finish::STOP,
        }
        .to_string(),
        "commandcode" => match reason {
            Some("stop") => openai_finish::STOP.to_string(),
            Some("length") => openai_finish::LENGTH.to_string(),
            Some("tool-calls") | Some("tool_use") => openai_finish::TOOL_CALLS.to_string(),
            Some("content-filter") => openai_finish::CONTENT_FILTER.to_string(),
            Some("error") => openai_finish::STOP.to_string(),
            Some(r) if !r.is_empty() => r.to_string(),
            _ => openai_finish::STOP.to_string(),
        },
        "gemini" => {
            let upper = reason
                .map(str::to_uppercase)
                .unwrap_or_else(|| "UNDEFINED".into());
            match upper.as_str() {
                gemini_finish::STOP => openai_finish::STOP,
                gemini_finish::MAX_TOKENS => openai_finish::LENGTH,
                gemini_finish::SAFETY
                | gemini_finish::RECITATION
                | gemini_finish::BLOCKLIST
                | gemini_finish::PROHIBITED_CONTENT => openai_finish::CONTENT_FILTER,
                _ => openai_finish::STOP,
            }
            .to_string()
        }
        "kiro" | "ollama" => match reason {
            Some("tool_calls") | Some("tool_use") => openai_finish::TOOL_CALLS,
            Some("length") | Some("max_tokens") => openai_finish::LENGTH,
            _ => openai_finish::STOP,
        }
        .to_string(),
        _ => match reason {
            Some(r) if !r.is_empty() => r.to_string(),
            _ => openai_finish::STOP.to_string(),
        },
    }
}

/// OpenAI `finish_reason` → upstream stop reason. `None` means "undefined" in JS.
pub fn from_openai_finish(reason: Option<&str>, format: &str) -> Option<String> {
    match format {
        "claude" => Some(
            match reason {
                Some(openai_finish::STOP) => claude_stop::END_TURN,
                Some(openai_finish::LENGTH) => claude_stop::MAX_TOKENS,
                Some(openai_finish::TOOL_CALLS) => claude_stop::TOOL_USE,
                Some(openai_finish::CONTENT_FILTER) => claude_stop::REFUSAL,
                _ => claude_stop::END_TURN,
            }
            .to_string(),
        ),
        _ => reason.map(str::to_string),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps() {
        assert_eq!(to_openai_finish(Some("end_turn"), "claude"), "stop");
        assert_eq!(
            to_openai_finish(Some("refusal"), "claude"),
            "content_filter"
        );
        assert_eq!(to_openai_finish(Some("max_tokens"), "gemini"), "length");
        assert_eq!(to_openai_finish(Some("SAFETY"), "gemini"), "content_filter");
        assert_eq!(to_openai_finish(None, "x"), "stop");
        assert_eq!(
            from_openai_finish(Some("tool_calls"), "claude").as_deref(),
            Some("tool_use")
        );
        assert_eq!(
            from_openai_finish(Some("x"), "openai").as_deref(),
            Some("x")
        );
    }
}

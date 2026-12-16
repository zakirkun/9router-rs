//! Wire formats and request-format detection
//! (reference: `open-sse/translator/formats.js`, `open-sse/services/provider.js`).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// Every request/response wire format the gateway understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Format {
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
    #[serde(rename = "openai-response")]
    OpenAiResponse,
    #[serde(rename = "claude")]
    Claude,
    #[serde(rename = "gemini")]
    Gemini,
    #[serde(rename = "gemini-cli")]
    GeminiCli,
    #[serde(rename = "vertex")]
    Vertex,
    #[serde(rename = "codex")]
    Codex,
    #[serde(rename = "antigravity")]
    Antigravity,
    #[serde(rename = "kiro")]
    Kiro,
    #[serde(rename = "cursor")]
    Cursor,
    #[serde(rename = "ollama")]
    Ollama,
    #[serde(rename = "commandcode")]
    CommandCode,
    #[serde(rename = "grok-web")]
    GrokWeb,
    #[serde(rename = "perplexity-web")]
    PerplexityWeb,
}

impl Format {
    pub const fn as_str(self) -> &'static str {
        match self {
            Format::OpenAi => "openai",
            Format::OpenAiResponses => "openai-responses",
            Format::OpenAiResponse => "openai-response",
            Format::Claude => "claude",
            Format::Gemini => "gemini",
            Format::GeminiCli => "gemini-cli",
            Format::Vertex => "vertex",
            Format::Codex => "codex",
            Format::Antigravity => "antigravity",
            Format::Kiro => "kiro",
            Format::Cursor => "cursor",
            Format::Ollama => "ollama",
            Format::CommandCode => "commandcode",
            Format::GrokWeb => "grok-web",
            Format::PerplexityWeb => "perplexity-web",
        }
    }

    /// Gemini-family formats (all use `contents[]` / candidates).
    pub const fn is_gemini_family(self) -> bool {
        matches!(
            self,
            Format::Gemini | Format::GeminiCli | Format::Antigravity | Format::Vertex
        )
    }
}

/// `needsTranslation(targetFormat, sourceFormat)`.
pub const fn needs_translation(from: Format, to: Format) -> bool {
    !matches!(
        (from, to),
        (Format::OpenAi, Format::OpenAi)
            | (Format::OpenAiResponses, Format::OpenAiResponses)
            | (Format::OpenAiResponse, Format::OpenAiResponse)
            | (Format::Claude, Format::Claude)
            | (Format::Gemini, Format::Gemini)
            | (Format::GeminiCli, Format::GeminiCli)
            | (Format::Vertex, Format::Vertex)
            | (Format::Codex, Format::Codex)
            | (Format::Antigravity, Format::Antigravity)
            | (Format::Kiro, Format::Kiro)
            | (Format::Cursor, Format::Cursor)
            | (Format::Ollama, Format::Ollama)
            | (Format::CommandCode, Format::CommandCode)
            | (Format::GrokWeb, Format::GrokWeb)
            | (Format::PerplexityWeb, Format::PerplexityWeb)
    )
}

impl fmt::Display for Format {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error for unknown format identifiers.
#[derive(Debug, thiserror::Error)]
#[error("unknown format: {0}")]
pub struct UnknownFormat(pub String);

impl FromStr for Format {
    type Err = UnknownFormat;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s {
            "openai" => Format::OpenAi,
            "openai-responses" => Format::OpenAiResponses,
            "openai-response" => Format::OpenAiResponse,
            "claude" => Format::Claude,
            "gemini" => Format::Gemini,
            "gemini-cli" => Format::GeminiCli,
            "vertex" => Format::Vertex,
            "codex" => Format::Codex,
            "antigravity" => Format::Antigravity,
            "kiro" => Format::Kiro,
            "cursor" => Format::Cursor,
            "ollama" => Format::Ollama,
            "commandcode" => Format::CommandCode,
            "grok-web" => Format::GrokWeb,
            "perplexity-web" => Format::PerplexityWeb,
            other => return Err(UnknownFormat(other.to_string())),
        })
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Detect the request format from the body shape (`detectFormat` in provider.js).
pub fn detect_format(body: &Value) -> Format {
    let input = body.get("input");
    let has_messages = truthy(body.get("messages"));
    if truthy(input)
        && matches!(input, Some(Value::Array(_)) | Some(Value::String(_)))
        && !has_messages
    {
        return Format::OpenAiResponses;
    }

    if body
        .get("request")
        .and_then(|r| r.get("contents"))
        .is_some_and(|c| truthy(Some(c)))
        && body.get("userAgent").and_then(Value::as_str) == Some("antigravity")
    {
        return Format::Antigravity;
    }

    if matches!(body.get("contents"), Some(Value::Array(_))) {
        return Format::Gemini;
    }

    if truthy(body.get("stream_options"))
        || truthy(body.get("response_format"))
        || body.get("logprobs").is_some()
        || body.get("top_logprobs").is_some()
        || body.get("n").is_some()
        || body.get("presence_penalty").is_some()
        || body.get("frequency_penalty").is_some()
        || truthy(body.get("logit_bias"))
        || truthy(body.get("user"))
    {
        return Format::OpenAi;
    }

    if let Some(Value::Array(messages)) = body.get("messages") {
        let model_has_slash = body
            .get("model")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains('/'));
        if let Some(first) = messages.first() {
            if let Some(Value::Array(content)) = first.get("content") {
                if !content.is_empty() {
                    let first_content = &content[0];
                    if first_content.get("type").and_then(Value::as_str) == Some("text")
                        && !model_has_slash
                    {
                        if truthy(body.get("system")) || truthy(body.get("anthropic_version")) {
                            return Format::Claude;
                        }
                        let has_claude_image = content.iter().any(|c| {
                            c.get("type").and_then(Value::as_str) == Some("image")
                                && c.get("source")
                                    .and_then(|s| s.get("type"))
                                    .and_then(Value::as_str)
                                    == Some("base64")
                        });
                        let has_openai_image = content.iter().any(|c| {
                            c.get("type").and_then(Value::as_str) == Some("image_url")
                                && truthy(c.get("image_url").and_then(|i| i.get("url")))
                        });
                        if has_claude_image {
                            return Format::Claude;
                        }
                        if has_openai_image {
                            return Format::OpenAi;
                        }
                        let has_claude_tool = content.iter().any(|c| {
                            matches!(
                                c.get("type").and_then(Value::as_str),
                                Some("tool_use") | Some("tool_result")
                            )
                        });
                        if has_claude_tool {
                            return Format::Claude;
                        }
                    }
                }
            }
        }
        if body.get("system").is_some() || truthy(body.get("anthropic_version")) {
            return Format::Claude;
        }
    }

    Format::OpenAi
}

/// Endpoint-based detection (`detectFormatByEndpoint`); `None` → fall back to body sniffing.
pub fn detect_format_by_endpoint(pathname: &str, body: &Value) -> Option<Format> {
    if pathname.contains("/v1/responses") {
        return Some(Format::OpenAiResponses);
    }
    if pathname.contains("/v1/messages") {
        return Some(Format::Claude);
    }
    if pathname.contains("/v1/chat/completions")
        && matches!(body.get("input"), Some(Value::Array(_)))
    {
        return Some(Format::OpenAi);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_responses() {
        assert_eq!(
            detect_format(&json!({"input": "hi"})),
            Format::OpenAiResponses
        );
        assert_eq!(
            detect_format(&json!({"input": [], "model": "x"})),
            Format::OpenAiResponses
        );
        assert_eq!(
            detect_format(&json!({"input": "", "model": "x"})),
            Format::OpenAi
        );
        assert_eq!(
            detect_format(&json!({"input": [{"role":"user"}]})),
            Format::OpenAiResponses
        );
    }

    #[test]
    fn detects_gemini_and_antigravity() {
        assert_eq!(detect_format(&json!({"contents": []})), Format::Gemini);
        assert_eq!(
            detect_format(&json!({"request": {"contents": [1]}, "userAgent": "antigravity"})),
            Format::Antigravity
        );
    }

    #[test]
    fn detects_claude() {
        let b = json!({"system": "x", "messages": [{"role":"user","content":"hi"}]});
        assert_eq!(detect_format(&b), Format::Claude);
        let b = json!({"messages": [{"role":"user","content":[{"type":"text","text":"a"},{"type":"image","source":{"type":"base64"}}]}]});
        assert_eq!(detect_format(&b), Format::Claude);
        let b = json!({"messages": [{"role":"user","content":[{"type":"text","text":"a"},{"type":"image_url","image_url":{"url":"u"}}]}]});
        assert_eq!(detect_format(&b), Format::OpenAi);
    }

    #[test]
    fn openai_indicators_win() {
        let b = json!({"system": "x", "user": "u", "messages": []});
        assert_eq!(detect_format(&b), Format::OpenAi);
        assert_eq!(
            detect_format(&json!({"messages":[{"role":"user","content":"hi"}]})),
            Format::OpenAi
        );
    }

    #[test]
    fn endpoint_detection() {
        assert_eq!(
            detect_format_by_endpoint("/api/v1/responses", &json!({})),
            Some(Format::OpenAiResponses)
        );
        assert_eq!(
            detect_format_by_endpoint("/v1/messages", &json!({})),
            Some(Format::Claude)
        );
        assert_eq!(
            detect_format_by_endpoint("/v1/chat/completions", &json!({"input": []})),
            Some(Format::OpenAi)
        );
        assert_eq!(
            detect_format_by_endpoint("/v1/chat/completions", &json!({})),
            None
        );
    }

    #[test]
    fn roundtrip_str() {
        for f in [
            Format::OpenAi,
            Format::OpenAiResponses,
            Format::Claude,
            Format::Gemini,
            Format::Antigravity,
        ] {
            assert_eq!(f.as_str().parse::<Format>().unwrap(), f);
        }
    }
}

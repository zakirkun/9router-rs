//! Upstream HTTP execution (reference: `open-sse/executors/*`, `open-sse/services/provider.js`).

pub mod bedrock;
pub mod default;
pub mod http;
pub mod providers;
pub mod refresh_lock;

pub use default::{
    is_antigravity_prompt_rejection, move_system_instruction_to_contents, refresh_with_retry,
    DefaultExecutor, ExecuteRequest, RefreshedCredentials, ANTIGRAVITY_PROMPT_REJECTED_MESSAGE,
};
pub use http::HttpClients;

use crate::error::default_error_message;
use crate::formats::Format;
use crate::registry;
use crate::types::Credentials;
use indexmap::IndexMap;
use serde_json::Value;

/// Result of an upstream HTTP call.
pub struct ExecuteResponse {
    pub response: reqwest::Response,
    pub url: String,
    pub headers: IndexMap<String, String>,
    pub transformed_body: Value,
    pub response_format: Option<Format>,
}

/// Errors produced before an HTTP response is returned.
#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Proxy(String),
    #[error("{0}")]
    Timeout(String),
    #[error("{0}")]
    Transport(String),
    #[error("json serialization error: {0}")]
    Json(#[from] serde_json::Error),
}

/// `resolveOpenAICompatibleApiType(provider, credentials)`.
pub fn resolve_openai_compatible_api_type(
    provider: &str,
    credentials: Option<&Credentials>,
) -> &'static str {
    if let Some(stored) = credentials.and_then(|c| c.psd_str("apiType")) {
        if stored == "chat" {
            return "chat";
        }
        if stored == "responses" {
            return "responses";
        }
    }
    if provider.contains("responses") {
        "responses"
    } else {
        "chat"
    }
}

/// `getTargetFormat(provider, credentials)`.
pub fn get_target_format(provider: &str, credentials: Option<&Credentials>) -> Format {
    if registry::is_openai_compatible(provider) {
        return if resolve_openai_compatible_api_type(provider, credentials) == "responses" {
            Format::OpenAiResponses
        } else {
            Format::OpenAi
        };
    }
    if registry::is_anthropic_compatible(provider) {
        return Format::Claude;
    }
    registry::transport(provider)
        .map(registry::Transport::wire_format)
        .unwrap_or(Format::OpenAi)
}

/// `resolveTransport(provider, sourceFormat)`: pick multi-endpoint transport matching `source_format`.
pub fn resolve_transport(provider: &str, source_format: Format) -> Option<Value> {
    let t = registry::transport(provider)?;
    t.transports
        .iter()
        .find(|entry| entry.get("format").and_then(Value::as_str) == Some(source_format.as_str()))
        .cloned()
}

/// Parsed error from a non-2xx upstream response (`parseUpstreamError`).
#[derive(Debug, Clone)]
pub struct ParsedUpstreamError {
    pub status_code: u16,
    pub message: String,
    pub resets_at_ms: Option<i64>,
}

/// `parseUpstreamError(response)`: extract JSON `.error.message | .message | .error` or raw text.
pub async fn parse_upstream_error(response: reqwest::Response) -> ParsedUpstreamError {
    let mut status = response.status().as_u16();
    let body_text = response.text().await.unwrap_or_default();
    let mut resets_at_ms = None;

    if let Some((cb_status, cb_msg, cb_reset)) =
        crate::executor::providers::parse_codebuddy_error(&body_text)
    {
        return ParsedUpstreamError {
            status_code: cb_status,
            message: cb_msg,
            resets_at_ms: cb_reset,
        };
    }

    if crate::executor::providers::is_minimax_quota_error(status, &body_text) {
        status = 429;
    }

    let message = if let Ok(json) = serde_json::from_str::<Value>(&body_text) {
        if let Some(ts) = json
            .get("error")
            .and_then(|e| e.get("resets_at"))
            .and_then(Value::as_i64)
        {
            resets_at_ms = Some(ts * 1000);
        }
        let picked = json
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .or_else(|| json.get("message"));
        match picked {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(other) if !other.is_null() => other.to_string(),
            _ => body_text,
        }
    } else {
        body_text
    };

    let final_message = if message.is_empty() {
        default_error_message(status)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Upstream error: {status}"))
    } else {
        message
    };

    ParsedUpstreamError {
        status_code: status,
        message: final_message,
        resets_at_ms,
    }
}

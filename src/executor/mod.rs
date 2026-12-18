//! Upstream HTTP execution (reference: `open-sse/executors/*`, `open-sse/services/provider.js`).

pub mod bedrock;
pub mod default;
pub mod http;
pub mod providers;
pub mod qoder_zed;
pub mod refresh_lock;
pub mod rpc_providers;
pub mod web_http;

pub use default::{
    check_and_refresh_token, ensure_google_project_id, is_antigravity_prompt_rejection,
    move_system_instruction_to_contents, persist_refreshed_credentials_to_db, refresh_with_retry,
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
    /// Optional upstream→original tool name mapping (e.g. OpenCode fingerprint / Claude cloaking).
    pub renamed_tool_names: Option<IndexMap<String, String>>,
}

/// Errors produced before an HTTP response is returned.
#[derive(Debug, thiserror::Error)]
pub enum ExecutorError {
    #[error("{0}")]
    Config(String),
    #[error("{message}")]
    UpstreamStatus { status: u16, message: String },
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
    parse_upstream_error_for_provider(None, response).await
}

/// Provider-aware `parseUpstreamError` (Codex, Antigravity, CodeBuddy, MiniMax, Google AI Plan,
/// Grok CLI, CommandCode, Zed).
pub async fn parse_upstream_error_for_provider(
    provider: Option<&str>,
    response: reqwest::Response,
) -> ParsedUpstreamError {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body_text = response.text().await.unwrap_or_default();
    parse_upstream_error_text_with_retry_after(provider, status, &body_text, retry_after.as_deref())
}

/// Pure text parser for upstream error payloads, usable both on full HTTP responses and
/// already-buffered error bodies (e.g. Antigravity 429 retry paths).
pub fn parse_upstream_error_text(
    provider: Option<&str>,
    status: u16,
    body_text: &str,
) -> ParsedUpstreamError {
    parse_upstream_error_text_with_retry_after(provider, status, body_text, None)
}

fn parse_upstream_error_text_with_retry_after(
    provider: Option<&str>,
    mut status: u16,
    body_text: &str,
    retry_after_header: Option<&str>,
) -> ParsedUpstreamError {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut resets_at_ms = None;

    // Google AI Plan partner error classifier (`google-ai-plan.js` L640-681)
    if provider == Some("google-ai-plan") {
        if let Some((gaip_status, gaip_msg, gaip_reset)) =
            crate::executor::providers::parse_google_ai_plan_error(
                status,
                body_text,
                retry_after_header,
            )
        {
            return ParsedUpstreamError {
                status_code: gaip_status,
                message: gaip_msg,
                resets_at_ms: gaip_reset,
            };
        }
    }

    // CodeBuddy 6004 / Chinese frequency limit (with reset timestamp parsing)
    if provider.is_none() || matches!(provider, Some("codebuddy-cn" | "codebuddy-intl")) {
        if let Some((cb_status, cb_msg, cb_reset)) =
            crate::executor::providers::parse_codebuddy_error(body_text)
        {
            return ParsedUpstreamError {
                status_code: cb_status,
                message: cb_msg,
                resets_at_ms: cb_reset,
            };
        }
    }

    // MiniMax Code 402/403 quota/balance remap → 429 (scoped to minimax-code* only)
    if provider.is_some_and(|p| p.starts_with("minimax-code"))
        && crate::executor::providers::is_minimax_quota_error(status, body_text)
    {
        status = 429;
    }

    // Antigravity quotaResetTimeStamp / retryDelay extraction
    if matches!(provider, Some("antigravity" | "gemini-cli")) || provider.is_none() {
        if let Some(ms) = crate::executor::providers::extract_antigravity_reset_ms(body_text) {
            resets_at_ms = Some(ms);
        }
    }

    let message = if let Ok(raw_json) = serde_json::from_str::<Value>(body_text) {
        // Google / Vertex / Google AI Plan sometimes wrap error payloads in a single-element array
        let json = match &raw_json {
            Value::Array(arr) if !arr.is_empty() => &arr[0],
            other => other,
        };

        // Codex / OpenAI rate-limit reset fields (`resets_at` epoch seconds, `resets_in_seconds` delta)
        if let Some(err) = json.get("error").and_then(Value::as_object) {
            if resets_at_ms.is_none() {
                if let Some(ts) = err
                    .get("resets_at")
                    .and_then(Value::as_i64)
                    .filter(|&t| t > 0)
                {
                    let ms = ts * 1000;
                    if ms > now_ms {
                        resets_at_ms = Some(ms);
                    }
                }
            }
            if resets_at_ms.is_none() {
                if let Some(delta) = err
                    .get("resets_in_seconds")
                    .and_then(Value::as_f64)
                    .filter(|&s| s > 0.0)
                {
                    resets_at_ms = Some(now_ms + (delta * 1000.0) as i64);
                }
            }
        }

        // Provider-specific message formatting
        if provider == Some("grok-cli") && status == 402 {
            json.get("error")
                .or_else(|| json.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| body_text.to_string())
        } else if provider == Some("zed") {
            let code = json
                .get("code")
                .or_else(|| json.get("error").and_then(|e| e.get("code")))
                .and_then(Value::as_str);
            let msg = json
                .get("message")
                .or_else(|| json.get("error").and_then(|e| e.get("message")))
                .or_else(|| json.get("error"))
                .and_then(Value::as_str);
            match (code, msg) {
                (Some(c), Some(m)) if !m.contains(c) => format!("{c}: {m}"),
                (_, Some(m)) if !m.is_empty() => m.to_string(),
                (Some(c), _) => c.to_string(),
                _ => body_text.to_string(),
            }
        } else if provider == Some("commandcode") {
            let err_obj = json.get("error").unwrap_or(json);
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| json.get("message").and_then(Value::as_str))
                .or_else(|| err_obj.as_str());
            let code = err_obj
                .get("code")
                .or_else(|| err_obj.get("statusCode"))
                .and_then(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                });
            match (msg, code) {
                (Some(m), Some(c)) if !m.is_empty() && !m.contains(&c) => format!("[{c}] {m}"),
                (Some(m), _) if !m.is_empty() => m.to_string(),
                _ => body_text.to_string(),
            }
        } else {
            let picked = json
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .or_else(|| json.get("message"));
            match picked {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                Some(other) if !other.is_null() => other.to_string(),
                _ => body_text.to_string(),
            }
        }
    } else {
        body_text.to_string()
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

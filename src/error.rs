//! OpenAI-compatible error envelopes and the gateway error type
//! (reference: `open-sse/utils/error.js`, `open-sse/config/errorConfig.js`).

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{json, Value};

/// `ERROR_TYPES[status]` → (type, code).
pub fn error_type(status: u16) -> (&'static str, &'static str) {
    match status {
        400 => ("invalid_request_error", "bad_request"),
        401 => ("authentication_error", "invalid_api_key"),
        402 => ("billing_error", "payment_required"),
        403 => ("permission_error", "insufficient_quota"),
        404 => ("invalid_request_error", "model_not_found"),
        406 => ("invalid_request_error", "model_not_supported"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        500 => ("server_error", "internal_server_error"),
        502 => ("server_error", "bad_gateway"),
        503 => ("server_error", "service_unavailable"),
        504 => ("server_error", "gateway_timeout"),
        s if s >= 500 => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", ""),
    }
}

/// `DEFAULT_ERROR_MESSAGES[status]`.
pub fn default_error_message(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "Bad request",
        401 => "Invalid API key provided",
        402 => "Payment required",
        403 => "You exceeded your current quota",
        404 => "Model not found",
        406 => "Model not supported",
        429 => "Rate limit exceeded",
        500 => "Internal server error",
        502 => "Bad gateway - upstream provider error",
        503 => "Service temporarily unavailable",
        504 => "Gateway timeout",
        _ => return None,
    })
}

/// `buildErrorBody(statusCode, message)`.
pub fn build_error_body(status: u16, message: &str) -> Value {
    let (t, code) = error_type(status);
    let msg = if message.is_empty() {
        default_error_message(status)
            .unwrap_or("An error occurred")
            .to_string()
    } else {
        message.to_string()
    };
    json!({ "error": { "message": msg, "type": t, "code": code } })
}

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY)
}

/// Response with a JSON body and the given extra headers.
pub fn json_response(status: u16, body: &Value, extra: &[(String, String)]) -> Response {
    let mut resp = Response::new(Body::from(body.to_string()));
    *resp.status_mut() = status_code(status);
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    for (k, v) in extra {
        if let (Ok(name), Ok(val)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            headers.insert(name, val);
        }
    }
    resp
}

/// `errorResponse(statusCode, message, extraHeaders)`.
pub fn error_response(status: u16, message: &str, extra: &[(String, String)]) -> Response {
    let mut headers = vec![("access-control-allow-origin".to_string(), "*".to_string())];
    headers.extend_from_slice(extra);
    json_response(status, &build_error_body(status, message), &headers)
}

/// `formatRetryAfter(isoTimestamp)` → `reset after 1h 2m 3s`.
pub fn format_retry_after(until_ms: i64, now_ms: i64) -> String {
    let diff = until_ms - now_ms;
    if diff <= 0 {
        return "reset after 0s".to_string();
    }
    let total = diff.saturating_add(999) / 1000;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    let mut parts = Vec::new();
    if h > 0 {
        parts.push(format!("{h}h"));
    }
    if m > 0 {
        parts.push(format!("{m}m"));
    }
    if s > 0 || parts.is_empty() {
        parts.push(format!("{s}s"));
    }
    format!("reset after {}", parts.join(" "))
}

/// `unavailableResponse(statusCode, message, retryAfter, retryAfterHuman, extraHeaders)`.
pub fn unavailable_response(
    status: u16,
    message: &str,
    retry_after_ms: i64,
    retry_after_human: &str,
    extra: &[(String, String)],
) -> Response {
    let now = chrono::Utc::now().timestamp_millis();
    let secs = ((retry_after_ms - now) as f64 / 1000.0).ceil().max(1.0) as i64;
    let body = json!({ "error": { "message": format!("{message} ({retry_after_human})") } });
    let mut headers: Vec<(String, String)> = extra.to_vec();
    headers.push(("retry-after".to_string(), secs.to_string()));
    json_response(status, &body, &headers)
}

/// `formatProviderError(error, provider, model, statusCode)` → `[code]: message (cause: ...)`.
pub fn format_provider_error(message: &str, code: &str, cause: Option<&str>) -> String {
    let msg = if message.is_empty() {
        "Unknown error"
    } else {
        message
    };
    match cause.filter(|c| !c.is_empty()) {
        Some(c) => format!("[{code}]: {msg} (cause: {c})"),
        None => format!("[{code}]: {msg}"),
    }
}

/// Headers forwarded from an upstream error/success response
/// (`upstreamResponseHeaders`: retry-after, x-should-retry, anthropic-ratelimit-*).
pub fn upstream_response_headers(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            let key = name.as_str().to_ascii_lowercase();
            let keep = key == "retry-after"
                || key == "x-should-retry"
                || key.starts_with("anthropic-ratelimit-");
            match (keep, value.to_str()) {
                (true, Ok(v)) => Some((key, v.to_string())),
                _ => None,
            }
        })
        .collect()
}

/// Top-level gateway error for management/API handlers.
#[derive(Debug, thiserror::Error)]
pub enum AppError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("database error: {0}")]
    Db(#[from] crate::db::DbError),
    #[error("{0}")]
    Internal(String),
}

impl AppError {
    pub fn status(&self) -> u16 {
        match self {
            AppError::BadRequest(_) => 400,
            AppError::Unauthorized(_) => 401,
            AppError::Forbidden(_) => 403,
            AppError::NotFound(_) => 404,
            AppError::Conflict(_) => 409,
            AppError::Db(_) | AppError::Internal(_) => 500,
        }
    }
}

impl IntoResponse for AppError {
    /// Management API errors use the dashboard shape `{ "error": "<message>" }`.
    fn into_response(self) -> Response {
        if matches!(self, AppError::Db(_) | AppError::Internal(_)) {
            tracing::error!(error = %self, "request failed");
        }
        json_response(self.status(), &json!({ "error": self.to_string() }), &[])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_bodies() {
        assert_eq!(
            build_error_body(401, "Missing API key"),
            json!({"error":{"message":"Missing API key","type":"authentication_error","code":"invalid_api_key"}})
        );
        assert_eq!(
            build_error_body(418, ""),
            json!({"error":{"message":"An error occurred","type":"invalid_request_error","code":""}})
        );
        assert_eq!(
            build_error_body(599, "x")["error"]["code"],
            json!("internal_server_error")
        );
        assert_eq!(
            build_error_body(503, "")["error"]["message"],
            json!("Service temporarily unavailable")
        );
    }

    #[test]
    fn retry_after_format() {
        assert_eq!(format_retry_after(0, 10), "reset after 0s");
        assert_eq!(format_retry_after(3_723_000, 0), "reset after 1h 2m 3s");
        assert_eq!(format_retry_after(60_000, 0), "reset after 1m");
        assert_eq!(format_retry_after(1_500, 0), "reset after 2s");
    }

    #[test]
    fn provider_error_format() {
        assert_eq!(format_provider_error("boom", "502", None), "[502]: boom");
        assert_eq!(
            format_provider_error("", "FETCH_FAILED", Some("ECONNRESET")),
            "[FETCH_FAILED]: Unknown error (cause: ECONNRESET)"
        );
    }

    #[test]
    fn forwards_rate_limit_headers() {
        let mut h = HeaderMap::new();
        h.insert("retry-after", HeaderValue::from_static("5"));
        h.insert(
            "anthropic-ratelimit-requests-remaining",
            HeaderValue::from_static("0"),
        );
        h.insert("x-other", HeaderValue::from_static("1"));
        let out = upstream_response_headers(&h);
        assert_eq!(out.len(), 2);
    }
}

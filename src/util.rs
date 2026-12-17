//! Shared small utilities (model markers, header helpers, host/IP helpers).

use axum::http::HeaderMap;
use std::collections::BTreeMap;
use std::net::IpAddr;

/// Strip a trailing `[1m]` context marker from a model string
/// (reference: `open-sse/utils/modelMarkers.js`).
/// Returns `(model_without_marker, Some("1m"))`.
pub fn strip_model_context_marker(model: &str) -> (String, Option<String>) {
    let trimmed = model.trim();
    if let Some(split) = trimmed.len().checked_sub(4) {
        if let Some(tail) = trimmed.as_bytes().get(split..) {
            if tail.eq_ignore_ascii_case(b"[1m]") {
                if let Some(prefix) = trimmed.get(..split) {
                    return (prefix.to_string(), Some("1m".to_string()));
                }
            }
        }
    }
    (model.to_string(), None)
}

/// Convert an axum `HeaderMap` into a lower-cased `BTreeMap<String, String>`.
pub fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    out
}

/// True if a hostname, `Host` header (`host:port`), bracketed IPv6 or IP address
/// represents a loopback peer (`isLoopbackHostname` in `src/dashboardGuard.js`).
pub fn is_loopback_hostname(raw: &str) -> bool {
    let mut name = raw.trim().to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    if name.starts_with('[') {
        let Some(end) = name.find(']') else {
            return false;
        };
        let Some(inner) = name.get(1..end) else {
            return false;
        };
        name = inner.to_string();
    } else if let Some(first) = name.find(':') {
        if first == name.rfind(':').unwrap_or(first) {
            name.truncate(first);
        }
    }
    if let Some(mapped) = name.strip_prefix("::ffff:") {
        name = mapped.to_string();
    }
    matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1")
}

/// True if an [`IpAddr`] is loopback (including IPv4-mapped IPv6 `::ffff:127.0.0.1`).
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Parse an RFC-3339 / ISO-8601 timestamp string into epoch milliseconds.
pub fn parse_iso_ms(ts: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|d| d.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_marker() {
        assert_eq!(
            strip_model_context_marker("claude-sonnet-4[1m]"),
            ("claude-sonnet-4".into(), Some("1m".into()))
        );
        assert_eq!(
            strip_model_context_marker("gpt-4o"),
            ("gpt-4o".into(), None)
        );
        // Must never panic when len - 4 lands inside a multi-byte UTF-8 sequence.
        assert_eq!(strip_model_context_marker("aモデ"), ("aモデ".into(), None));
        assert_eq!(
            strip_model_context_marker("モデ[1M]"),
            ("モデ".into(), Some("1m".into()))
        );
    }

    #[test]
    fn loopback_checks() {
        assert!(is_loopback_hostname("localhost:20128"));
        assert!(is_loopback_hostname("127.0.0.1:8080"));
        assert!(is_loopback_hostname("[::1]:20128"));
        assert!(is_loopback_hostname("::ffff:127.0.0.1"));
        assert!(!is_loopback_hostname("192.168.1.10"));
        assert!(!is_loopback_hostname("example.com"));
        assert!(is_loopback_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!is_loopback_ip("10.0.0.1".parse().unwrap()));
    }
}

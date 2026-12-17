//! Per-connection OAuth refresh locking, short-lived deduplication cache, and
//! fatal refresh-error classification
//! (reference: `open-sse/services/tokenRefresh/dedup.js`,
//! `open-sse/services/oauthCredentialManager.js`).

use crate::executor::RefreshedCredentials;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

const DEDUP_TTL: Duration = Duration::from_secs(10);

static CONN_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static DEDUP_CACHE: LazyLock<Mutex<HashMap<String, (Instant, RefreshedCredentials)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Acquire (or create) an async per-connection refresh mutex so concurrent
/// requests or background sweeps never double-spend single-use refresh tokens.
pub fn connection_refresh_lock(connection_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    let Ok(mut map) = CONN_LOCKS.lock() else {
        return Arc::new(tokio::sync::Mutex::new(()));
    };
    if map.len() > 2048 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        map.entry(connection_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// Look up a recently completed refresh result for `(provider, old_refresh_token)` within 10s.
pub fn get_dedup_cached(provider: &str, token_key: &str) -> Option<RefreshedCredentials> {
    if token_key.is_empty() {
        return None;
    }
    let key = format!("{provider}:{token_key}");
    let Ok(mut cache) = DEDUP_CACHE.lock() else {
        return None;
    };
    let now = Instant::now();
    if let Some((at, creds)) = cache.get(&key) {
        if now.duration_since(*at) < DEDUP_TTL {
            return Some(creds.clone());
        }
        cache.remove(&key);
    }
    None
}

/// Record a fresh token result in the 10-second deduplication cache.
pub fn put_dedup_cached(provider: &str, token_key: &str, creds: &RefreshedCredentials) {
    if token_key.is_empty() || creds.unrecoverable {
        return;
    }
    let key = format!("{provider}:{token_key}");
    let Ok(mut cache) = DEDUP_CACHE.lock() else {
        return;
    };
    let now = Instant::now();
    if cache.len() > 512 {
        cache.retain(|_, (at, _)| now.duration_since(*at) < DEDUP_TTL);
    }
    cache.insert(key, (now, creds.clone()));
}

/// Run an async OAuth refresh closure with 10-second `(provider, refresh_token)` deduplication.
pub async fn with_dedup_refresh<F, Fut>(
    provider: &str,
    token_key: &str,
    refresh_fn: F,
) -> Option<RefreshedCredentials>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<RefreshedCredentials>>,
{
    if let Some(hit) = get_dedup_cached(provider, token_key) {
        return Some(hit);
    }
    let res = refresh_fn().await;
    if let Some(ref creds) = res {
        if creds.has_credential_update() {
            put_dedup_cached(provider, token_key, creds);
        }
    }
    res
}

/// Classify non-retryable OAuth token-refresh failures (`isUnrecoverableRefreshError`).
///
/// Stopping immediately prevents hammering IdPs and revoking rotating refresh chains.
pub fn is_unrecoverable_refresh_error(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 401 | 403) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    [
        "invalid_grant",
        "refresh_token_reused",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "token_revoked",
        "revoked",
        "invalid_refresh_token",
        "unauthorized_client",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Secret;

    #[test]
    fn detects_unrecoverable_oauth_errors() {
        assert!(is_unrecoverable_refresh_error(
            400,
            r#"{"error":"invalid_grant","error_description":"Token has been revoked"}"#
        ));
        assert!(is_unrecoverable_refresh_error(401, "refresh_token_reused"));
        assert!(!is_unrecoverable_refresh_error(502, "invalid_grant"));
        assert!(!is_unrecoverable_refresh_error(400, "temporary_failure"));
    }

    #[test]
    fn dedup_cache_returns_recent_result() {
        let r = RefreshedCredentials {
            access_token: Some(Secret::new("tok-123")),
            ..Default::default()
        };
        put_dedup_cached("codex", "rt-abc", &r);
        let hit = get_dedup_cached("codex", "rt-abc").expect("dedup hit");
        assert_eq!(
            hit.access_token.as_ref().map(Secret::expose),
            Some("tok-123")
        );
    }
}

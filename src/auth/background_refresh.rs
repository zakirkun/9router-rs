//! Proactive background OAuth token refresh loop
//! (reference: `src/sse/services/backgroundTokenRefresh.js`).
//!
//! Periodically scans active OAuth connections whose tokens expire within the
//! lead window and refreshes them ahead of time with per-provider staggering so
//! user requests do not hit 401/403 latency spikes.

use crate::db::Connection;
use crate::db::ConnectionFilter;
use crate::executor::DefaultExecutor;
use crate::registry;
use crate::state::AppState;
use crate::types::Credentials;
use crate::util::parse_iso_ms;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Refresh OAuth tokens at least 30 minutes before expiry.
pub const BACKGROUND_REFRESH_LEAD_MS: i64 = 30 * 60 * 1000;

/// Proactive refresh age ceiling for Codex (`codex.oauth.maxRefreshAgeMs`, 8 days).
pub const CODEX_MAX_REFRESH_AGE_MS: i64 = 8 * 24 * 60 * 60 * 1000;

/// Refresh margin for MiniMax desktop-broker leased tokens (`REFRESH_MARGIN_MS` in `minimaxCodeLease.js`).
pub const MINIMAX_LEASE_REFRESH_MARGIN_MS: i64 = 60 * 1000;

const AUTH_LEASE_PROTOCOL_VERSION: u32 = 1;
const AUTH_LEASE_MAX_FRAME_BYTES: usize = 64 * 1024;
const AUTH_LEASE_MAX_MIN_VALIDITY_MS: i64 = 5 * 60 * 1000;
const AUTH_LEASE_TIMEOUT_MS: u64 = 10_000;

static LEASE_CAP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").ok());

/// Default scan interval (5 minutes).
pub const DEFAULT_INTERVAL_MS: u64 = 5 * 60 * 1000;

/// Initial delay after server boot before the first scan (10 seconds).
pub const INITIAL_DELAY_MS: u64 = 10_000;

/// Default delay between sequential non-Google refreshes (1.5 seconds).
pub const DEFAULT_STAGGER_MS: u64 = 1_500;

/// Default delay between sequential Google (`antigravity` / `gemini-cli`) refreshes (12 seconds).
pub const DEFAULT_GOOGLE_STAGGER_MS: u64 = 12_000;

/// Per-provider proactive refresh lead time in milliseconds (`getRefreshLeadMs` in `tokenRefresh.js`).
pub fn provider_refresh_lead_ms(provider: &str) -> i64 {
    let lookup_id = if provider == "kimi-coding" {
        "kimi"
    } else {
        provider
    };
    registry::oauth_config(lookup_id)
        .and_then(|o| o.get("refreshLeadMs"))
        .and_then(Value::as_i64)
        .filter(|&ms| ms > 0)
        .unwrap_or(BACKGROUND_REFRESH_LEAD_MS)
        .max(BACKGROUND_REFRESH_LEAD_MS)
}

/// Per-provider proactive refresh max-age window (`PROVIDER_OAUTH[provider].maxRefreshAgeMs`).
pub fn provider_max_refresh_age_ms(provider: &str) -> Option<i64> {
    if let Some(ms) = registry::oauth_config(provider)
        .and_then(|o| o.get("maxRefreshAgeMs"))
        .and_then(Value::as_i64)
        .filter(|&ms| ms > 0)
    {
        return Some(ms);
    }
    if provider == "codex" {
        return Some(CODEX_MAX_REFRESH_AGE_MS);
    }
    None
}

fn parse_time_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return Some(if n < 1_000_000_000_000 { n * 1000 } else { n });
    }
    if let Some(f) = v.as_f64().filter(|f| f.is_finite()) {
        let n = f as i64;
        return Some(if n < 1_000_000_000_000 { n * 1000 } else { n });
    }
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Ok(n) = trimmed.parse::<i64>() {
            return Some(if n < 1_000_000_000_000 { n * 1000 } else { n });
        }
        return parse_iso_ms(trimmed);
    }
    None
}

/// Parse credential expiry timestamp (`expiresAt` or `tokenExpiresAt`).
pub fn connection_expiry_ms(conn: &Connection) -> Option<i64> {
    parse_time_ms(conn.get("expiresAt")).or_else(|| parse_time_ms(conn.get("tokenExpiresAt")))
}

/// Parse last refresh timestamp (`lastRefreshAt`, `lastRefresh`, or `providerSpecificData.lastRefreshAt`).
pub fn connection_last_refresh_ms(conn: &Connection) -> Option<i64> {
    parse_time_ms(conn.get("lastRefreshAt"))
        .or_else(|| parse_time_ms(conn.get("lastRefresh")))
        .or_else(|| {
            let psd = conn.provider_specific_data();
            parse_time_ms(psd.get("lastRefreshAt"))
        })
}

/// True when a connection has exceeded its provider's `maxRefreshAgeMs` staleness window
/// (`isCodexRefreshStale` in `oauthCredentialManager.js`).
pub fn is_refresh_stale_by_age(conn: &Connection, now_ms: i64, max_age_ms: i64) -> bool {
    connection_last_refresh_ms(conn).is_none_or(|last_ms| now_ms - last_ms >= max_age_ms)
}

/// True when a `minimax-code*` connection borrows tokens via the desktop auth-lease broker.
pub fn is_minimax_lease_connection(conn: &Connection) -> bool {
    conn.provider.starts_with("minimax-code") && conn.auth_type.eq_ignore_ascii_case("mcode-lease")
}

/// Evaluate whether a single active connection should be proactively refreshed or lease-renewed.
pub fn connection_needs_refresh(conn: &Connection, now_ms: i64) -> bool {
    if !conn.is_active {
        return false;
    }

    if is_minimax_lease_connection(conn) {
        if conn.access_token().is_none() {
            return true;
        }
        let Some(exp_ms) = connection_expiry_ms(conn) else {
            return true;
        };
        return exp_ms - now_ms < MINIMAX_LEASE_REFRESH_MARGIN_MS;
    }

    let normalized_auth = conn.auth_type.to_ascii_lowercase().replace('_', "");
    if normalized_auth != "oauth" {
        return false;
    }

    // GitHub Copilot exchanges its GitHub accessToken rather than using refreshToken.
    let can_refresh = if conn.provider == "github" {
        conn.access_token().is_some()
    } else {
        conn.str_field("refreshToken").is_some()
    };
    if !can_refresh {
        return false;
    }

    let lead = provider_refresh_lead_ms(&conn.provider).max(BACKGROUND_REFRESH_LEAD_MS);
    if let Some(exp_ms) = connection_expiry_ms(conn) {
        if exp_ms - now_ms < lead {
            return true;
        }
    }

    // Proactive age-based refresh for providers declaring `oauth.maxRefreshAgeMs` (e.g., Codex 8 days),
    // even when `expiresAt` appears distant (`oauthCredentialManager.js:53-57`).
    if let Some(max_age_ms) = provider_max_refresh_age_ms(&conn.provider) {
        if conn.str_field("refreshToken").is_some()
            && is_refresh_stale_by_age(conn, now_ms, max_age_ms)
        {
            return true;
        }
    }

    false
}

/// Filter active connections that should be proactively refreshed at `now_ms`.
pub fn select_connections_needing_refresh(
    connections: &[Connection],
    now_ms: i64,
) -> Vec<Connection> {
    connections
        .iter()
        .filter(|conn| connection_needs_refresh(conn, now_ms))
        .cloned()
        .collect()
}

// ── MiniMax Code desktop auth-lease renewal (`open-sse/services/minimaxCodeLease.js`) ──

/// Leased access token returned by the MiniMax Code desktop broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinimaxLeaseToken {
    pub access_token: String,
    pub expires_at_ms: i64,
    pub generation: Option<i64>,
}

fn resolve_mcode_data_dir(conn: &Connection) -> String {
    let psd = conn.provider_specific_data();
    if let Some(override_dir) = psd
        .get("mcodeDataDir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return std::fs::canonicalize(override_dir)
            .unwrap_or_else(|_| PathBuf::from(override_dir))
            .to_string_lossy()
            .to_string();
    }
    if let Ok(env_dir) = std::env::var("MINIMAX_DESKTOP_DATA_DIR") {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).to_string_lossy().to_string();
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".minimax").to_string_lossy().to_string())
        .unwrap_or_else(|| ".minimax".to_string())
}

/// Resolve the MiniMax desktop broker pipe/socket endpoint and capability file path.
pub fn resolve_mcode_lease_endpoint(data_dir: &str) -> Result<(String, PathBuf), String> {
    let p = PathBuf::from(data_dir);
    if !p.is_absolute() {
        return Err("MiniMax lease dataDir must be an absolute path".to_string());
    }
    if cfg!(windows) {
        let canonical = data_dir
            .replace('/', "\\")
            .trim_end_matches(['\\', '/'])
            .to_string();
        let digest = hex::encode(Sha256::digest(canonical.to_ascii_lowercase().as_bytes()));
        let short: String = digest.chars().take(16).collect();
        let endpoint = format!(r"\\.\pipe\mcode-auth-lease-{short}");
        let cap_file = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.cap");
        Ok((endpoint, cap_file))
    } else {
        let canonical = data_dir.trim_end_matches(['/', '\\']).to_string();
        let endpoint = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.sock")
            .to_string_lossy()
            .to_string();
        let cap_file = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.cap");
        Ok((endpoint, cap_file))
    }
}

fn read_mcode_capability(cap_file: &Path) -> Result<String, String> {
    let raw = std::fs::read_to_string(cap_file).map_err(|e| {
        format!(
            "Cannot read MiniMax capability file {}: {e}",
            cap_file.display()
        )
    })?;
    let cap = raw.trim().to_string();
    if !LEASE_CAP_RE.as_ref().is_some_and(|re| re.is_match(&cap)) {
        return Err("MiniMax capability file has unexpected content".to_string());
    }
    Ok(cap)
}

async fn send_mcode_lease_request(
    endpoint: &str,
    payload: &Value,
    timeout_ms: u64,
) -> Result<Value, String> {
    let bytes = serde_json::to_vec(payload).map_err(|e| format!("Lease encode error: {e}"))?;
    if bytes.is_empty() || bytes.len() > AUTH_LEASE_MAX_FRAME_BYTES {
        return Err("Lease frame payload out of bounds".to_string());
    }
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);

    let ep = endpoint.to_string();
    let io_fut = async move {
        #[cfg(windows)]
        let mut conn = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&ep)
            .map_err(|e| format!("Cannot reach MiniMax auth broker at {ep}: {e}"))?;
        #[cfg(unix)]
        let mut conn = tokio::net::UnixStream::connect(&ep)
            .await
            .map_err(|e| format!("Cannot reach MiniMax auth broker at {ep}: {e}"))?;
        #[cfg(not(any(windows, unix)))]
        return Err::<Value, String>(format!(
            "MiniMax auth-lease transport unsupported on this platform ({ep})"
        ));

        #[cfg(any(windows, unix))]
        {
            conn.write_all(&frame)
                .await
                .map_err(|e| format!("Failed writing to MiniMax auth broker: {e}"))?;

            let mut len_buf = [0u8; 4];
            conn.read_exact(&mut len_buf)
                .await
                .map_err(|_| "MiniMax auth broker closed the connection early".to_string())?;
            let resp_len = u32::from_be_bytes(len_buf) as usize;
            if resp_len == 0 || resp_len > AUTH_LEASE_MAX_FRAME_BYTES {
                return Err("MiniMax auth broker sent an invalid frame length".to_string());
            }
            let mut body = vec![0u8; resp_len];
            conn.read_exact(&mut body)
                .await
                .map_err(|_| "MiniMax auth broker closed the connection early".to_string())?;
            serde_json::from_slice::<Value>(&body)
                .map_err(|_| "MiniMax auth broker sent a non-JSON frame".to_string())
        }
    };

    let response = tokio::time::timeout(Duration::from_millis(timeout_ms), io_fut)
        .await
        .map_err(|_| format!("MiniMax auth broker did not respond within {timeout_ms}ms"))??;

    if response.get("ok") == Some(&Value::Bool(true)) {
        return Ok(response.get("result").cloned().unwrap_or(Value::Null));
    }
    let code = response
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("INTERNAL_ERROR");
    Err(format!("MiniMax auth broker error: {code}"))
}

/// Request a fresh leased access token from the MiniMax desktop broker.
pub async fn renew_minimax_lease(conn: &Connection) -> Result<MinimaxLeaseToken, String> {
    let data_dir = resolve_mcode_data_dir(conn);
    let (endpoint, cap_file) = resolve_mcode_lease_endpoint(&data_dir)?;
    let capability = read_mcode_capability(&cap_file)?;
    let req_id = format!("9r-lease-{}", chrono::Utc::now().timestamp_millis());
    let result = send_mcode_lease_request(
        &endpoint,
        &json!({
            "version": AUTH_LEASE_PROTOCOL_VERSION,
            "requestId": req_id,
            "capability": capability,
            "method": "lease",
            "minValidityMs": AUTH_LEASE_MAX_MIN_VALIDITY_MS,
        }),
        AUTH_LEASE_TIMEOUT_MS,
    )
    .await?;

    let access_token = result
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "MiniMax auth broker response missing accessToken".to_string())?
        .to_string();
    let expires_at_ms = parse_time_ms(result.get("expiresAtMs"))
        .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() + AUTH_LEASE_MAX_MIN_VALIDITY_MS);
    let generation = result.get("generation").and_then(Value::as_i64);
    Ok(MinimaxLeaseToken {
        access_token,
        expires_at_ms,
        generation,
    })
}

fn iso_from_epoch_ms(ms: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .unwrap_or_else(chrono::Utc::now)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(default)
}

fn stagger_delay_ms(provider: &str) -> u64 {
    if matches!(provider, "antigravity" | "gemini-cli") {
        env_u64("BG_REFRESH_GOOGLE_DELAY_MS", DEFAULT_GOOGLE_STAGGER_MS)
    } else {
        env_u64("BG_REFRESH_DELAY_MS", DEFAULT_STAGGER_MS)
    }
}

/// Run a single refresh sweep across active connections (fail-open).
pub async fn run_refresh_sweep(state: &AppState) -> usize {
    let connections = match state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: None,
            is_active: Some(true),
        })
        .await
    {
        Ok(list) => list,
        Err(err) => {
            tracing::warn!(error = %err, "background token refresh failed to load connections");
            return 0;
        }
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let due = select_connections_needing_refresh(&connections, now_ms);
    if due.is_empty() {
        return 0;
    }

    tracing::debug!(count = due.len(), "background token refresh sweep starting");
    let mut refreshed_count = 0usize;

    for (idx, conn) in due.iter().enumerate() {
        let lock = crate::executor::refresh_lock::connection_refresh_lock(&conn.id);
        let _guard = lock.lock().await;

        // Reload fresh connection from DB inside the lock to avoid double-spending rotating tokens.
        let fresh_conn = match state.db.get_provider_connection_by_id(&conn.id).await {
            Ok(Some(c)) => c,
            _ => conn.clone(),
        };
        let now_inner = chrono::Utc::now().timestamp_millis();
        if !connection_needs_refresh(&fresh_conn, now_inner) {
            continue;
        }

        if is_minimax_lease_connection(&fresh_conn) {
            match renew_minimax_lease(&fresh_conn).await {
                Ok(lease) => {
                    let mut patch = Map::new();
                    patch.insert("accessToken".into(), json!(lease.access_token));
                    patch.insert(
                        "expiresAt".into(),
                        json!(iso_from_epoch_ms(lease.expires_at_ms)),
                    );
                    let mut merged_psd = fresh_conn.provider_specific_data();
                    merged_psd.insert("leaseExpiresAtMs".into(), json!(lease.expires_at_ms));
                    if let Some(generation) = lease.generation {
                        merged_psd.insert("leaseGeneration".into(), json!(generation));
                    }
                    patch.insert("providerSpecificData".into(), Value::Object(merged_psd));
                    patch.insert("lastRefreshAt".into(), json!(crate::db::now_iso()));
                    patch.insert("testStatus".into(), json!("active"));
                    match state
                        .db
                        .update_provider_connection(&fresh_conn.id, patch)
                        .await
                    {
                        Ok(_) => {
                            refreshed_count += 1;
                            tracing::info!(
                                provider = %fresh_conn.provider,
                                connection_id = %fresh_conn.id,
                                generation = ?lease.generation,
                                "renewed MiniMax desktop auth lease"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                provider = %fresh_conn.provider,
                                connection_id = %fresh_conn.id,
                                error = %err,
                                "failed to persist renewed MiniMax lease"
                            );
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        provider = %fresh_conn.provider,
                        connection_id = %fresh_conn.id,
                        error = %err,
                        "MiniMax desktop auth lease renewal failed (swallowed)"
                    );
                }
            }
        } else {
            let executor = DefaultExecutor::new(&fresh_conn.provider);
            let creds = Credentials::from_connection(&fresh_conn);
            if let Some(refreshed) = executor.refresh_credentials(&state.http, &creds).await {
                if refreshed.has_credential_update() {
                    let mut patch = Map::new();
                    if let Some(tok) = &refreshed.access_token {
                        patch.insert("accessToken".into(), json!(tok.expose()));
                    }
                    if let Some(rt) = &refreshed.refresh_token {
                        patch.insert("refreshToken".into(), json!(rt.expose()));
                    }
                    if let Some(idt) = &refreshed.id_token {
                        patch.insert("idToken".into(), json!(idt.expose()));
                    }
                    if let Some(ak) = &refreshed.api_key {
                        patch.insert("apiKey".into(), json!(ak.expose()));
                    }
                    if !refreshed.psd_updates.is_empty() {
                        let mut merged_psd = fresh_conn.provider_specific_data();
                        for (k, v) in &refreshed.psd_updates {
                            merged_psd.insert(k.clone(), v.clone());
                        }
                        patch.insert(
                            "providerSpecificData".into(),
                            serde_json::Value::Object(merged_psd),
                        );
                    }
                    if let Some(secs) = refreshed.expires_in {
                        let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
                        patch.insert(
                            "expiresAt".into(),
                            json!(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
                        );
                    }
                    patch.insert("lastRefreshAt".into(), json!(crate::db::now_iso()));
                    patch.insert("testStatus".into(), json!("active"));
                    match state
                        .db
                        .update_provider_connection(&fresh_conn.id, patch)
                        .await
                    {
                        Ok(_) => {
                            refreshed_count += 1;
                            tracing::info!(
                                provider = %fresh_conn.provider,
                                connection_id = %fresh_conn.id,
                                "proactively refreshed OAuth token"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                provider = %fresh_conn.provider,
                                connection_id = %fresh_conn.id,
                                error = %err,
                                "failed to persist refreshed OAuth token"
                            );
                        }
                    }
                }
            } else {
                tracing::debug!(
                    provider = %fresh_conn.provider,
                    connection_id = %fresh_conn.id,
                    "proactive OAuth refresh skipped or returned no token"
                );
            }
        }

        if idx + 1 < due.len() {
            let base = stagger_delay_ms(&fresh_conn.provider);
            let jitter = (chrono::Utc::now().timestamp_subsec_millis() as u64) % (base / 4 + 1);
            let delay = Duration::from_millis(base + jitter);
            tokio::select! {
                _ = state.shutdown_notify.notified() => return refreshed_count,
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    refreshed_count
}

/// Spawn the proactive background OAuth refresh loop tied to `state.shutdown_notify`.
pub fn spawn_background_token_refresh(state: AppState) -> tokio::task::JoinHandle<()> {
    let disabled = std::env::var("DISABLE_BACKGROUND_TOKEN_REFRESH")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
    if disabled {
        tracing::info!("background token refresh disabled via DISABLE_BACKGROUND_TOKEN_REFRESH");
        return tokio::spawn(async {});
    }
    let interval_ms = env_u64("BG_REFRESH_INTERVAL_MS", DEFAULT_INTERVAL_MS);
    tokio::spawn(async move {
        tokio::select! {
            _ = state.shutdown_notify.notified() => return,
            _ = tokio::time::sleep(Duration::from_millis(INITIAL_DELAY_MS)) => {}
        }

        loop {
            let _ = run_refresh_sweep(&state).await;
            tokio::select! {
                _ = state.shutdown_notify.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(interval_ms)) => {}
            }
        }
        tracing::debug!("background token refresh task exited cleanly");
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_conn(
        provider: &str,
        auth_type: &str,
        is_active: bool,
        refresh_token: Option<&str>,
        expires_at: Option<&str>,
    ) -> Connection {
        let mut obj = Map::new();
        obj.insert("id".into(), json!("c1"));
        obj.insert("provider".into(), json!(provider));
        obj.insert("authType".into(), json!(auth_type));
        obj.insert("isActive".into(), json!(is_active));
        obj.insert("accessToken".into(), json!("tok-access"));
        if let Some(rt) = refresh_token {
            obj.insert("refreshToken".into(), json!(rt));
        }
        if let Some(exp) = expires_at {
            obj.insert("expiresAt".into(), json!(exp));
        }
        Connection::from_value(&obj)
    }

    #[test]
    fn selects_only_due_active_oauth_connections() {
        let now = chrono::Utc::now();
        let now_ms = now.timestamp_millis();
        let soon = (now + chrono::Duration::minutes(10))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let far = (now + chrono::Duration::hours(6))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();

        let conns = vec![
            make_conn("claude", "oauth", true, Some("rt-1"), Some(&soon)),
            make_conn("claude", "oauth", true, Some("rt-2"), Some(&far)),
            make_conn("claude", "oauth", false, Some("rt-3"), Some(&soon)),
            make_conn("openai", "apikey", true, Some("rt-4"), Some(&soon)),
            make_conn("codex", "oauth", true, None, Some(&soon)),
            make_conn("github", "oauth", true, None, Some(&soon)),
        ];

        let selected = select_connections_needing_refresh(&conns, now_ms);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].provider, "claude");
        assert_eq!(selected[1].provider, "github");
    }

    #[test]
    fn max_refresh_age_triggers_codex_eight_day_proactive_refresh() {
        let now = chrono::Utc::now();
        let now_ms = now.timestamp_millis();
        let far_future = (now + chrono::Duration::days(30))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let nine_days_ago = (now - chrono::Duration::days(9))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let two_days_ago = (now - chrono::Duration::days(2))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();

        assert_eq!(
            provider_max_refresh_age_ms("codex"),
            Some(CODEX_MAX_REFRESH_AGE_MS)
        );

        let make_codex = |id: &str, rt: Option<&str>, last_refresh: Option<&str>| {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(id));
            obj.insert("provider".into(), json!("codex"));
            obj.insert("authType".into(), json!("oauth"));
            obj.insert("isActive".into(), json!(true));
            obj.insert("accessToken".into(), json!("tok"));
            obj.insert("expiresAt".into(), json!(far_future));
            if let Some(r) = rt {
                obj.insert("refreshToken".into(), json!(r));
            }
            if let Some(lr) = last_refresh {
                obj.insert("lastRefreshAt".into(), json!(lr));
            }
            Connection::from_value(&obj)
        };

        let conns = vec![
            // Stale (>8 days): eligible despite distant expiresAt
            make_codex("codex-stale", Some("rt-stale"), Some(&nine_days_ago)),
            // Missing lastRefreshAt: treated as stale -> eligible
            make_codex("codex-never", Some("rt-never"), None),
            // Recently refreshed (2 days ago): NOT eligible
            make_codex("codex-fresh", Some("rt-fresh"), Some(&two_days_ago)),
            // Missing refreshToken: NOT eligible
            make_codex("codex-nort", None, Some(&nine_days_ago)),
        ];

        let selected = select_connections_needing_refresh(&conns, now_ms);
        let ids: Vec<&str> = selected.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["codex-stale", "codex-never"]);
    }

    #[test]
    fn minimax_lease_connections_selected_and_endpoint_resolved() {
        let now = chrono::Utc::now();
        let now_ms = now.timestamp_millis();
        let expiring_soon = (now + chrono::Duration::seconds(30))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        let fresh_lease = (now + chrono::Duration::minutes(4))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();

        let make_lease = |id: &str, provider: &str, token: Option<&str>, exp: Option<&str>| {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(id));
            obj.insert("provider".into(), json!(provider));
            obj.insert("authType".into(), json!("mcode-lease"));
            obj.insert("isActive".into(), json!(true));
            if let Some(t) = token {
                obj.insert("accessToken".into(), json!(t));
            }
            if let Some(e) = exp {
                obj.insert("expiresAt".into(), json!(e));
            }
            Connection::from_value(&obj)
        };

        let conns = vec![
            make_lease("mm-soon", "minimax-code", Some("tok"), Some(&expiring_soon)),
            make_lease(
                "mm-fresh",
                "minimax-code-global",
                Some("tok"),
                Some(&fresh_lease),
            ),
            make_lease(
                "mm-missing-tok",
                "minimax-code-global",
                None,
                Some(&fresh_lease),
            ),
        ];
        let selected = select_connections_needing_refresh(&conns, now_ms);
        let ids: Vec<&str> = selected.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["mm-soon", "mm-missing-tok"]);

        assert!(resolve_mcode_lease_endpoint("relative/path").is_err());
        #[cfg(windows)]
        {
            let (ep, cap) = resolve_mcode_lease_endpoint(r"C:\Users\demo\.minimax").unwrap();
            assert!(ep.starts_with(r"\\.\pipe\mcode-auth-lease-"));
            assert_eq!(ep.len(), r"\\.\pipe\mcode-auth-lease-".len() + 16);
            assert!(cap.ends_with(r"run\mcode-auth-lease-v1.cap"));
        }
        #[cfg(unix)]
        {
            let (ep, cap) = resolve_mcode_lease_endpoint("/tmp/mcode-test").unwrap();
            assert_eq!(ep, "/tmp/mcode-test/run/mcode-auth-lease-v1.sock");
            assert_eq!(
                cap,
                PathBuf::from("/tmp/mcode-test/run/mcode-auth-lease-v1.cap")
            );
        }
    }
}

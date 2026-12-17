//! Proactive background OAuth token refresh loop
//! (reference: `src/sse/services/backgroundTokenRefresh.js`).
//!
//! Periodically scans active OAuth connections whose tokens expire within the
//! lead window and refreshes them ahead of time with per-provider staggering so
//! user requests do not hit 401/403 latency spikes.

use crate::db::Connection;
use crate::db::ConnectionFilter;
use crate::executor::DefaultExecutor;
use crate::state::AppState;
use crate::types::Credentials;
use crate::util::parse_iso_ms;
use serde_json::{json, Map};
use std::time::Duration;

/// Refresh OAuth tokens at least 30 minutes before expiry.
pub const BACKGROUND_REFRESH_LEAD_MS: i64 = 30 * 60 * 1000;

/// Default scan interval (5 minutes).
pub const DEFAULT_INTERVAL_MS: u64 = 5 * 60 * 1000;

/// Initial delay after server boot before the first scan (10 seconds).
pub const INITIAL_DELAY_MS: u64 = 10_000;

/// Default delay between sequential non-Google refreshes (1.5 seconds).
pub const DEFAULT_STAGGER_MS: u64 = 1_500;

/// Default delay between sequential Google (`antigravity` / `gemini-cli`) refreshes (12 seconds).
pub const DEFAULT_GOOGLE_STAGGER_MS: u64 = 12_000;

/// Per-provider proactive refresh lead time in milliseconds.
pub fn provider_refresh_lead_ms(provider: &str) -> i64 {
    match provider {
        "claude" | "codex" | "antigravity" | "gemini-cli" => 45 * 60 * 1000,
        _ => BACKGROUND_REFRESH_LEAD_MS,
    }
}

/// Filter active connections that should be proactively refreshed at `now_ms`.
pub fn select_connections_needing_refresh(
    connections: &[Connection],
    now_ms: i64,
) -> Vec<Connection> {
    let mut selected = Vec::new();
    for conn in connections {
        if !conn.is_active {
            continue;
        }
        if conn.auth_type != "oauth" {
            continue;
        }
        // GitHub Copilot exchanges its GitHub accessToken rather than using refreshToken.
        let can_refresh = if conn.provider == "github" {
            conn.access_token().is_some()
        } else {
            conn.str_field("refreshToken").is_some()
        };
        if !can_refresh {
            continue;
        }
        let Some(exp_ms) = conn.str_field("expiresAt").and_then(parse_iso_ms) else {
            continue;
        };
        let lead = provider_refresh_lead_ms(&conn.provider).max(BACKGROUND_REFRESH_LEAD_MS);
        if exp_ms - now_ms < lead {
            selected.push(conn.clone());
        }
    }
    selected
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
        let fresh_exp = fresh_conn.str_field("expiresAt").and_then(parse_iso_ms);
        let lead = provider_refresh_lead_ms(&fresh_conn.provider).max(BACKGROUND_REFRESH_LEAD_MS);
        let now_inner = chrono::Utc::now().timestamp_millis();
        if let Some(exp_ms) = fresh_exp {
            if exp_ms - now_inner >= lead {
                continue;
            }
        }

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
}

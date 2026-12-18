//! Account selection, locking and recovery
//! (reference: `src/sse/services/auth.js`).

use crate::db::proxy_pools::ProxyPoolFilter;
use crate::db::{now_iso, Connection, ConnectionFilter, Db, DbError};
use crate::error::format_retry_after;
use crate::registry;
use crate::routing::fallback::{
    build_model_lock_update, check_fallback_error, earliest_model_lock_until_ms,
    github_monthly_reset_ms, is_model_lock_active, MAX_RATE_LIMIT_COOLDOWN_MS, MODEL_LOCK_ALL,
    MODEL_LOCK_PREFIX,
};
use crate::secret::Secret;
use crate::types::Credentials;
use crate::util::parse_iso_ms;
use rand::Rng;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use tokio::sync::Mutex;

static PROXY_POOL_ROTATE_STATE: LazyLock<std::sync::Mutex<HashMap<String, usize>>> =
    LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// `pickProxyPoolId(poolIds, strategy, providerId)` (`src/lib/network/connectionProxy.js`).
fn pick_proxy_pool_id(pool_ids: &[String], strategy: &str, provider_id: &str) -> Option<String> {
    if pool_ids.is_empty() {
        return None;
    }
    if pool_ids.len() == 1 {
        return pool_ids.first().cloned();
    }
    match strategy {
        "round-robin" => {
            let idx = if let Ok(mut guard) = PROXY_POOL_ROTATE_STATE.lock() {
                let next = guard
                    .get(provider_id)
                    .map(|prev| (prev + 1) % pool_ids.len())
                    .unwrap_or(0);
                guard.insert(provider_id.to_string(), next);
                next
            } else {
                0
            };
            pool_ids.get(idx).cloned()
        }
        "random" => {
            let idx = rand::rng().random_range(0..pool_ids.len());
            pool_ids.get(idx).cloned()
        }
        _ => pool_ids.first().cloned(),
    }
}

/// Coordinates round-robin updates so concurrent requests don't race on the same slot.
#[derive(Debug, Default)]
pub struct CredentialSelector {
    selection_mutex: Mutex<()>,
}

/// Outcome of [`CredentialSelector::get_provider_credentials`].
#[derive(Debug, Clone)]
pub enum CredentialLookup {
    /// Selected an available account.
    Found(Box<Credentials>),
    /// Every account for the provider is currently rate-limited / model-locked.
    AllRateLimited {
        retry_after_ms: i64,
        retry_after_human: String,
        last_error: Option<String>,
        last_error_code: Option<u16>,
    },
    /// No active/non-excluded credentials remain.
    None,
}

impl CredentialSelector {
    pub fn new() -> Self {
        Self::default()
    }

    /// `getProviderCredentials(provider, excludeConnectionIds, model)`.
    pub async fn get_provider_credentials(
        &self,
        db: &Db,
        provider: &str,
        exclude: &HashSet<String>,
        model: Option<&str>,
    ) -> Result<CredentialLookup, DbError> {
        let _guard = self.selection_mutex.lock().await;
        let provider_id = registry::resolve_provider_alias(provider);

        // Virtual connection for no-auth free providers (with optional proxy pool from settings,
        // matching `src/sse/services/auth.js:80-105`).
        if registry::is_no_auth_provider(&provider_id) {
            let settings = db.get_settings().await?;
            let override_cfg = settings.provider_strategy(&provider_id);
            let strategy = override_cfg
                .and_then(|o| o.get("rotateStrategy"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("none");
            let mut picked_id = override_cfg
                .and_then(|o| o.get("proxyPoolId"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if strategy != "none" {
                let active_pools = db
                    .get_proxy_pools(ProxyPoolFilter {
                        is_active: Some(true),
                        test_status: None,
                    })
                    .await
                    .unwrap_or_default();
                let pool_ids: Vec<String> = active_pools
                    .into_iter()
                    .filter(|p| {
                        p.get("proxyUrl")
                            .and_then(Value::as_str)
                            .is_some_and(|u| !u.trim().is_empty())
                    })
                    .filter_map(|p| p.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect();
                picked_id = pick_proxy_pool_id(&pool_ids, strategy, &provider_id);
            }
            let mut psd = Map::new();
            psd.insert(
                "proxyPoolId".into(),
                json!(picked_id.as_deref().unwrap_or("")),
            );
            hydrate_connection_proxy(db, &mut psd).await;
            return Ok(CredentialLookup::Found(Box::new(Credentials {
                connection_id: Some("noauth".to_string()),
                connection_name: Some("Public".to_string()),
                access_token: Some(Secret::new("public")),
                provider_specific_data: psd,
                available_account_count: 1,
                no_auth: true,
                ..Credentials::default()
            })));
        }

        let connections = db
            .get_provider_connections(ConnectionFilter {
                provider: Some(provider_id.clone()),
                is_active: Some(true),
            })
            .await?;
        if connections.is_empty() {
            return Ok(CredentialLookup::None);
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let is_azure = provider_id == "azure" && model.is_some();
        let azure_pool_owns_model = is_azure
            && model.is_some_and(|m| {
                connections
                    .iter()
                    .any(|c| azure_deployment_pool(c).iter().any(|d| d == m))
            });
        let available: Vec<&Connection> = connections
            .iter()
            .filter(|c| {
                if exclude.contains(&c.id) || is_model_lock_active(c, model, now_ms) {
                    return false;
                }
                if let Some(m) = model {
                    if is_azure {
                        let psd = c.provider_specific_data();
                        let mode = psd.get("deploymentMode").and_then(Value::as_str);
                        if mode == Some("pool") {
                            if !azure_deployment_pool(c).iter().any(|d| d == m) {
                                return false;
                            }
                        } else if azure_pool_owns_model
                            && psd.get("deployment").and_then(Value::as_str) != Some(m)
                        {
                            return false;
                        }
                    }
                    if provider_id == "antigravity"
                        && crate::routing::quota_guard::antigravity_model_exhausted_until_ms(
                            &c.id, m, now_ms,
                        )
                        .is_some()
                    {
                        return false;
                    }
                    if provider_id == "codex" {
                        let psd = c.provider_specific_data();
                        if let Some(arr) = psd.get("enabledModels").and_then(Value::as_array) {
                            if !arr.is_empty() && !arr.iter().any(|x| x.as_str() == Some(m)) {
                                return false;
                            }
                        }
                    }
                }
                true
            })
            .collect();

        if available.is_empty() {
            let locked: Vec<&Connection> = connections
                .iter()
                .filter(|c| is_model_lock_active(c, model, now_ms))
                .collect();
            let db_earliest = locked
                .iter()
                .filter_map(|c| earliest_model_lock_until_ms(c, now_ms))
                .min();
            let ag_earliest = if provider_id == "antigravity" {
                model.and_then(|m| {
                    connections
                        .iter()
                        .filter_map(|c| {
                            crate::routing::quota_guard::antigravity_model_exhausted_until_ms(
                                &c.id, m, now_ms,
                            )
                        })
                        .min()
                })
            } else {
                None
            };
            let earliest = match (db_earliest, ag_earliest) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            if let Some(earliest_ms) = earliest {
                let first = locked.first();
                let last_error = first
                    .and_then(|c| c.str_field("lastError"))
                    .map(str::to_string)
                    .or_else(|| {
                        ag_earliest.map(|_| "Antigravity model quota exhausted".to_string())
                    });
                let last_error_code = first
                    .and_then(|c| c.get("errorCode"))
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                    .or_else(|| ag_earliest.map(|_| 429));
                return Ok(CredentialLookup::AllRateLimited {
                    retry_after_ms: earliest_ms,
                    retry_after_human: format_retry_after(earliest_ms, now_ms),
                    last_error,
                    last_error_code,
                });
            }
            return Ok(CredentialLookup::None);
        }

        let settings = db.get_settings().await?;
        let strategy = settings.fallback_strategy(&provider_id);
        let available_count = available.len();

        let chosen = if strategy == "round-robin" {
            let sticky_limit = settings.sticky_round_robin_limit(&provider_id);
            let mut by_recency = available.clone();
            by_recency.sort_by(|a, b| compare_recency_desc(a, b));
            let Some(&current) = by_recency.first() else {
                return Ok(CredentialLookup::None);
            };
            let current_count = current.consecutive_use_count();

            if current.last_used_at().is_some() && current_count < sticky_limit {
                let mut patch = Map::new();
                patch.insert("lastUsedAt".into(), json!(now_iso()));
                patch.insert("consecutiveUseCount".into(), json!(current_count + 1));
                let _ = db.update_provider_connection(&current.id, patch).await;
                current
            } else {
                let mut by_oldest = available;
                by_oldest.sort_by(|a, b| compare_oldest_first(a, b));
                let Some(&picked) = by_oldest.first() else {
                    return Ok(CredentialLookup::None);
                };
                let mut patch = Map::new();
                patch.insert("lastUsedAt".into(), json!(now_iso()));
                patch.insert("consecutiveUseCount".into(), json!(1));
                let _ = db.update_provider_connection(&picked.id, patch).await;
                picked
            }
        } else {
            let Some(&first) = available.first() else {
                return Ok(CredentialLookup::None);
            };
            first
        };

        let mut creds = connection_to_credentials(chosen, available_count);
        hydrate_connection_proxy(db, &mut creds.provider_specific_data).await;
        Ok(CredentialLookup::Found(Box::new(creds)))
    }

    /// `getProviderCredentials` plus out-of-band live usage recovery for locked Claude/Codex
    /// accounts (`src/sse/services/auth.js:39-58`).
    pub async fn get_provider_credentials_with_recovery(
        &self,
        db: &Db,
        clients: &crate::executor::HttpClients,
        provider: &str,
        exclude: &HashSet<String>,
        model: Option<&str>,
    ) -> Result<CredentialLookup, DbError> {
        let provider_id = registry::resolve_provider_alias(provider);
        let first = self
            .get_provider_credentials(db, provider, exclude, model)
            .await?;

        if matches!(provider_id.as_str(), "claude" | "codex") {
            match &first {
                CredentialLookup::AllRateLimited { .. } => {
                    // Run out-of-band usage probe OUTSIDE `selection_mutex`.
                    let recovered = crate::routing::quota_guard::recover_rate_limit_locks(
                        db,
                        clients,
                        &provider_id,
                        model,
                    )
                    .await;
                    if recovered {
                        return self
                            .get_provider_credentials(db, provider, exclude, model)
                            .await;
                    }
                }
                CredentialLookup::Found(_) => {
                    let db_c = db.clone();
                    let clients_c = clients.clone();
                    let pid_c = provider_id;
                    let model_c = model.map(str::to_string);
                    tokio::spawn(async move {
                        let _ = crate::routing::quota_guard::recover_rate_limit_locks(
                            &db_c,
                            &clients_c,
                            &pid_c,
                            model_c.as_deref(),
                        )
                        .await;
                    });
                }
                CredentialLookup::None => {}
            }
        }

        Ok(first)
    }
}

/// `getAzureDeploymentPool(data)` (`open-sse/providers/azureDeployment.js`):
/// returns trimmed non-empty strings from `enabledModels` when `deploymentMode === "pool"`
/// (with backward-compat fallback to legacy `deployments` array if `enabledModels` is absent).
fn azure_deployment_pool(c: &Connection) -> Vec<String> {
    let psd = c.provider_specific_data();
    if psd.get("deploymentMode").and_then(Value::as_str) != Some("pool") {
        return Vec::new();
    }
    let mut out = Vec::new();
    if let Some(arr) = psd.get("enabledModels").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(s.to_string());
            }
        }
        return out;
    }
    if let Some(arr) = psd.get("deployments").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                out.push(s.to_string());
            } else if let Some(s) = item
                .get("name")
                .or_else(|| item.get("deployment"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Resolve `proxyPoolId` → `proxyPools` row into `providerSpecificData`
/// matching `resolveConnectionProxyConfig` (`src/lib/network/connectionProxy.js`).
async fn hydrate_connection_proxy(db: &Db, psd: &mut Map<String, Value>) {
    let raw_pool_id = psd
        .get("proxyPoolId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let pool_id = if raw_pool_id == "__none__" {
        String::new()
    } else {
        raw_pool_id
    };

    let legacy_enabled = psd.get("connectionProxyEnabled") == Some(&Value::Bool(true));
    let legacy_url = psd
        .get("connectionProxyUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let legacy_no_proxy = psd
        .get("connectionNoProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let mut pool_strict_proxy = false;
    if !pool_id.is_empty() {
        if let Ok(Some(pool)) = db.get_proxy_pool_by_id(&pool_id).await {
            let strict = pool.get("strictProxy") == Some(&Value::Bool(true));
            pool_strict_proxy = strict;
            let is_active = pool.get("isActive") == Some(&Value::Bool(true));
            let proxy_url = pool
                .get("proxyUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let no_proxy = pool
                .get("noProxy")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let pool_type = pool.get("type").and_then(Value::as_str).unwrap_or("http");

            if is_active && !proxy_url.is_empty() {
                if matches!(pool_type, "vercel" | "cloudflare" | "deno" | "netlify") {
                    psd.insert("connectionProxyEnabled".into(), json!(false));
                    psd.insert("connectionProxyUrl".into(), json!(""));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("connectionProxyPoolId".into(), json!(pool_id));
                    psd.insert("vercelRelayUrl".into(), json!(proxy_url));
                    psd.insert("strictProxy".into(), json!(strict));
                } else {
                    psd.insert("connectionProxyEnabled".into(), json!(true));
                    psd.insert("connectionProxyUrl".into(), json!(proxy_url));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("connectionProxyPoolId".into(), json!(pool_id));
                    psd.insert("vercelRelayUrl".into(), json!(""));
                    psd.insert("strictProxy".into(), json!(strict));
                }
                return;
            }
        }
    }

    // Legacy proxy fallback or no proxy config (preserving strictProxy guarantee from pool).
    psd.insert("connectionProxyEnabled".into(), json!(legacy_enabled));
    psd.insert("connectionProxyUrl".into(), json!(legacy_url));
    psd.insert("connectionNoProxy".into(), json!(legacy_no_proxy));
    psd.insert(
        "connectionProxyPoolId".into(),
        if pool_id.is_empty() {
            Value::Null
        } else {
            json!(pool_id)
        },
    );
    psd.insert("vercelRelayUrl".into(), json!(""));
    psd.insert("strictProxy".into(), json!(pool_strict_proxy));
}

fn priority_of(c: &Connection) -> i64 {
    match c.priority {
        Some(p) if p != 0 => p,
        _ => 999,
    }
}

/// Most recently used first; unused sorted after used; tie-break by priority.
fn compare_recency_desc(a: &Connection, b: &Connection) -> std::cmp::Ordering {
    match (
        a.last_used_at().and_then(parse_iso_ms),
        b.last_used_at().and_then(parse_iso_ms),
    ) {
        (None, None) => priority_of(a).cmp(&priority_of(b)),
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(ta), Some(tb)) => tb.cmp(&ta),
    }
}

/// Never-used first, then oldest `lastUsedAt`; tie-break by priority.
fn compare_oldest_first(a: &Connection, b: &Connection) -> std::cmp::Ordering {
    match (
        a.last_used_at().and_then(parse_iso_ms),
        b.last_used_at().and_then(parse_iso_ms),
    ) {
        (None, None) => priority_of(a).cmp(&priority_of(b)),
        (None, Some(_)) => std::cmp::Ordering::Less,
        (Some(_), None) => std::cmp::Ordering::Greater,
        (Some(ta), Some(tb)) => ta.cmp(&tb),
    }
}

fn connection_to_credentials(c: &Connection, available_account_count: usize) -> Credentials {
    let psd = c.provider_specific_data();
    let copilot_token = psd
        .get("copilotToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(Secret::new);
    let raw_conn = match c.to_value() {
        Value::Object(m) => Some(m),
        _ => None,
    };
    Credentials {
        connection_id: Some(c.id.clone()),
        connection_name: Some(c.display_name()),
        auth_type: Some(c.auth_type.clone()),
        api_key: c.api_key().map(Secret::new),
        access_token: c.access_token().map(Secret::new),
        refresh_token: c.str_field("refreshToken").map(Secret::new),
        id_token: c.str_field("idToken").map(Secret::new),
        expires_at: c.str_field("expiresAt").map(str::to_string),
        expires_in: c.get("expiresIn").and_then(Value::as_i64),
        last_refresh_at: c.str_field("lastRefreshAt").map(str::to_string),
        project_id: c.str_field("projectId").map(str::to_string),
        copilot_token,
        provider_specific_data: psd,
        raw_headers: Default::default(),
        runtime_transport: None,
        client_session_id: None,
        available_account_count,
        test_status: c.str_field("testStatus").map(str::to_string),
        last_error: c.str_field("lastError").map(str::to_string),
        connection: raw_conn,
        no_auth: false,
    }
}

/// `markAccountUnavailable(connectionId, status, errorText, provider, model, resetsAtMs)`.
/// Returns `(should_fallback, cooldown_ms)`.
pub async fn mark_account_unavailable(
    db: &Db,
    connection_id: &str,
    status: u16,
    error_text: &str,
    provider: Option<&str>,
    model: Option<&str>,
    resets_at_ms: Option<i64>,
) -> Result<(bool, i64), DbError> {
    if connection_id.is_empty() || connection_id == "noauth" {
        return Ok((false, 0));
    }
    let conn = db.get_provider_connection_by_id(connection_id).await?;
    let backoff_level = conn.as_ref().map(Connection::backoff_level).unwrap_or(0);
    let resolved_provider = provider.map(registry::resolve_provider_alias);
    let now_ms = chrono::Utc::now().timestamp_millis();

    let github_reset = github_monthly_reset_ms(status, error_text, resolved_provider.as_deref());
    let (should_fallback, cooldown_ms, new_backoff) = if let Some(reset_ms) = github_reset {
        (true, (reset_ms - now_ms).max(1000), 0)
    } else if let Some(reset_ms) = resets_at_ms.filter(|&ms| ms > now_ms) {
        let diff = reset_ms - now_ms;
        let cd = if matches!(
            resolved_provider.as_deref(),
            Some("antigravity") | Some("claude")
        ) {
            diff
        } else {
            diff.min(MAX_RATE_LIMIT_COOLDOWN_MS)
        };
        (true, cd, 0)
    } else {
        let d = check_fallback_error(
            status,
            error_text,
            backoff_level,
            resolved_provider.as_deref(),
        );
        (
            d.should_fallback,
            d.cooldown_ms,
            d.new_backoff_level.unwrap_or(backoff_level),
        )
    };

    if !should_fallback {
        return Ok((false, 0));
    }

    let reason: String = if error_text.is_empty() {
        "Provider error".into()
    } else {
        error_text.chars().take(200).collect()
    };
    let lock_target = if github_reset.is_some() { None } else { model };
    let (lock_key, mut patch) = build_model_lock_update(lock_target, cooldown_ms);
    patch.insert("testStatus".into(), json!("unavailable"));
    patch.insert("lastError".into(), json!(reason));
    patch.insert("errorCode".into(), json!(status));
    patch.insert("lastErrorAt".into(), json!(now_iso()));
    patch.insert("backoffLevel".into(), json!(new_backoff));
    db.update_provider_connection(connection_id, patch).await?;

    tracing::warn!(
        connection_id = %connection_id,
        lock_key = %lock_key,
        cooldown_secs = cooldown_ms / 1000,
        status,
        "account marked unavailable"
    );
    Ok((true, cooldown_ms))
}

/// `clearAccountError(connectionId, credentials, model)`.
pub async fn clear_account_error(
    db: &Db,
    creds: &Credentials,
    model: Option<&str>,
) -> Result<(), DbError> {
    let Some(conn_id) = creds
        .connection_id
        .as_deref()
        .filter(|id| !id.is_empty() && *id != "noauth")
    else {
        return Ok(());
    };
    let Some(raw) = creds.connection.as_ref() else {
        return Ok(());
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let all_locks: Vec<(&String, &Value)> = raw
        .iter()
        .filter(|(k, _)| k.starts_with(MODEL_LOCK_PREFIX))
        .collect();
    let test_status = raw.get("testStatus").and_then(Value::as_str);
    let has_last_error = raw.get("lastError").is_some_and(|v| !v.is_null());

    if test_status.is_none() && !has_last_error && all_locks.is_empty() {
        return Ok(());
    }

    let target_key = model.map(|m| format!("{MODEL_LOCK_PREFIX}{m}"));
    let mut keys_to_clear: Vec<String> = Vec::new();
    let mut remaining_active = false;
    for (k, v) in &all_locks {
        let should_clear = target_key.as_deref() == Some(k.as_str())
            || (model.is_some() && k.as_str() == MODEL_LOCK_ALL)
            || v.as_str()
                .and_then(parse_iso_ms)
                .is_some_and(|t| t <= now_ms);
        if should_clear {
            keys_to_clear.push((*k).clone());
        } else if v
            .as_str()
            .and_then(parse_iso_ms)
            .is_some_and(|t| t > now_ms)
        {
            remaining_active = true;
        }
    }

    if keys_to_clear.is_empty() && test_status != Some("unavailable") && !has_last_error {
        return Ok(());
    }

    let mut patch = Map::new();
    for k in keys_to_clear {
        patch.insert(k, Value::Null);
    }
    if !remaining_active {
        patch.insert("testStatus".into(), json!("active"));
        patch.insert("lastError".into(), Value::Null);
        patch.insert("errorCode".into(), Value::Null);
        patch.insert("lastErrorAt".into(), Value::Null);
        patch.insert("backoffLevel".into(), json!(0));
    }
    db.update_provider_connection(conn_id, patch).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[tokio::test]
    async fn fill_first_round_robin_and_locks() {
        let db = Db::open_in_memory().unwrap();
        let sel = CredentialSelector::new();
        let c1 = db
            .create_provider_connection(obj(json!({"provider":"openai","authType":"apikey","name":"a","apiKey":"k1","priority":1})))
            .await
            .unwrap();
        let c2 = db
            .create_provider_connection(obj(json!({"provider":"openai","authType":"apikey","name":"b","apiKey":"k2","priority":2})))
            .await
            .unwrap();

        // Fill-first picks priority 1
        let CredentialLookup::Found(f) = sel
            .get_provider_credentials(&db, "openai", &HashSet::new(), Some("gpt-4o"))
            .await
            .unwrap()
        else {
            panic!("expected credential");
        };
        assert_eq!(f.connection_id.as_deref(), Some(c1.id.as_str()));

        // Lock c1 on gpt-4o → picks c2, while gpt-4.1 still picks c1
        let (fb, _) = mark_account_unavailable(
            &db,
            &c1.id,
            429,
            "rate limit",
            Some("openai"),
            Some("gpt-4o"),
            None,
        )
        .await
        .unwrap();
        assert!(fb);
        let CredentialLookup::Found(f2) = sel
            .get_provider_credentials(&db, "openai", &HashSet::new(), Some("gpt-4o"))
            .await
            .unwrap()
        else {
            panic!("expected c2");
        };
        assert_eq!(f2.connection_id.as_deref(), Some(c2.id.as_str()));
        let CredentialLookup::Found(f_other) = sel
            .get_provider_credentials(&db, "openai", &HashSet::new(), Some("gpt-4.1"))
            .await
            .unwrap()
        else {
            panic!("expected c1 for unlocked model");
        };
        assert_eq!(f_other.connection_id.as_deref(), Some(c1.id.as_str()));

        // Lock c2 too → AllRateLimited
        mark_account_unavailable(
            &db,
            &c2.id,
            429,
            "rate limit",
            Some("openai"),
            Some("gpt-4o"),
            None,
        )
        .await
        .unwrap();
        let all = sel
            .get_provider_credentials(&db, "openai", &HashSet::new(), Some("gpt-4o"))
            .await
            .unwrap();
        assert!(matches!(all, CredentialLookup::AllRateLimited { .. }));
    }

    #[tokio::test]
    async fn round_robin_rotates_after_sticky_limit() {
        let db = Db::open_in_memory().unwrap();
        let sel = CredentialSelector::new();
        db.update_settings(obj(
            json!({"fallbackStrategy":"round-robin","stickyRoundRobinLimit":2}),
        ))
        .await
        .unwrap();
        let c1 = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"a","apiKey":"k1"}),
            ))
            .await
            .unwrap();
        let c2 = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"b","apiKey":"k2"}),
            ))
            .await
            .unwrap();

        let mut picked = Vec::new();
        for _ in 0..4 {
            let CredentialLookup::Found(f) = sel
                .get_provider_credentials(&db, "openai", &HashSet::new(), None)
                .await
                .unwrap()
            else {
                panic!();
            };
            picked.push(f.connection_id.unwrap());
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(
            picked,
            vec![c1.id.clone(), c1.id.clone(), c2.id.clone(), c2.id.clone()]
        );
    }

    #[tokio::test]
    async fn antigravity_quota_cache_skips_exhausted_connection_preflight() {
        let db = Db::open_in_memory().unwrap();
        let sel = CredentialSelector::new();
        let c1 = db
            .create_provider_connection(obj(json!({
                "provider": "antigravity",
                "authType": "oauth",
                "name": "ag1",
                "accessToken": "tok-ag1",
                "priority": 1
            })))
            .await
            .unwrap();
        let c2 = db
            .create_provider_connection(obj(json!({
                "provider": "antigravity",
                "authType": "oauth",
                "name": "ag2",
                "accessToken": "tok-ag2",
                "priority": 2
            })))
            .await
            .unwrap();

        let future = chrono::Utc::now() + chrono::Duration::minutes(10);
        let future_iso = future.to_rfc3339();
        let future_ms = future.timestamp_millis();
        let mut quotas = HashMap::new();
        quotas.insert(
            "gemini-4-hydrogen".to_string(),
            crate::routing::quota_guard::AntigravityQuotaEntry {
                used: 1000,
                total: 1000,
                remaining_percentage: 0.0,
                reset_at: Some(future_iso),
                reset_at_ms: Some(future_ms),
                display_name: Some("gemini-4-hydrogen".to_string()),
            },
        );
        crate::routing::quota_guard::seed_antigravity_quota_cache(&c1.id, quotas.clone());

        // c1 is exhausted in RAM cache -> selector skips directly to c2
        let CredentialLookup::Found(found) = sel
            .get_provider_credentials(
                &db,
                "antigravity",
                &HashSet::new(),
                Some("gemini-4-hydrogen"),
            )
            .await
            .unwrap()
        else {
            panic!("expected c2 to be picked when c1 is quota-exhausted");
        };
        assert_eq!(found.connection_id.as_deref(), Some(c2.id.as_str()));

        // Exhaust c2 too -> AllRateLimited with 429
        crate::routing::quota_guard::seed_antigravity_quota_cache(&c2.id, quotas);
        let all = sel
            .get_provider_credentials(
                &db,
                "antigravity",
                &HashSet::new(),
                Some("gemini-4-hydrogen"),
            )
            .await
            .unwrap();
        assert!(matches!(
            all,
            CredentialLookup::AllRateLimited {
                last_error_code: Some(429),
                ..
            }
        ));
    }
}

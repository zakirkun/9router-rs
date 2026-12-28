//! Live quota circuit breakers, Antigravity 429 content-fingerprinted replay guard,
//! and Claude/Codex out-of-band quota recovery
//! (reference: `src/sse/services/antigravityQuota.js`,
//! `open-sse/services/antigravity429Guard.js`,
//! `src/sse/services/{claudeQuotaRecovery,codexQuotaRecovery,auth}.js`,
//! `open-sse/services/usage/{google,antigravity-weekly,claude,codex}.js`).

use crate::db::{Connection, ConnectionFilter, Db, DbError};
use crate::executor::{check_and_refresh_token, HttpClients};
use crate::registry;
use crate::routing::fallback::{is_model_lock_active, MODEL_LOCK_ALL, MODEL_LOCK_PREFIX};
use crate::types::Credentials;
use crate::util::parse_iso_ms;
use axum::http::HeaderMap;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

// ─────────────────────────────────────────────────────────────────────────────
// Antigravity Live Quota Cache & 3-Strike Circuit Breaker (`antigravityQuota.js`)
// ─────────────────────────────────────────────────────────────────────────────

/// Minimum interval between live quota refreshes for the same connection (30s).
pub const AG_MIN_REFRESH_INTERVAL_MS: i64 = 30_000;
/// Rolling window anchored at the first strike within which 3 strikes trip the breaker (60s).
pub const AG_STRIKE_WINDOW_MS: i64 = 60_000;
/// Number of consecutive optimistic/unavailable 409/429s within [`AG_STRIKE_WINDOW_MS`] that trip the breaker.
pub const AG_STRIKE_THRESHOLD: u32 = 3;
/// Cache-block cooldown once the 3-strike circuit breaker trips (15m).
pub const AG_STRIKE_BLOCK_MS: i64 = 15 * 60_000;

const ANTIGRAVITY_IDE_VERSION: &str = "2.33.0";
const ANTIGRAVITY_IDE_USER_AGENT: &str = "antigravity/hub/2.33.0 darwin/arm64";
const ANTIGRAVITY_LOAD_CODE_ASSIST_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const ANTIGRAVITY_FETCH_MODELS_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";
const ANTIGRAVITY_QUOTA_SUMMARY_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:retrieveUserQuotaSummary";

const ANTIGRAVITY_IMPORTANT_MODELS: &[&str] = &[
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    "gemini-4-carbon-high",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-low",
    "gemini-4-argon-high",
    "gemini-4-argon-medium",
    "gemini-4-argon-low",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-high",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-3.8-flash-high",
    "gemini-3.8-flash-medium",
    "gemini-3.8-flash-low",
    "gemini-3.7-flash-high",
    "gemini-3.7-flash-medium",
    "gemini-3.7-flash-low",
    "gemini-3.6-flash-high",
    "gemini-3.6-flash-medium",
    "gemini-3.6-flash-low",
    "gemini-3.1-pro-high",
    "gemini-pro-agent",
    "gemini-3.1-pro-low",
    "claude-sonnet-5-5-max",
    "claude-sonnet-5-5-high",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-low",
    "claude-sonnet-5-5",
    "claude-opus-5-5-max",
    "claude-opus-5-5-high",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-low",
    "claude-opus-5-5",
    "claude-sonnet-4-6",
    "claude-opus-4-6-thinking",
    "gpt-oss-120b-medium",
    "gemini-3.1-flash-image",
];

/// Cached quota entry for a single Antigravity model or family summary bucket.
#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityQuotaEntry {
    pub used: i64,
    pub total: i64,
    pub remaining_percentage: f64,
    pub reset_at: Option<String>,
    pub reset_at_ms: Option<i64>,
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct StrikeState {
    count: u32,
    window_start_ms: i64,
}

static AG_QUOTA_CACHE: LazyLock<Mutex<HashMap<String, HashMap<String, AntigravityQuotaEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AG_LAST_REFRESH_AT: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AG_STRIKE_COUNTS: LazyLock<Mutex<HashMap<String, StrikeState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AG_STRIKE_BLOCKS: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AG_INFLIGHT_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn format_ms_iso(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .unwrap_or_else(Utc::now)
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn ag_connection_lock(connection_id: &str) -> Arc<tokio::sync::Mutex<()>> {
    if let Ok(mut map) = AG_INFLIGHT_LOCKS.lock() {
        return map
            .entry(connection_id.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone();
    }
    Arc::new(tokio::sync::Mutex::new(()))
}

fn parse_reset_time_val(val: Option<&Value>) -> (Option<String>, Option<i64>) {
    let Some(v) = val else {
        return (None, None);
    };
    if let Some(n) = v.as_f64().filter(|f| f.is_finite() && *f > 0.0) {
        let ms = if n < 1e12 {
            (n * 1000.0).round() as i64
        } else {
            n.round() as i64
        };
        return (Some(format_ms_iso(ms)), Some(ms));
    }
    if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if s.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = s.parse::<i64>() {
                let ms = if n < 1_000_000_000_000 { n * 1000 } else { n };
                return (Some(format_ms_iso(ms)), Some(ms));
            }
        }
        if let Some(ms) = parse_iso_ms(s) {
            return (Some(format_ms_iso(ms)), Some(ms));
        }
    }
    (None, None)
}

fn strip_thinking_parens(model: &str) -> String {
    let bare = model
        .split_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or(model)
        .trim();
    if let Some((prefix, rest)) = bare.rsplit_once('(') {
        if let Some(inner) = rest.strip_suffix(')') {
            if !inner.contains('(') {
                return prefix.trim().to_string();
            }
        }
    }
    bare.to_string()
}

/// `getAntigravityModelFamily(model)` (`antigravityQuota.js:55-68`).
pub fn get_antigravity_model_family(model: &str) -> Option<&'static str> {
    if model.is_empty() {
        return None;
    }
    let clean = model
        .split_once('/')
        .map(|(_, rest)| rest)
        .unwrap_or(model)
        .to_ascii_lowercase();
    if clean.starts_with("claude-") || clean.starts_with("gpt-") || clean == "claude" {
        return Some("claude_gpt");
    }
    if (clean.starts_with("gemini-") && clean.contains("argon")) || clean == "gemini_argon" {
        return Some("gemini_argon");
    }
    if (clean.starts_with("gemini-") && !clean.contains("image")) || clean == "gemini" {
        return Some("gemini");
    }
    None
}

/// `getAntigravityModelQuota(quotas, model)` (`antigravityQuota.js:75-174`).
pub fn get_antigravity_model_quota(
    quotas: &HashMap<String, AntigravityQuotaEntry>,
    model: &str,
    now_ms: i64,
) -> Option<AntigravityQuotaEntry> {
    if quotas.is_empty() || model.is_empty() {
        return None;
    }

    let clean_model = strip_thinking_parens(model);
    let family = get_antigravity_model_family(&clean_model);
    let mut candidates: Vec<&AntigravityQuotaEntry> = Vec::new();

    // 1. Direct entry
    if let Some(q) = quotas.get(&clean_model) {
        candidates.push(q);
    }

    // 2. Direct tier aliases if base model was passed
    let alias_entry = match clean_model.as_str() {
        "gemini-4-carbon" => quotas.get("gemini-4-carbon-high"),
        "gemini-4-argon" => quotas.get("gemini-4-argon-high"),
        "gemini-4-neon" => quotas.get("gemini-4-neon-high"),
        "gemini-4-hydrogen" => quotas.get("gemini-4-hydrogen-high"),
        "claude-sonnet-5-5" => quotas
            .get("claude-sonnet-5-5-medium")
            .or_else(|| quotas.get("claude-sonnet-5-5-high")),
        "claude-opus-5-5" => quotas
            .get("claude-opus-5-5-medium")
            .or_else(|| quotas.get("claude-opus-5-5-high")),
        "gemini-3.8-flash" => quotas.get("gemini-3.8-flash-medium"),
        "gemini-3.7-flash" => quotas.get("gemini-3.7-flash-medium"),
        "gemini-3.6-flash" => quotas.get("gemini-3.6-flash-medium"),
        _ => None,
    };
    if let Some(q) = alias_entry {
        candidates.push(q);
    }

    // 3. Shared family summary buckets (5h session & weekly)
    match family {
        Some("claude_gpt") => {
            if let Some(q) = quotas.get("claude_gpt_session") {
                candidates.push(q);
            }
            if let Some(q) = quotas.get("claude_gpt_weekly") {
                candidates.push(q);
            }
        }
        Some("gemini_argon") => {
            let has_argon_session = quotas.get("gemini_argon_session");
            let has_argon_weekly = quotas.get("gemini_argon_weekly");
            if let Some(q) = has_argon_session {
                candidates.push(q);
            }
            if let Some(q) = has_argon_weekly {
                candidates.push(q);
            }
            if has_argon_session.is_none() && has_argon_weekly.is_none() {
                if let Some(q) = quotas.get("gemini_session") {
                    candidates.push(q);
                }
                if let Some(q) = quotas.get("gemini_weekly") {
                    candidates.push(q);
                }
            }
        }
        Some("gemini") => {
            if let Some(q) = quotas.get("gemini_session") {
                candidates.push(q);
            }
            if let Some(q) = quotas.get("gemini_weekly") {
                candidates.push(q);
            }
        }
        _ => {}
    }

    if candidates.is_empty() {
        return None;
    }

    let mut exhausted: Vec<(&AntigravityQuotaEntry, i64)> = Vec::new();
    for c in &candidates {
        if c.remaining_percentage <= 0.0 {
            if let Some(reset_ms) = c.reset_at_ms {
                if reset_ms > now_ms {
                    exhausted.push((*c, reset_ms));
                }
            } else {
                exhausted.push((*c, 0));
            }
        }
    }

    if !exhausted.is_empty() {
        exhausted.sort_by_key(|e| std::cmp::Reverse(e.1));
        if let Some((primary, reset_ms)) = exhausted.first() {
            return Some(AntigravityQuotaEntry {
                used: if primary.used > 0 { primary.used } else { 1000 },
                total: if primary.total > 0 {
                    primary.total
                } else {
                    1000
                },
                remaining_percentage: 0.0,
                reset_at: primary.reset_at.clone(),
                reset_at_ms: if *reset_ms > 0 {
                    Some(*reset_ms)
                } else {
                    primary.reset_at_ms
                },
                display_name: primary.display_name.clone().or(Some(clean_model)),
            });
        }
    }

    candidates.sort_by(|a, b| {
        a.remaining_percentage
            .partial_cmp(&b.remaining_percentage)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    candidates.first().copied().cloned()
}

fn apply_active_strike_blocks(
    connection_id: &str,
    quotas: &mut HashMap<String, AntigravityQuotaEntry>,
    now_ms: i64,
) {
    let prefix = format!("{connection_id}|");
    if let Ok(mut blocks) = AG_STRIKE_BLOCKS.lock() {
        let mut expired = Vec::new();
        for (key, &until) in blocks.iter() {
            let Some(model_key) = key.strip_prefix(&prefix) else {
                continue;
            };
            if until <= now_ms {
                expired.push(key.clone());
                continue;
            }
            quotas.insert(
                model_key.to_string(),
                AntigravityQuotaEntry {
                    used: 1000,
                    total: 1000,
                    remaining_percentage: 0.0,
                    reset_at: Some(format_ms_iso(until)),
                    reset_at_ms: Some(until),
                    display_name: Some(model_key.to_string()),
                },
            );
        }
        for k in expired {
            blocks.remove(&k);
        }
    }
}

/// Check whether `(connection_id, model)` is currently cache-blocked in RAM (either from a
/// live 0% quota reading or a tripped 3-strike circuit breaker) and return its `reset_at_ms`.
pub fn antigravity_model_exhausted_until_ms(
    connection_id: &str,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    if connection_id.is_empty() || model.is_empty() {
        return None;
    }
    // Check active strike block first
    let strike_key = format!("{connection_id}|{model}");
    if let Ok(mut blocks) = AG_STRIKE_BLOCKS.lock() {
        if let Some(&until) = blocks.get(&strike_key) {
            if until > now_ms {
                return Some(until);
            }
            blocks.remove(&strike_key);
        }
    }
    let quotas = AG_QUOTA_CACHE.lock().ok()?.get(connection_id)?.clone();
    let quota =
        get_antigravity_model_quota(&quotas, model, now_ms).or_else(|| quotas.get(model).cloned());
    let q = quota?;
    if q.remaining_percentage <= 0.0 {
        if let Some(ms) = q.reset_at_ms {
            if ms > now_ms {
                return Some(ms);
            }
        }
    }
    None
}

/// Pre-flight check used by `chat.rs` and `credentials.rs`: returns `true` when this
/// Antigravity connection+model is exhausted or circuit-broken in RAM cache.
pub fn is_antigravity_model_exhausted(connection_id: &str, model: &str) -> bool {
    antigravity_model_exhausted_until_ms(connection_id, model, Utc::now().timestamp_millis())
        .is_some()
}

/// Record one optimistic/unknown-quota 409/429 strike for `(connection_id, model)`.
/// After [`AG_STRIKE_THRESHOLD`] (3) strikes within [`AG_STRIKE_WINDOW_MS`] (60s),
/// installs a [`AG_STRIKE_BLOCK_MS`] (15m) RAM cache block and returns `Some(blocked_until_ms)`.
pub fn record_antigravity_quota_strike(
    connection_id: &str,
    model: &str,
    now_ms: i64,
) -> Option<i64> {
    let key = format!("{connection_id}|{model}");
    let tripped = if let Ok(mut counts) = AG_STRIKE_COUNTS.lock() {
        let next = match counts.get(&key) {
            Some(prev) if now_ms - prev.window_start_ms <= AG_STRIKE_WINDOW_MS => StrikeState {
                count: prev.count.saturating_add(1),
                window_start_ms: prev.window_start_ms,
            },
            _ => StrikeState {
                count: 1,
                window_start_ms: now_ms,
            },
        };
        if next.count >= AG_STRIKE_THRESHOLD {
            counts.remove(&key);
            true
        } else {
            counts.insert(key.clone(), next);
            false
        }
    } else {
        false
    };

    if !tripped {
        return None;
    }

    let blocked_until = now_ms + AG_STRIKE_BLOCK_MS;
    let iso = format_ms_iso(blocked_until);
    if let Ok(mut cache) = AG_QUOTA_CACHE.lock() {
        let entry = cache.entry(connection_id.to_string()).or_default();
        entry.insert(
            model.to_string(),
            AntigravityQuotaEntry {
                used: 1000,
                total: 1000,
                remaining_percentage: 0.0,
                reset_at: Some(iso),
                reset_at_ms: Some(blocked_until),
                display_name: Some(model.to_string()),
            },
        );
    }
    if let Ok(mut blocks) = AG_STRIKE_BLOCKS.lock() {
        blocks.insert(key, blocked_until);
    }
    Some(blocked_until)
}

/// `clearAntigravityStrikes(connectionId, model)` (`antigravityQuota.js:181-201`).
/// Clears strike state on success and removes only our synthesized 0% cache entry
/// (leaving a real upstream 0% reading intact).
pub fn clear_antigravity_strikes(connection_id: &str, model: &str) {
    if connection_id.is_empty() || model.is_empty() {
        return;
    }
    let key = format!("{connection_id}|{model}");
    if let Ok(mut counts) = AG_STRIKE_COUNTS.lock() {
        counts.remove(&key);
    }
    let blocked_until = AG_STRIKE_BLOCKS
        .lock()
        .ok()
        .and_then(|mut blocks| blocks.remove(&key));
    let Some(until) = blocked_until else {
        return;
    };
    let iso = format_ms_iso(until);
    if let Ok(mut cache) = AG_QUOTA_CACHE.lock() {
        if let Some(entry) = cache.get_mut(connection_id) {
            if entry
                .get(model)
                .and_then(|q| q.reset_at.as_deref())
                .is_some_and(|r| r == iso)
            {
                entry.remove(model);
            }
            let family_key = match get_antigravity_model_family(model) {
                Some("claude_gpt") => Some("claude_gpt_session"),
                Some("gemini_argon") => Some("gemini_argon_session"),
                Some("gemini") => Some("gemini_session"),
                _ => None,
            };
            if let Some(fk) = family_key {
                if entry
                    .get(fk)
                    .and_then(|q| q.reset_at.as_deref())
                    .is_some_and(|r| r == iso)
                {
                    entry.remove(fk);
                }
            }
        }
    }
}

/// Seed the Antigravity quota cache for a connection (useful for live usage sync & tests).
pub fn seed_antigravity_quota_cache(
    connection_id: &str,
    mut quotas: HashMap<String, AntigravityQuotaEntry>,
) {
    let now_ms = Utc::now().timestamp_millis();
    apply_active_strike_blocks(connection_id, &mut quotas, now_ms);
    if let Ok(mut cache) = AG_QUOTA_CACHE.lock() {
        cache.insert(connection_id.to_string(), quotas);
    }
}

/// Parse `retrieveUserQuotaSummary` response (`open-sse/services/usage/antigravity-weekly.js:56-118`).
pub fn parse_antigravity_weekly_quota_summary(
    data: &Value,
) -> HashMap<String, AntigravityQuotaEntry> {
    let mut out = HashMap::new();
    let groups = data
        .get("groups")
        .or_else(|| data.pointer("/quotaSummary/groups"))
        .and_then(Value::as_array);
    let Some(groups) = groups else {
        return out;
    };

    for group in groups {
        let Some(gobj) = group.as_object() else {
            continue;
        };
        let display_name = gobj
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let Some(buckets) = gobj.get("buckets").and_then(Value::as_array) else {
            continue;
        };

        for bucket in buckets {
            let Some(bobj) = bucket.as_object() else {
                continue;
            };
            let window_type = bobj
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let bucket_text = format!(
                "{} {}",
                bobj.get("bucketId").and_then(Value::as_str).unwrap_or(""),
                bobj.get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            )
            .to_ascii_lowercase();

            let is_weekly = window_type == "weekly" || bucket_text.contains("weekly");
            let is_session = window_type == "5h"
                || window_type == "daily"
                || bucket_text.contains("five hour")
                || bucket_text.contains("5h")
                || bucket_text.contains("daily");
            if !is_weekly && !is_session {
                continue;
            }
            let disabled = bobj.get("disabled") == Some(&Value::Bool(true));
            if disabled && is_weekly {
                continue;
            }
            let remaining_fraction = if disabled {
                0.0
            } else {
                match bobj.get("remainingFraction").and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                }) {
                    Some(f) if f.is_finite() => f,
                    _ => continue,
                }
            };

            let target = if display_name.contains("argon") {
                if is_weekly {
                    Some(("gemini_argon_weekly", "Gemini 4 Argon (Weekly)"))
                } else {
                    Some(("gemini_argon_session", "Gemini 4 Argon (5h)"))
                }
            } else if display_name.contains("gemini") {
                if is_weekly {
                    Some(("gemini_weekly", "Gemini (Weekly)"))
                } else {
                    Some(("gemini_session", "Gemini (5h)"))
                }
            } else if display_name.contains("claude") || display_name.contains("gpt") {
                if is_weekly {
                    Some(("claude_gpt_weekly", "Claude & GPT (Weekly)"))
                } else {
                    Some(("claude_gpt_session", "Claude & GPT (5h)"))
                }
            } else {
                None
            };

            let Some((key, label)) = target else {
                continue;
            };
            if out.contains_key(key) {
                continue;
            }
            let total = 1000i64;
            let remaining = (total as f64 * remaining_fraction).round() as i64;
            let used = (total - remaining).max(0);
            let (reset_at, reset_at_ms) = parse_reset_time_val(bobj.get("resetTime"));
            out.insert(
                key.to_string(),
                AntigravityQuotaEntry {
                    used,
                    total,
                    remaining_percentage: remaining_fraction * 100.0,
                    reset_at,
                    reset_at_ms,
                    display_name: Some(label.to_string()),
                },
            );
        }
    }

    out
}

fn reconcile_session_bucket(
    weekly: &mut HashMap<String, AntigravityQuotaEntry>,
    bucket_key: &str,
    models: &[(&String, &AntigravityQuotaEntry)],
) {
    if models.is_empty() {
        return;
    }
    let Some(session) = weekly.get_mut(bucket_key) else {
        return;
    };
    let all_exhausted = models.iter().all(|(_, q)| q.remaining_percentage <= 0.0);
    if all_exhausted && session.remaining_percentage > 0.0 {
        let latest = models
            .iter()
            .filter_map(|(_, q)| q.reset_at_ms.map(|ms| (ms, q.reset_at.clone())))
            .max_by_key(|(ms, _)| *ms);
        session.used = session.total;
        session.remaining_percentage = 0.0;
        if let Some((ms, iso)) = latest {
            session.reset_at_ms = Some(ms);
            session.reset_at = iso;
        }
    }
}

/// Fetch live Antigravity quota from `loadCodeAssist` + `fetchAvailableModels` +
/// `retrieveUserQuotaSummary` (`open-sse/services/usage/google.js:120-341`).
async fn fetch_antigravity_live_quotas(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Option<HashMap<String, AntigravityQuotaEntry>> {
    let token = credentials.access_token_str()?;
    let ua = registry::transport("antigravity")
        .and_then(|t| t.headers.get("User-Agent"))
        .map(String::as_str)
        .unwrap_or(ANTIGRAVITY_IDE_USER_AGENT);
    let quota_url = registry::transport("antigravity")
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("quotaApiUrl"))
        .and_then(Value::as_str)
        .unwrap_or(ANTIGRAVITY_FETCH_MODELS_URL);
    let summary_url = registry::transport("antigravity")
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("quotaSummaryApiUrl"))
        .and_then(Value::as_str)
        .unwrap_or(ANTIGRAVITY_QUOTA_SUMMARY_URL);
    let load_url = registry::transport("antigravity")
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("loadProjectApiUrl"))
        .and_then(Value::as_str)
        .unwrap_or(ANTIGRAVITY_LOAD_CODE_ASSIST_URL);

    // 1. Subscription info (projectId + paidTier)
    let client = clients.client_for(load_url, Some(credentials)).ok()?;
    let metadata = json!({
        "ideType": 9,
        "platform": match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => 2,
            ("macos", _) => 1,
            ("linux", "aarch64") => 4,
            ("linux", _) => 3,
            ("windows", _) => 5,
            _ => 0,
        },
        "pluginType": 2,
    });
    let sub_info: Option<Value> = match tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(load_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("User-Agent", ua)
            .header("Content-Type", "application/json")
            .json(&json!({ "metadata": metadata, "mode": 1 }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) if r.status().is_success() => r.json::<Value>().await.ok(),
        _ => None,
    };

    let project_id = sub_info
        .as_ref()
        .and_then(|s| s.get("cloudaicompanionProject"))
        .and_then(|p| p.as_str().or_else(|| p.get("id").and_then(Value::as_str)))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            credentials
                .project_id
                .as_deref()
                .or_else(|| credentials.psd_str("projectId"))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        });

    let paid_tier_id = sub_info
        .as_ref()
        .and_then(|s| s.pointer("/paidTier/id"))
        .and_then(Value::as_str);
    let is_free_tier = paid_tier_id.is_none() || paid_tier_id == Some("free-tier");

    // 2. fetchAvailableModels
    let q_client = clients.client_for(quota_url, Some(credentials)).ok()?;
    let req_body = match project_id.as_deref() {
        Some(pid) => json!({ "project": pid }),
        None => json!({}),
    };
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        q_client
            .post(quota_url)
            .header("Authorization", format!("Bearer {token}"))
            .header("User-Agent", ua)
            .header("Content-Type", "application/json")
            .header("X-Client-Name", "antigravity")
            .header("X-Client-Version", ANTIGRAVITY_IDE_VERSION)
            .json(&req_body)
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    if !resp.status().is_success() {
        return None;
    }
    let data = resp.json::<Value>().await.ok()?;
    let mut quotas: HashMap<String, AntigravityQuotaEntry> = HashMap::new();

    if !is_free_tier {
        if let Some(models) = data.get("models").and_then(Value::as_object) {
            for (model_key, info) in models {
                let Some(qinfo) = info.get("quotaInfo").and_then(Value::as_object) else {
                    continue;
                };
                if info.get("isInternal") == Some(&Value::Bool(true))
                    || !ANTIGRAVITY_IMPORTANT_MODELS.contains(&model_key.as_str())
                {
                    continue;
                }
                let remaining_fraction = qinfo
                    .get("remainingFraction")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let remaining_percentage = remaining_fraction * 100.0;
                let total = 1000i64;
                let remaining = (total as f64 * remaining_fraction).round() as i64;
                let used = (total - remaining).max(0);
                let (reset_at, reset_at_ms) = parse_reset_time_val(qinfo.get("resetTime"));
                let display_name = info
                    .get("displayName")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or_else(|| Some(model_key.clone()));
                quotas.insert(
                    model_key.clone(),
                    AntigravityQuotaEntry {
                        used,
                        total,
                        remaining_percentage,
                        reset_at,
                        reset_at_ms,
                        display_name,
                    },
                );
            }
        }
    }

    // 3. Best-effort weekly quota summary overlay
    if let Ok(sum_client) = clients.client_for(summary_url, Some(credentials)) {
        if let Ok(Ok(sresp)) = tokio::time::timeout(
            Duration::from_secs(10),
            sum_client
                .post(summary_url)
                .header("Authorization", format!("Bearer {token}"))
                .header("User-Agent", ua)
                .header("Content-Type", "application/json")
                .header("X-Client-Name", "antigravity")
                .header("X-Client-Version", ANTIGRAVITY_IDE_VERSION)
                .json(&req_body)
                .send(),
        )
        .await
        {
            if sresp.status().is_success() {
                if let Ok(sdata) = sresp.json::<Value>().await {
                    let mut weekly = parse_antigravity_weekly_quota_summary(&sdata);
                    let argon_models: Vec<(&String, &AntigravityQuotaEntry)> = quotas
                        .iter()
                        .filter(|(k, _)| k.starts_with("gemini-") && k.contains("argon"))
                        .collect();
                    let gemini_models: Vec<(&String, &AntigravityQuotaEntry)> = quotas
                        .iter()
                        .filter(|(k, _)| {
                            k.starts_with("gemini-") && !k.contains("image") && !k.contains("argon")
                        })
                        .collect();
                    let claude_models: Vec<(&String, &AntigravityQuotaEntry)> = quotas
                        .iter()
                        .filter(|(k, _)| k.starts_with("claude-"))
                        .collect();

                    reconcile_session_bucket(&mut weekly, "gemini_argon_session", &argon_models);
                    reconcile_session_bucket(&mut weekly, "gemini_session", &gemini_models);
                    reconcile_session_bucket(&mut weekly, "claude_gpt_session", &claude_models);
                    for (k, v) in weekly {
                        quotas.insert(k, v);
                    }
                }
            }
        }
    }

    Some(quotas)
}

/// `refreshAntigravityQuota(connectionId, accessToken, providerSpecificData)`
/// (`antigravityQuota.js:215-264`). Throttled to 1 refresh per 30s per connection
/// and coalesced across concurrent bursts.
pub async fn refresh_antigravity_quota(
    clients: &HttpClients,
    connection_id: &str,
    credentials: &Credentials,
) -> Option<HashMap<String, AntigravityQuotaEntry>> {
    if connection_id.is_empty() {
        return None;
    }
    let lock = ag_connection_lock(connection_id);
    let _guard = lock.lock().await;

    let now_ms = Utc::now().timestamp_millis();
    let throttled = AG_LAST_REFRESH_AT
        .lock()
        .ok()
        .and_then(|m| m.get(connection_id).copied())
        .is_some_and(|last| now_ms - last < AG_MIN_REFRESH_INTERVAL_MS);
    if throttled {
        return AG_QUOTA_CACHE
            .lock()
            .ok()
            .and_then(|c| c.get(connection_id).cloned());
    }

    if let Ok(mut last_map) = AG_LAST_REFRESH_AT.lock() {
        last_map.insert(connection_id.to_string(), now_ms);
    }

    let mut fetched = fetch_antigravity_live_quotas(clients, credentials).await?;
    let after_ms = Utc::now().timestamp_millis();
    apply_active_strike_blocks(connection_id, &mut fetched, after_ms);
    if let Ok(mut cache) = AG_QUOTA_CACHE.lock() {
        cache.insert(connection_id.to_string(), fetched.clone());
    }
    Some(fetched)
}

/// `handleAntigravityQuotaError(connectionId, status, model, accessToken, providerSpecificData)`
/// (`antigravityQuota.js:271-326`).
/// Returns `Some(reset_at_ms)` when the model is cache-blocked (either via live 0% quota or
/// tripped 3-strike circuit breaker); returns `None` otherwise.
pub async fn handle_antigravity_quota_error(
    clients: &HttpClients,
    connection_id: &str,
    status: u16,
    model: &str,
    credentials: &Credentials,
) -> Option<i64> {
    if connection_id.is_empty() || model.is_empty() {
        return None;
    }
    let short_id: String = connection_id.chars().take(8).collect();
    tracing::info!(connection_id = %short_id, status, model = %model, "AG_QUOTA refreshing quota after error");

    let quotas = refresh_antigravity_quota(clients, connection_id, credentials).await;
    let now_ms = Utc::now().timestamp_millis();
    let quota = quotas
        .as_ref()
        .and_then(|q| get_antigravity_model_quota(q, model, now_ms));

    // Strike breaker: 3 optimistic/unavailable 409/429s within 60s -> 15m RAM cache block.
    if quota.as_ref().is_none_or(|q| q.remaining_percentage > 0.0) {
        if let Some(blocked_until) = record_antigravity_quota_strike(connection_id, model, now_ms) {
            tracing::warn!(
                connection_id = %short_id,
                status,
                model = %model,
                blocked_until_ms = blocked_until,
                "AG_QUOTA 3-strike circuit breaker tripped; CACHE_BLOCK 15m"
            );
            return Some(blocked_until);
        }
        return None;
    }

    // Confirmed exhausted reading: clear strikes and cache-block until exact resetAt.
    let strike_key = format!("{connection_id}|{model}");
    if let Ok(mut counts) = AG_STRIKE_COUNTS.lock() {
        counts.remove(&strike_key);
    }
    let q = quota?;
    let reset_ms = q.reset_at_ms?;
    if reset_ms <= now_ms {
        return None;
    }
    if let Ok(mut cache) = AG_QUOTA_CACHE.lock() {
        let entry = cache.entry(connection_id.to_string()).or_default();
        entry.insert(
            model.to_string(),
            AntigravityQuotaEntry {
                used: 1000,
                total: 1000,
                remaining_percentage: 0.0,
                reset_at: q.reset_at.clone().or_else(|| Some(format_ms_iso(reset_ms))),
                reset_at_ms: Some(reset_ms),
                display_name: Some(model.to_string()),
            },
        );
    }
    tracing::warn!(
        connection_id = %short_id,
        status,
        model = %model,
        reset_at = %format_ms_iso(reset_ms),
        "AG_QUOTA exhausted; CACHE_BLOCK until reset"
    );
    Some(reset_ms)
}

// ─────────────────────────────────────────────────────────────────────────────
// Antigravity 429 Content-Fingerprinted Replay Guard (`antigravity429Guard.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const ANTIGRAVITY_429_ATTEMPTS_DEFAULT: usize = 2;
pub const ANTIGRAVITY_429_ATTEMPTS_MAX: usize = 12;
pub const REFUSAL_BLOCK_BASE_MS: i64 = 2 * 60 * 1000;
pub const REFUSAL_BLOCK_MAX_MS: i64 = 30 * 60 * 1000;
pub const REFUSAL_STRIKE_WINDOW_MS: i64 = 60 * 60 * 1000;
pub const REFUSAL_MEMORY_MAX_ENTRIES: usize = 500;
pub const ANTIGRAVITY_REFUSAL_REPLAY_MARKER: &str = "9router is not resending it to Antigravity";

/// `getAntigravity429AttemptBudget()` (`antigravity429Guard.js:33-37`).
pub fn get_antigravity_429_attempt_budget() -> usize {
    std::env::var("ANTIGRAVITY_MAX_429_ATTEMPTS")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .map(|n| n.min(ANTIGRAVITY_429_ATTEMPTS_MAX))
        .unwrap_or(ANTIGRAVITY_429_ATTEMPTS_DEFAULT)
}

/// Per-request upstream 429 budget (`getAntigravity429RequestBudget`).
#[derive(Debug, Clone, Copy)]
pub struct Antigravity429Budget {
    pub max: usize,
    pub count: usize,
}

impl Antigravity429Budget {
    pub fn new() -> Self {
        Self {
            max: get_antigravity_429_attempt_budget(),
            count: 0,
        }
    }

    pub fn with_max(max: usize) -> Self {
        Self {
            max: max.clamp(1, ANTIGRAVITY_429_ATTEMPTS_MAX),
            count: 0,
        }
    }

    /// Record an upstream 429 and return `true` while another attempt remains in budget.
    pub fn record_429_and_can_retry(&mut self) -> bool {
        self.count = self.count.saturating_add(1);
        self.count < self.max
    }
}

impl Default for Antigravity429Budget {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy)]
struct RefusalEntry {
    blocked_until: i64,
    strikes: u32,
}

/// Returned when a refusal is recorded via [`remember_antigravity_429_refusal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefusalRecord {
    pub block_ms: i64,
    pub strikes: u32,
}

/// Returned when a request hits an active refusal block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveRefusal {
    pub remaining_ms: i64,
    pub strikes: u32,
}

static AG_REFUSALS: LazyLock<Mutex<IndexMap<String, RefusalEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

static AG_RESET_AFTER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)reset after (\d+h)?(\d+m)?(\d+s)?").ok());

/// `fingerprintAntigravityRequest(accountId, envelope)` (`antigravity429Guard.js:64-77`).
/// Hashes `[scope_id, model, systemInstruction, contents, tools, toolConfig, generationConfig]`,
/// leaving out per-call ids (`requestId`, `sessionId`, `project`) so identical client retries
/// map to the same SHA-256 fingerprint.
pub fn fingerprint_antigravity_request(scope_id: Option<&str>, envelope: &Value) -> Option<String> {
    let obj = envelope.as_object()?;
    let request = obj.get("request").and_then(Value::as_object).unwrap_or(obj);
    let material = json!([
        scope_id,
        obj.get("model").cloned().unwrap_or(Value::Null),
        request
            .get("systemInstruction")
            .cloned()
            .unwrap_or(Value::Null),
        request.get("contents").cloned().unwrap_or(Value::Null),
        request.get("tools").cloned().unwrap_or(Value::Null),
        request.get("toolConfig").cloned().unwrap_or(Value::Null),
        request
            .get("generationConfig")
            .cloned()
            .unwrap_or(Value::Null),
    ]);
    let serialized = serde_json::to_string(&material).ok()?;
    let mut hasher = Sha256::new();
    hasher.update(serialized.as_bytes());
    Some(hex::encode(hasher.finalize()))
}

fn prune_refusals(map: &mut IndexMap<String, RefusalEntry>, now_ms: i64) {
    map.retain(|_, entry| entry.blocked_until + REFUSAL_STRIKE_WINDOW_MS >= now_ms);
    while map.len() > REFUSAL_MEMORY_MAX_ENTRIES {
        map.shift_remove_index(0);
    }
}

/// `rememberAntigravity429Refusal(key, upstreamHintMs, now)` (`antigravity429Guard.js:94-107`).
pub fn remember_antigravity_429_refusal(
    key: &str,
    upstream_hint_ms: Option<i64>,
    now_ms: i64,
) -> Option<RefusalRecord> {
    if key.is_empty() {
        return None;
    }
    let mut map = AG_REFUSALS.lock().ok()?;
    let strikes = match map.get(key) {
        Some(prev) if prev.blocked_until + REFUSAL_STRIKE_WINDOW_MS >= now_ms => {
            prev.strikes.saturating_add(1)
        }
        _ => 1,
    };
    let block_ms = match upstream_hint_ms.filter(|&ms| ms > 0) {
        Some(hint) => hint.min(REFUSAL_BLOCK_MAX_MS),
        None => {
            let shift = strikes.saturating_sub(1).min(10);
            REFUSAL_BLOCK_BASE_MS
                .saturating_mul(1i64 << shift)
                .min(REFUSAL_BLOCK_MAX_MS)
        }
    };
    map.shift_remove(key);
    map.insert(
        key.to_string(),
        RefusalEntry {
            blocked_until: now_ms + block_ms,
            strikes,
        },
    );
    prune_refusals(&mut map, now_ms);
    Some(RefusalRecord { block_ms, strikes })
}

/// `getActiveAntigravityRefusal(key, now)` (`antigravity429Guard.js:110-115`).
pub fn get_active_antigravity_refusal(key: &str, now_ms: i64) -> Option<ActiveRefusal> {
    if key.is_empty() {
        return None;
    }
    let map = AG_REFUSALS.lock().ok()?;
    let entry = map.get(key)?;
    if entry.blocked_until <= now_ms {
        return None;
    }
    Some(ActiveRefusal {
        remaining_ms: entry.blocked_until - now_ms,
        strikes: entry.strikes,
    })
}

/// Build the local replay message & Retry-After seconds (`antigravity429Guard.js:118-128`).
pub fn build_antigravity_refusal_replay_message(refusal: &ActiveRefusal) -> (u64, String) {
    let seconds = ((refusal.remaining_ms.max(1) + 999) / 1000).max(1) as u64;
    let message = format!(
        "Antigravity refused this exact request with 429 RESOURCE_EXHAUSTED and {ANTIGRAVITY_REFUSAL_REPLAY_MARKER} \
         for another {seconds}s (repeat {}), to avoid hammering the upstream. If the account still has quota, \
         the upstream is refusing the request content itself (for example a third-party agent identity in the system prompt); \
         change the request or use another provider.",
        refusal.strikes
    );
    (seconds, message)
}

/// `isAntigravityRefusalReplay(status, errorMessage)` (`antigravity429Guard.js:130-132`).
pub fn is_antigravity_refusal_replay(status: u16, error_message: &str) -> bool {
    (status == 429 || status == 400) && error_message.contains(ANTIGRAVITY_REFUSAL_REPLAY_MARKER)
}

/// Parse retry hint in milliseconds from response headers or Antigravity error text
/// (`antigravity.js:758-800`).
pub fn parse_antigravity_retry_hint_ms(headers: &HeaderMap, body_text: &str) -> Option<i64> {
    let now_ms = Utc::now().timestamp_millis();
    if let Some(ra) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        let trimmed = ra.trim();
        if let Ok(secs) = trimmed.parse::<i64>() {
            if secs > 0 {
                return Some(secs * 1000);
            }
        }
        if let Ok(dt) =
            DateTime::parse_from_rfc2822(trimmed).or_else(|_| DateTime::parse_from_rfc3339(trimmed))
        {
            let diff = dt.timestamp_millis() - now_ms;
            if diff > 0 {
                return Some(diff);
            }
        }
    }
    if let Some(ra) = headers
        .get("x-ratelimit-reset-after")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(secs) = ra.trim().parse::<i64>() {
            if secs > 0 {
                return Some(secs * 1000);
            }
        }
    }
    if let Some(ts) = headers
        .get("x-ratelimit-reset")
        .and_then(|v| v.to_str().ok())
    {
        if let Ok(secs) = ts.trim().parse::<i64>() {
            let diff = secs * 1000 - now_ms;
            if diff > 0 {
                return Some(diff);
            }
        }
    }
    if let Some(caps) = AG_RESET_AFTER_RE
        .as_ref()
        .and_then(|re| re.captures(body_text))
    {
        let mut total_ms = 0i64;
        if let Some(h) = caps.get(1) {
            if let Ok(n) = h.as_str().trim_end_matches(['h', 'H']).parse::<i64>() {
                total_ms += n * 3600 * 1000;
            }
        }
        if let Some(m) = caps.get(2) {
            if let Ok(n) = m.as_str().trim_end_matches(['m', 'M']).parse::<i64>() {
                total_ms += n * 60 * 1000;
            }
        }
        if let Some(s) = caps.get(3) {
            if let Ok(n) = s.as_str().trim_end_matches(['s', 'S']).parse::<i64>() {
                total_ms += n * 1000;
            }
        }
        if total_ms > 0 {
            return Some(total_ms);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Claude & Codex Out-of-Band Quota Recovery
// (`claudeQuotaRecovery.js`, `codexQuotaRecovery.js`, `auth.js:13-58,414-461`)
// ─────────────────────────────────────────────────────────────────────────────

pub const CLAUDE_RECOVERY_PROBE_TTL_MS: i64 = 300_000;
pub const CODEX_RECOVERY_PROBE_TTL_MS: i64 = 180_000;

const CLAUDE_OAUTH_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const CODEX_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const CLAUDE_CLI_USAGE_UA: &str = "claude-cli/2.1.337 (external, cli)";
const ANTHROPIC_API_VERSION: &str = "2023-06-01";

static CLAUDE_PROBE_TIMES: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CODEX_PROBE_TIMES: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn is_claude_window_exhausted(window: Option<&Value>) -> bool {
    let Some(obj) = window.and_then(Value::as_object) else {
        return false;
    };
    if let Some(used) = obj.get("used").and_then(Value::as_f64) {
        if used >= 100.0 {
            return true;
        }
    }
    if let Some(rem) = obj.get("remainingPercentage").and_then(Value::as_f64) {
        if rem <= 0.0 {
            return true;
        }
    }
    false
}

/// `isClaudeUsageAvailable(usage, model)` (`claudeQuotaRecovery.js:50-76`).
/// Returns `true` only when a live Claude Code OAuth usage payload explicitly shows capacity
/// available for the requested model across all applicable windows.
pub fn is_claude_usage_available(usage: &Value, model: Option<&str>) -> bool {
    if usage.get("plan").and_then(Value::as_str) != Some("Claude Code") {
        return false;
    }
    let Some(quotas) = usage.get("quotas").and_then(Value::as_object) else {
        return false;
    };

    let entries: Vec<(&String, &Value)> = quotas
        .iter()
        .filter(|(_, w)| {
            w.as_object().is_some_and(|o| {
                o.get("used").and_then(Value::as_f64).is_some()
                    || o.get("remainingPercentage")
                        .and_then(Value::as_f64)
                        .is_some()
            })
        })
        .collect();
    if entries.is_empty() {
        return false;
    }

    if is_claude_window_exhausted(quotas.get("session (5h)")) {
        return false;
    }
    if is_claude_window_exhausted(quotas.get("weekly (7d)")) {
        return false;
    }

    let lower_model = model.map(str::to_ascii_lowercase);
    for (key, window) in entries {
        let Some(rest) = key.strip_prefix("weekly ") else {
            continue;
        };
        let Some(family_raw) = rest.strip_suffix(" (7d)") else {
            continue;
        };
        let family = family_raw.trim().to_ascii_lowercase();
        if family.is_empty() {
            continue;
        }
        let applies = match lower_model.as_deref() {
            None => true,
            Some(m) => m.contains(&family),
        };
        if applies && is_claude_window_exhausted(Some(window)) {
            return false;
        }
    }

    true
}

/// `usage.limitReached === false` check (`codexQuotaRecovery.js:51`).
pub fn is_codex_usage_available(usage: &Value) -> bool {
    usage.get("limitReached") == Some(&Value::Bool(false))
}

fn get_window_remaining_percent(window: &Value) -> Option<f64> {
    let obj = window.as_object()?;
    if obj.get("unlimited") == Some(&Value::Bool(true)) {
        return None;
    }
    if let Some(rem) = obj.get("remainingPercentage").and_then(Value::as_f64) {
        return Some(rem);
    }
    let total = obj.get("total").and_then(Value::as_f64)?;
    let used = obj.get("used").and_then(Value::as_f64)?;
    if total > 0.0 && used.is_finite() {
        return Some(((total - used) / total) * 100.0);
    }
    None
}

fn has_quota_capacity(quotas: Option<&Value>) -> bool {
    let Some(obj) = quotas.and_then(Value::as_object) else {
        return false;
    };
    let measured: Vec<f64> = obj
        .values()
        .filter_map(get_window_remaining_percent)
        .collect();
    !measured.is_empty() && measured.iter().all(|&v| v > 0.0)
}

/// `isLockReleasedByUsage(provider, usage, lockKey)` (`src/sse/services/auth.js:414-421`).
pub fn is_lock_released_by_usage(provider: &str, usage: &Value, lock_key: &str) -> bool {
    match provider {
        "codex" => is_codex_usage_available(usage),
        "claude" => {
            let model = if lock_key == MODEL_LOCK_ALL {
                None
            } else {
                lock_key.strip_prefix(MODEL_LOCK_PREFIX)
            };
            is_claude_usage_available(usage, model)
        }
        _ => has_quota_capacity(usage.get("quotas")),
    }
}

/// Whether a Claude connection is eligible for out-of-band 429 recovery probing.
pub fn is_claude_recovery_candidate(conn: &Connection, model: Option<&str>, now_ms: i64) -> bool {
    conn.auth_type == "oauth"
        && is_model_lock_active(conn, model, now_ms)
        && conn.get("errorCode").and_then(Value::as_u64) == Some(429)
}

/// Whether a Codex connection is eligible for out-of-band 429 recovery probing.
pub fn is_codex_recovery_candidate(conn: &Connection, model: Option<&str>, now_ms: i64) -> bool {
    is_model_lock_active(conn, model, now_ms)
        && conn.get("errorCode").and_then(Value::as_u64) == Some(429)
}

/// Build the DB patch clearing all `modelLock_*` keys + rate-limit metadata.
pub fn build_clear_model_locks_update(conn: &Connection) -> Map<String, Value> {
    let mut patch = Map::new();
    patch.insert("testStatus".into(), json!("active"));
    patch.insert("rateLimitedUntil".into(), Value::Null);
    patch.insert("lastError".into(), Value::Null);
    patch.insert("errorCode".into(), Value::Null);
    patch.insert("lastErrorAt".into(), Value::Null);
    patch.insert("backoffLevel".into(), json!(0));
    for (k, _) in conn.lock_keys() {
        patch.insert(k.clone(), Value::Null);
    }
    patch
}

/// `releaseRateLimitFromUsage(connectionId, usage, readStartedAt)` (`auth.js:431-461`).
/// Unlocks a 429-limited account in SQLite when a live usage read proves quota is available again.
pub async fn release_rate_limit_from_usage(
    db: &Db,
    connection_id: &str,
    usage: &Value,
    read_started_at_ms: i64,
) -> Result<bool, DbError> {
    if usage.get("quotas").is_none() || usage.get("message").is_some() {
        return Ok(false);
    }
    let Some(conn) = db.get_provider_connection_by_id(connection_id).await? else {
        return Ok(false);
    };
    if conn.get("errorCode").and_then(Value::as_u64) != Some(429) {
        return Ok(false);
    }
    if conn
        .str_field("lastErrorAt")
        .and_then(parse_iso_ms)
        .is_some_and(|t| t > read_started_at_ms)
    {
        return Ok(false);
    }

    let now_ms = Utc::now().timestamp_millis();
    let lock_keys: Vec<(String, Option<i64>)> = conn
        .lock_keys()
        .filter(|(_, v)| !v.is_null())
        .map(|(k, v)| (k.clone(), v.as_str().and_then(parse_iso_ms)))
        .collect();
    let active_locks: Vec<&String> = lock_keys
        .iter()
        .filter(|(_, ts)| ts.is_some_and(|t| t > now_ms))
        .map(|(k, _)| k)
        .collect();

    let released: Vec<String> = if !active_locks.is_empty() {
        let r: Vec<String> = active_locks
            .iter()
            .filter(|k| is_lock_released_by_usage(&conn.provider, usage, k))
            .map(|k| (*k).clone())
            .collect();
        if r.is_empty() {
            return Ok(false);
        }
        r
    } else {
        if !is_lock_released_by_usage(&conn.provider, usage, MODEL_LOCK_ALL) {
            return Ok(false);
        }
        Vec::new()
    };

    let mut patch = Map::new();
    for (k, ts) in &lock_keys {
        let is_active = ts.is_some_and(|t| t > now_ms);
        if !is_active || released.contains(k) {
            patch.insert(k.clone(), Value::Null);
        }
    }
    if released.len() == active_locks.len() {
        patch.insert("testStatus".into(), json!("active"));
        patch.insert("rateLimitedUntil".into(), Value::Null);
        patch.insert("lastError".into(), Value::Null);
        patch.insert("errorCode".into(), Value::Null);
        patch.insert("lastErrorAt".into(), Value::Null);
        patch.insert("backoffLevel".into(), json!(0));
    }
    db.update_provider_connection(&conn.id, patch).await?;
    let short_id: String = conn.id.chars().take(8).collect();
    tracing::info!(
        provider = %conn.provider,
        connection_id = %short_id,
        released = released.len(),
        "usage shows quota available; released stale 429 lock(s)"
    );
    Ok(true)
}

fn claim_probe_slot(
    table: &LazyLock<Mutex<HashMap<String, i64>>>,
    connection_id: &str,
    ttl_ms: i64,
    now_ms: i64,
) -> bool {
    let Ok(mut map) = table.lock() else {
        return false;
    };
    map.retain(|_, &mut probed_at| now_ms - probed_at < ttl_ms);
    if map
        .get(connection_id)
        .is_some_and(|&probed_at| now_ms - probed_at < ttl_ms)
    {
        return false;
    }
    map.insert(connection_id.to_string(), now_ms);
    true
}

/// Probe live Claude OAuth usage endpoint (`open-sse/services/usage/claude.js:72-141`).
async fn fetch_claude_live_usage(clients: &HttpClients, creds: &Credentials) -> Option<Value> {
    let token = creds.access_token_str()?;
    let base_url = registry::transport("claude")
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("oauthUrl"))
        .and_then(Value::as_str)
        .unwrap_or(CLAUDE_OAUTH_USAGE_URL);
    let url = format!("{base_url}?cedar_ember=1");
    let mut probe_creds = creds.clone();
    probe_creds
        .provider_specific_data
        .insert("strictProxy".into(), Value::Bool(false));
    let client = clients.client_for(&url, Some(&probe_creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("User-Agent", CLAUDE_CLI_USAGE_UA)
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data = resp.json::<Value>().await.ok()?;
    Some(parse_claude_oauth_usage_payload(&data))
}

/// Normalize Claude `/api/oauth/usage` JSON into `{ plan: "Claude Code", quotas: {...} }`.
pub fn parse_claude_oauth_usage_payload(data: &Value) -> Value {
    let mut quotas = Map::new();
    let make_quota = |w: &Map<String, Value>| -> Option<Value> {
        let used = w.get("utilization").and_then(Value::as_f64)?;
        let remaining = (100.0 - used).max(0.0);
        let (reset_at, _) = parse_reset_time_val(w.get("resets_at"));
        Some(json!({
            "used": used,
            "total": 100,
            "remaining": remaining,
            "remainingPercentage": remaining,
            "resetAt": reset_at,
            "unlimited": false,
        }))
    };

    if let Some(w) = data.get("five_hour").and_then(Value::as_object) {
        if let Some(q) = make_quota(w) {
            quotas.insert("session (5h)".into(), q);
        }
    }
    if let Some(w) = data.get("seven_day").and_then(Value::as_object) {
        if let Some(q) = make_quota(w) {
            quotas.insert("weekly (7d)".into(), q);
        }
    }
    if let Some(obj) = data.as_object() {
        for (k, v) in obj {
            if let Some(suffix) = k.strip_prefix("seven_day_") {
                if let Some(w) = v.as_object() {
                    if let Some(q) = make_quota(w) {
                        quotas.insert(format!("weekly {suffix} (7d)"), q);
                    }
                }
            }
        }
    }
    if let Some(limits) = data.get("limits").and_then(Value::as_array) {
        for limit in limits {
            if limit.get("kind").and_then(Value::as_str) != Some("weekly_scoped") {
                continue;
            }
            let model_name = limit
                .pointer("/scope/model/display_name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            if model_name.is_empty() {
                continue;
            }
            if let Some(pct) = limit.get("percent").and_then(Value::as_f64) {
                let used = pct.clamp(0.0, 100.0);
                let remaining = (100.0 - used).max(0.0);
                let (reset_at, _) = parse_reset_time_val(limit.get("resets_at"));
                quotas.insert(
                    format!("weekly {model_name} (7d)"),
                    json!({
                        "used": used,
                        "total": 100,
                        "remaining": remaining,
                        "remainingPercentage": remaining,
                        "resetAt": reset_at,
                        "unlimited": false,
                    }),
                );
            }
        }
    }
    json!({
        "plan": "Claude Code",
        "quotas": Value::Object(quotas),
    })
}

/// Probe live Codex `/backend-api/wham/usage` endpoint (`open-sse/services/usage/codex.js:107-140`).
async fn fetch_codex_live_usage(clients: &HttpClients, creds: &Credentials) -> Option<Value> {
    let token = creds.access_token_str()?;
    let url = registry::transport("codex")
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("url"))
        .and_then(Value::as_str)
        .unwrap_or(CODEX_USAGE_URL);
    let mut probe_creds = creds.clone();
    probe_creds
        .provider_specific_data
        .insert("strictProxy".into(), Value::Bool(false));
    let client = clients.client_for(url, Some(&probe_creds)).ok()?;
    let mut req = client
        .get(url)
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json");
    if let Some(acct) = creds
        .psd_str("workspaceId")
        .or_else(|| creds.psd_str("accountId"))
        .or_else(|| creds.psd_str("chatgptAccountId"))
        .filter(|s| !s.is_empty())
    {
        req = req.header("ChatGPT-Account-ID", acct);
    }
    let resp = tokio::time::timeout(Duration::from_secs(10), req.send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data = resp.json::<Value>().await.ok()?;
    Some(parse_codex_usage_payload(&data))
}

/// Normalize Codex `/wham/usage` JSON into `{ limitReached, quotas }`.
pub fn parse_codex_usage_payload(data: &Value) -> Value {
    let normal = data
        .get("rate_limit")
        .or_else(|| data.get("rate_limits"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/codex"));
    let rl_body = normal
        .and_then(|n| n.get("rate_limit").filter(|v| v.is_object()).or(Some(n)))
        .and_then(Value::as_object);
    let limit_reached = rl_body
        .and_then(|b| b.get("limit_reached"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut quotas = Map::new();
    if let Some(b) = rl_body {
        for (key, field_a, field_b) in [
            ("session", "primary_window", "primary"),
            ("weekly", "secondary_window", "secondary"),
        ] {
            if let Some(w) = b.get(field_a).or_else(|| b.get(field_b)) {
                let used = w
                    .get("used_percent")
                    .or_else(|| w.get("percent_used"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
                    .clamp(0.0, 100.0);
                let (reset_at, _) = parse_reset_time_val(
                    w.get("reset_at")
                        .or_else(|| w.get("resets_at"))
                        .or_else(|| w.get("resetAt")),
                );
                quotas.insert(
                    key.into(),
                    json!({
                        "used": used,
                        "total": 100,
                        "remaining": (100.0 - used).max(0.0),
                        "remainingPercentage": (100.0 - used).max(0.0),
                        "resetAt": reset_at,
                        "unlimited": false,
                    }),
                );
            }
        }
    }
    json!({
        "plan": data
            .get("plan_type")
            .or_else(|| data.pointer("/summary/plan"))
            .and_then(Value::as_str)
            .unwrap_or("unknown"),
        "limitReached": limit_reached,
        "quotas": Value::Object(quotas),
    })
}

/// `recoverClaudeRateLimitLocks(providerId, model)` (`claudeQuotaRecovery.js:113-140`).
pub async fn recover_claude_rate_limit_locks(
    db: &Db,
    clients: &HttpClients,
    provider_id: &str,
    model: Option<&str>,
) -> bool {
    if provider_id != "claude" {
        return false;
    }
    let Ok(connections) = db
        .get_provider_connections(ConnectionFilter {
            provider: Some("claude".to_string()),
            is_active: Some(true),
        })
        .await
    else {
        return false;
    };
    let now_ms = Utc::now().timestamp_millis();
    let locked: Vec<Connection> = connections
        .into_iter()
        .filter(|c| is_claude_recovery_candidate(c, model, now_ms))
        .collect();
    if locked.is_empty() {
        return false;
    }

    let mut recovered = false;
    for conn in locked {
        if !claim_probe_slot(
            &CLAUDE_PROBE_TIMES,
            &conn.id,
            CLAUDE_RECOVERY_PROBE_TTL_MS,
            now_ms,
        ) {
            continue;
        }
        let read_started = Utc::now().timestamp_millis();
        let mut creds = Credentials::from_connection(&conn);
        let _ = check_and_refresh_token(db, clients, "claude", &mut creds).await;
        if creds.access_token_str().is_none() {
            continue;
        }
        if let Some(usage) = fetch_claude_live_usage(clients, &creds).await {
            if is_claude_usage_available(&usage, model) {
                let unlocked = release_rate_limit_from_usage(db, &conn.id, &usage, read_started)
                    .await
                    .unwrap_or(false);
                if unlocked {
                    recovered = true;
                }
            }
        }
    }
    recovered
}

/// `recoverCodexRateLimitLocks(providerId, model)` (`codexQuotaRecovery.js:71-98`).
pub async fn recover_codex_rate_limit_locks(
    db: &Db,
    clients: &HttpClients,
    provider_id: &str,
    model: Option<&str>,
) -> bool {
    if provider_id != "codex" {
        return false;
    }
    let Ok(connections) = db
        .get_provider_connections(ConnectionFilter {
            provider: Some("codex".to_string()),
            is_active: Some(true),
        })
        .await
    else {
        return false;
    };
    let now_ms = Utc::now().timestamp_millis();
    let locked: Vec<Connection> = connections
        .into_iter()
        .filter(|c| is_codex_recovery_candidate(c, model, now_ms))
        .collect();
    if locked.is_empty() {
        return false;
    }

    let mut recovered = false;
    for conn in locked {
        if !claim_probe_slot(
            &CODEX_PROBE_TIMES,
            &conn.id,
            CODEX_RECOVERY_PROBE_TTL_MS,
            now_ms,
        ) {
            continue;
        }
        let read_started = Utc::now().timestamp_millis();
        let mut creds = Credentials::from_connection(&conn);
        let _ = check_and_refresh_token(db, clients, "codex", &mut creds).await;
        if creds.access_token_str().is_none() {
            continue;
        }
        if let Some(usage) = fetch_codex_live_usage(clients, &creds).await {
            if is_codex_usage_available(&usage) {
                let unlocked = release_rate_limit_from_usage(db, &conn.id, &usage, read_started)
                    .await
                    .unwrap_or(false);
                if unlocked {
                    recovered = true;
                }
            }
        }
    }
    recovered
}

/// Dispatch out-of-band rate-limit recovery for supported providers (`claude`, `codex`).
pub async fn recover_rate_limit_locks(
    db: &Db,
    clients: &HttpClients,
    provider_id: &str,
    model: Option<&str>,
) -> bool {
    match provider_id {
        "claude" => recover_claude_rate_limit_locks(db, clients, provider_id, model).await,
        "codex" => recover_codex_rate_limit_locks(db, clients, provider_id, model).await,
        _ => false,
    }
}

/// Clear all in-memory quota/guard caches (test helper).
#[cfg(test)]
pub fn reset_quota_guards_for_tests() {
    if let Ok(mut m) = AG_QUOTA_CACHE.lock() {
        m.clear();
    }
    if let Ok(mut m) = AG_LAST_REFRESH_AT.lock() {
        m.clear();
    }
    if let Ok(mut m) = AG_STRIKE_COUNTS.lock() {
        m.clear();
    }
    if let Ok(mut m) = AG_STRIKE_BLOCKS.lock() {
        m.clear();
    }
    if let Ok(mut m) = AG_REFUSALS.lock() {
        m.clear();
    }
    if let Ok(mut m) = CLAUDE_PROBE_TIMES.lock() {
        m.clear();
    }
    if let Ok(mut m) = CODEX_PROBE_TIMES.lock() {
        m.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn antigravity_three_strike_circuit_breaker_backoff_and_reset() {
        let conn = "ag-strike-test-conn";
        let model = "gemini-4-hydrogen-high";
        let t0 = 1_700_000_000_000i64;

        // Strike 1 & 2 within 60s window do not trip yet
        assert_eq!(record_antigravity_quota_strike(conn, model, t0), None);
        assert_eq!(
            record_antigravity_quota_strike(conn, model, t0 + 20_000),
            None
        );
        assert_eq!(
            antigravity_model_exhausted_until_ms(conn, model, t0 + 25_000),
            None
        );

        // If >60s elapse after strike 1, the window resets to strike 1
        assert_eq!(
            record_antigravity_quota_strike(conn, model, t0 + AG_STRIKE_WINDOW_MS + 1_000),
            None
        );
        // Strike 2 in new window
        let t1 = t0 + AG_STRIKE_WINDOW_MS + 1_000;
        assert_eq!(
            record_antigravity_quota_strike(conn, model, t1 + 10_000),
            None
        );
        // Strike 3 in new window -> 15m block!
        let t_trip = t1 + 30_000;
        let blocked = record_antigravity_quota_strike(conn, model, t_trip);
        assert_eq!(blocked, Some(t_trip + AG_STRIKE_BLOCK_MS));
        assert_eq!(
            antigravity_model_exhausted_until_ms(conn, model, t_trip + 1_000),
            Some(t_trip + AG_STRIKE_BLOCK_MS)
        );
        // After 15m elapses, no longer blocked
        assert_eq!(
            antigravity_model_exhausted_until_ms(conn, model, t_trip + AG_STRIKE_BLOCK_MS + 1),
            None
        );

        // Re-trip and verify clear_antigravity_strikes removes synthesized block
        let t2 = t_trip + AG_STRIKE_BLOCK_MS + 5_000;
        assert_eq!(record_antigravity_quota_strike(conn, model, t2), None);
        assert_eq!(
            record_antigravity_quota_strike(conn, model, t2 + 1_000),
            None
        );
        let b2 = record_antigravity_quota_strike(conn, model, t2 + 2_000).unwrap();
        assert_eq!(
            antigravity_model_exhausted_until_ms(conn, model, t2 + 3_000),
            Some(b2)
        );
        clear_antigravity_strikes(conn, model);
        assert_eq!(
            antigravity_model_exhausted_until_ms(conn, model, t2 + 3_000),
            None
        );
    }

    #[test]
    fn antigravity_model_quota_family_and_tier_alias_resolution() {
        let now_ms = 1_700_000_000_000i64;
        let future_ms = now_ms + 3_600_000;
        let mut quotas = HashMap::new();
        quotas.insert(
            "gemini-4-hydrogen-high".to_string(),
            AntigravityQuotaEntry {
                used: 1000,
                total: 1000,
                remaining_percentage: 0.0,
                reset_at: Some(format_ms_iso(future_ms)),
                reset_at_ms: Some(future_ms),
                display_name: Some("Gemini 4 Hydrogen High".into()),
            },
        );
        quotas.insert(
            "claude_gpt_weekly".to_string(),
            AntigravityQuotaEntry {
                used: 1000,
                total: 1000,
                remaining_percentage: 0.0,
                reset_at: Some(format_ms_iso(future_ms + 1000)),
                reset_at_ms: Some(future_ms + 1000),
                display_name: Some("Claude & GPT (Weekly)".into()),
            },
        );

        // Base tier alias resolves to `-high`
        let q = get_antigravity_model_quota(&quotas, "ag/gemini-4-hydrogen(high)", now_ms).unwrap();
        assert_eq!(q.remaining_percentage, 0.0);
        assert_eq!(q.reset_at_ms, Some(future_ms));

        // Family bucket blocks Claude models on Antigravity
        let cq = get_antigravity_model_quota(&quotas, "claude-opus-5-5", now_ms).unwrap();
        assert_eq!(cq.remaining_percentage, 0.0);
        assert_eq!(cq.reset_at_ms, Some(future_ms + 1000));
    }

    #[test]
    fn antigravity_429_content_fingerprint_cache_hit_miss_and_replay() {
        let env_a = json!({
            "model": "gemini-4-hydrogen",
            "project": "proj-1",
            "requestId": "req-1",
            "request": {
                "systemInstruction": { "parts": [{ "text": "You are helper" }] },
                "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
                "sessionId": "sess-aaa"
            }
        });
        let env_a_retry = json!({
            "model": "gemini-4-hydrogen",
            "project": "proj-2",
            "requestId": "req-999",
            "request": {
                "systemInstruction": { "parts": [{ "text": "You are helper" }] },
                "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }],
                "sessionId": "sess-bbb"
            }
        });
        let env_b = json!({
            "model": "gemini-4-hydrogen",
            "request": {
                "systemInstruction": { "parts": [{ "text": "Different system" }] },
                "contents": [{ "role": "user", "parts": [{ "text": "hello" }] }]
            }
        });

        let fp_a1 = fingerprint_antigravity_request(Some("ag-fp-acct"), &env_a).unwrap();
        let fp_a2 = fingerprint_antigravity_request(Some("ag-fp-acct"), &env_a_retry).unwrap();
        let fp_b = fingerprint_antigravity_request(Some("ag-fp-acct"), &env_b).unwrap();
        assert_eq!(fp_a1, fp_a2, "per-call ids must not alter fingerprint");
        assert_ne!(fp_a1, fp_b, "different prompt must produce different key");

        let t0 = 1_700_000_000_000i64;
        assert!(get_active_antigravity_refusal(&fp_a1, t0).is_none());

        // Strike 1: 2 min block
        let r1 = remember_antigravity_429_refusal(&fp_a1, None, t0).unwrap();
        assert_eq!(r1.strikes, 1);
        assert_eq!(r1.block_ms, REFUSAL_BLOCK_BASE_MS);

        let hit = get_active_antigravity_refusal(&fp_a2, t0 + 30_000).unwrap();
        assert_eq!(hit.strikes, 1);
        assert_eq!(hit.remaining_ms, REFUSAL_BLOCK_BASE_MS - 30_000);
        assert!(get_active_antigravity_refusal(&fp_b, t0 + 30_000).is_none());

        let (secs, msg) = build_antigravity_refusal_replay_message(&hit);
        assert_eq!(secs, 90);
        assert!(is_antigravity_refusal_replay(429, &msg));
        assert!(is_antigravity_refusal_replay(400, &msg));

        // Repeat after expiry within 60m escalates to 4 min
        let t2 = t0 + REFUSAL_BLOCK_BASE_MS + 1_000;
        assert!(get_active_antigravity_refusal(&fp_a1, t2).is_none());
        let r2 = remember_antigravity_429_refusal(&fp_a1, None, t2).unwrap();
        assert_eq!(r2.strikes, 2);
        assert_eq!(r2.block_ms, REFUSAL_BLOCK_BASE_MS * 2);

        // Per-request 429 retry budget (default 2: first 429 allows 1 retry, second stops)
        let mut budget = Antigravity429Budget::with_max(2);
        assert!(budget.record_429_and_can_retry());
        assert!(!budget.record_429_and_can_retry());
    }

    #[tokio::test]
    async fn claude_and_codex_out_of_band_quota_recovery_eligibility_and_lock_release() {
        let db = Db::open_in_memory().unwrap();
        let future_iso = format_ms_iso(Utc::now().timestamp_millis() + 3_600_000);
        let past_err_iso = format_ms_iso(Utc::now().timestamp_millis() - 60_000);

        let claude_conn = db
            .create_provider_connection(obj(json!({
                "provider": "claude",
                "authType": "oauth",
                "name": "cc-1",
                "accessToken": "sk-ant-oat-1",
            })))
            .await
            .unwrap();
        let claude_conn = db
            .update_provider_connection(
                &claude_conn.id,
                obj(json!({
                    "testStatus": "unavailable",
                    "errorCode": 429,
                    "lastError": "rate limit",
                    "lastErrorAt": past_err_iso,
                    "rateLimitedUntil": future_iso,
                    "modelLock_claude-opus-5-5": future_iso,
                })),
            )
            .await
            .unwrap()
            .unwrap();
        let codex_conn = db
            .create_provider_connection(obj(json!({
                "provider": "codex",
                "authType": "oauth",
                "name": "cx-1",
                "accessToken": "tok-cx-1",
            })))
            .await
            .unwrap();
        let codex_conn = db
            .update_provider_connection(
                &codex_conn.id,
                obj(json!({
                    "testStatus": "unavailable",
                    "errorCode": 429,
                    "lastError": "usage_limit_reached",
                    "lastErrorAt": past_err_iso,
                    "rateLimitedUntil": future_iso,
                    "modelLock_gpt-5.6-sol": future_iso,
                })),
            )
            .await
            .unwrap()
            .unwrap();

        let now_ms = Utc::now().timestamp_millis();
        assert!(is_claude_recovery_candidate(
            &claude_conn,
            Some("claude-opus-5-5"),
            now_ms
        ));
        assert!(is_codex_recovery_candidate(
            &codex_conn,
            Some("gpt-5.6-sol"),
            now_ms
        ));

        // Exhausted Claude payload keeps lock
        let exhausted_claude = parse_claude_oauth_usage_payload(&json!({
            "five_hour": { "utilization": 100.0 },
            "seven_day": { "utilization": 40.0 }
        }));
        assert!(!is_claude_usage_available(
            &exhausted_claude,
            Some("claude-opus-5-5")
        ));
        assert!(
            !release_rate_limit_from_usage(&db, &claude_conn.id, &exhausted_claude, now_ms)
                .await
                .unwrap()
        );

        // Reset Claude payload (sonnet exhausted, opus available) releases opus lock!
        let available_claude = parse_claude_oauth_usage_payload(&json!({
            "five_hour": { "utilization": 25.0 },
            "seven_day": { "utilization": 30.0 },
            "seven_day_sonnet": { "utilization": 100.0 },
            "seven_day_opus": { "utilization": 15.0 }
        }));
        assert!(is_claude_usage_available(
            &available_claude,
            Some("claude-opus-5-5")
        ));
        assert!(!is_claude_usage_available(
            &available_claude,
            Some("claude-sonnet-5-5")
        ));
        assert!(
            release_rate_limit_from_usage(&db, &claude_conn.id, &available_claude, now_ms)
                .await
                .unwrap()
        );
        let reloaded_claude = db
            .get_provider_connection_by_id(&claude_conn.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_claude.str_field("testStatus"), Some("active"));
        assert!(!is_model_lock_active(
            &reloaded_claude,
            Some("claude-opus-5-5"),
            now_ms
        ));

        // Codex limit_reached=true keeps lock, limit_reached=false releases lock
        let limited_codex = parse_codex_usage_payload(&json!({
            "plan_type": "plus",
            "rate_limit": { "limit_reached": true, "primary_window": { "used_percent": 100 } }
        }));
        assert!(!is_codex_usage_available(&limited_codex));
        assert!(
            !release_rate_limit_from_usage(&db, &codex_conn.id, &limited_codex, now_ms)
                .await
                .unwrap()
        );

        let available_codex = parse_codex_usage_payload(&json!({
            "plan_type": "plus",
            "rate_limit": { "limit_reached": false, "primary_window": { "used_percent": 10 } }
        }));
        assert!(is_codex_usage_available(&available_codex));
        assert!(
            release_rate_limit_from_usage(&db, &codex_conn.id, &available_codex, now_ms)
                .await
                .unwrap()
        );
        let reloaded_codex = db
            .get_provider_connection_by_id(&codex_conn.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(reloaded_codex.str_field("testStatus"), Some("active"));
        assert!(!is_model_lock_active(
            &reloaded_codex,
            Some("gpt-5.6-sol"),
            now_ms
        ));
    }
}

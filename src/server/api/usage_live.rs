//! Live provider quota fetchers, rate-limit reset grants, request logs,
//! and event-driven usage SSE stream
//! (reference: `open-sse/services/usage/*.js`, `src/app/api/usage/[connectionId]/route.js`,
//! `src/app/api/usage/[connectionId]/claude-reset/route.js`,
//! `src/app/api/usage/[connectionId]/codex-reset-credits/route.js`,
//! `src/app/api/usage/{logs,request-logs,stream}/route.js`).

use crate::db::Connection;
use crate::error::json_response;
use crate::executor::providers::build_kiro_identity_headers;
use crate::executor::qoder_zed::{
    build_zed_user_auth_header, get_mimo_account_cookie, md5_hex, resolve_mimo_server_base,
    MIMO_API_UA, ZED_CLOUD_BASE_URL, ZED_HEADER_SYSTEM_ID,
};
use crate::executor::rpc_providers::build_cursor_headers;
use crate::executor::{persist_refreshed_credentials_to_db, refresh_with_retry, DefaultExecutor};
use crate::registry;
use crate::server::api::providers_ext::{
    apply_refreshed_to_creds, apply_relay_url, build_cline_headers, build_commandcode_headers,
    build_grok_cli_headers, hydrate_creds_proxy, resolve_qoder_credentials,
    ANTIGRAVITY_IDE_BASE_URL, ANTIGRAVITY_IDE_USER_AGENT, ANTIGRAVITY_IDE_VERSION, APP_VERSION,
    GOOGLE_AI_PLAN_USER_AGENT, GROK_CLI_BASE_URL,
};
use crate::state::AppState;
use crate::telemetry::LiveUsageEvent;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use chrono::{DateTime, Datelike, TimeZone, Timelike, Utc};
use futures_util::future::join_all;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

const AUTH_EXPIRED_PATTERNS: &[&str] = &[
    "expired",
    "authentication",
    "unauthorized",
    "401",
    "re-authorize",
];

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.337 (external, cli)";

const CLAUDE_USAGE_CACHE_TTL_MS: i64 = 300_000;
const CLAUDE_429_COOLDOWN_MS: i64 = 180_000;
const ANTIGRAVITY_WEEKLY_TTL_MS: i64 = 180_000;

const KIRO_DEFAULT_BUILDER_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";
const KIRO_DEFAULT_SOCIAL_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:699475941385:profile/EHGA3GRVQMUK";

const MINIMAX_CODE_SIGN_SECRET: &str = "I*7Cf%WZ#S&%1RlZJ&C2";
const GROK_GRPC_CREDITS_URL: &str =
    "https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig";
const GRPC_WEB_EMPTY_REQUEST_FRAME: [u8; 5] = [0, 0, 0, 0, 0];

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

#[derive(Clone)]
struct CachedQuota {
    result: Value,
    expires_at_ms: i64,
}

type AntigravityWeeklyCacheMap = HashMap<String, (Map<String, Value>, i64)>;

static CLAUDE_USAGE_CACHE: LazyLock<Mutex<HashMap<String, CachedQuota>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CLAUDE_429_COOLDOWN: LazyLock<Mutex<HashMap<String, i64>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static ANTIGRAVITY_WEEKLY_CACHE: LazyLock<Mutex<AntigravityWeeklyCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn to_header_map(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            out.insert(hn, hv);
        }
    }
    out
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => {
            let mut out = first.to_uppercase().to_string();
            out.push_str(&chars.as_str().to_lowercase());
            out
        }
    }
}

fn title_case_words(s: &str) -> String {
    s.split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(capitalize_first)
        .collect::<Vec<_>>()
        .join(" ")
}

fn cloud_code_client_metadata() -> Value {
    let platform = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => 2,
        ("macos", _) => 1,
        ("linux", "aarch64") => 4,
        ("linux", _) => 3,
        ("windows", _) => 5,
        _ => 0,
    };
    json!({
        "ideType": 9,
        "platform": platform,
        "pluginType": 2,
    })
}

/// JavaScript-identical `encodeURIComponent` (leaves `A-Za-z0-9-_.!~*'()` unescaped).
fn js_encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 16);
    for b in input.as_bytes() {
        let unescaped = b.is_ascii_alphanumeric()
            || matches!(
                *b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unescaped {
            out.push(*b as char);
        } else {
            out.push('%');
            let hi = (b >> 4) & 0x0F;
            let lo = b & 0x0F;
            out.push(
                char::from_digit(u32::from(hi), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(lo), 16)
                    .unwrap_or('0')
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn is_auth_expired_str(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    AUTH_EXPIRED_PATTERNS.iter().any(|p| lower.contains(p))
}

fn is_auth_expired_usage(usage: &Value) -> bool {
    usage
        .get("message")
        .and_then(Value::as_str)
        .is_some_and(is_auth_expired_str)
}

fn parse_reset_time(val: Option<&Value>) -> Value {
    let Some(v) = val else {
        return Value::Null;
    };
    match v {
        Value::Null => Value::Null,
        Value::Number(n) => {
            if let Some(num) = n.as_f64() {
                if !num.is_finite() || num <= 0.0 {
                    return Value::Null;
                }
                let ms = if num < 1e12 {
                    (num * 1000.0) as i64
                } else {
                    num as i64
                };
                Utc.timestamp_millis_opt(ms)
                    .single()
                    .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Value::Null;
            }
            if trimmed.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(num) = trimmed.parse::<i64>() {
                    if num <= 0 {
                        return Value::Null;
                    }
                    let ms = if num < 1_000_000_000_000 {
                        num * 1000
                    } else {
                        num
                    };
                    return Utc
                        .timestamp_millis_opt(ms)
                        .single()
                        .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                        .unwrap_or(Value::Null);
                }
            }
            if let Ok(d) = DateTime::parse_from_rfc3339(trimmed) {
                return json!(d
                    .with_timezone(&Utc)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string());
            }
            if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
                return json!(naive.and_utc().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
            }
            if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
                if let Some(dt) = date.and_hms_opt(0, 0, 0) {
                    return json!(dt.and_utc().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
                }
            }
            Value::Null
        }
        _ => Value::Null,
    }
}

fn to_finite_f64(v: Option<&Value>, fallback: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()).unwrap_or(fallback),
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(fallback),
        _ => fallback,
    }
}

fn to_opt_finite_f64(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
            }
        }
        _ => None,
    }
}

fn is_apikey_usage_eligible(provider: &str) -> bool {
    registry::entry(provider)
        .and_then(|e| e.extra.get("features"))
        .and_then(|f| f.get("usageApikey"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn is_lease_connection(conn: &Connection) -> bool {
    matches!(
        conn.provider.as_str(),
        "minimax-code" | "minimax-code-global"
    ) && conn
        .provider_specific_data()
        .get("leaseMode")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn usage_url_from_registry(provider: &str, key: &str, fallback: &str) -> String {
    registry::transport(provider)
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get(key))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

fn credentials_need_refresh(creds: &Credentials) -> bool {
    let Some(ref exp) = creds.expires_at else {
        return creds.access_token.is_none() && creds.refresh_token.is_some();
    };
    let Some(exp_ms) = crate::util::parse_iso_ms(exp) else {
        return false;
    };
    let lead_ms = 5 * 60 * 1000;
    chrono::Utc::now().timestamp_millis() + lead_ms >= exp_ms
}

/// Persist refreshed OAuth credentials to DB and update in-memory `Credentials`.
async fn refresh_and_persist(
    state: &AppState,
    conn: &mut Connection,
    creds: &mut Credentials,
    force: bool,
) -> Result<(), String> {
    if let Ok(Some(latest)) = state.db.get_provider_connection_by_id(&conn.id).await {
        *conn = latest;
        *creds = Credentials::from_connection(conn);
        hydrate_creds_proxy(&state.db, creds, true).await;
    }
    if !force && !credentials_need_refresh(creds) {
        return Ok(());
    }
    let exec = DefaultExecutor::new(&conn.provider);
    let Some(refreshed) = refresh_with_retry(&exec, &state.http, creds, 2).await else {
        if creds.access_token.is_some() {
            return Ok(());
        }
        return Err("Failed to refresh credentials. Please re-authorize the connection.".into());
    };
    if refreshed.unrecoverable {
        return Err("Refresh token invalid or reused. Please re-authorize the connection.".into());
    }
    if refreshed.has_credential_update() {
        let _ = persist_refreshed_credentials_to_db(&state.db, &conn.id, &refreshed).await;
        apply_refreshed_to_creds(creds, &refreshed);
        if let Ok(Some(updated)) = state.db.get_provider_connection_by_id(&conn.id).await {
            *conn = updated;
        }
    }
    Ok(())
}

/// Clear local rate-limit / model locks (`buildClearModelLocksUpdate` + `testStatus: "active"`).
async fn clear_local_locks(state: &AppState, conn: &Connection) {
    let mut patch = Map::new();
    patch.insert("testStatus".into(), json!("active"));
    patch.insert("rateLimitedUntil".into(), Value::Null);
    patch.insert("backoffLevel".into(), json!(0));
    patch.insert("lastError".into(), Value::Null);
    patch.insert("lastErrorAt".into(), Value::Null);
    patch.insert("errorCode".into(), Value::Null);
    for (k, _) in conn.lock_keys() {
        patch.insert(k.clone(), Value::Null);
    }
    let _ = state.db.update_provider_connection(&conn.id, patch).await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Claude (`open-sse/services/usage/claude.js`)
// ─────────────────────────────────────────────────────────────────────────────

/// Parse `cedar_ember` reset grants (`parseClaudeResetGrants` in `open-sse/services/usage/claude.js`).
fn parse_claude_reset_grants(block: Option<&Value>) -> Value {
    let Some(obj) = block.and_then(Value::as_object) else {
        return Value::Null;
    };
    if obj.get("eligible").and_then(Value::as_bool) != Some(true) {
        return Value::Null;
    }
    let Some(raw_grants) = obj.get("grants").and_then(Value::as_array) else {
        return Value::Null;
    };
    let active: Vec<&Map<String, Value>> = raw_grants
        .iter()
        .filter_map(Value::as_object)
        .filter(|g| {
            g.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
                && g.get("paused").and_then(Value::as_bool) != Some(true)
                && to_finite_f64(g.get("resets_left"), 0.0) > 0.0
        })
        .collect();
    let next_id = obj.get("next_grant_id").and_then(Value::as_str);
    let next = next_id
        .and_then(|nid| {
            active
                .iter()
                .find(|g| g.get("id").and_then(Value::as_str) == Some(nid))
        })
        .or_else(|| active.first())
        .copied();
    let available_count: i64 = active
        .iter()
        .map(|g| to_finite_f64(g.get("resets_left"), 0.0) as i64)
        .sum();
    let grants_out: Vec<Value> = raw_grants
        .iter()
        .filter_map(Value::as_object)
        .filter(|g| g.get("id").and_then(Value::as_str).is_some_and(|s| !s.is_empty()))
        .map(|g| {
            json!({
                "id": g.get("id").and_then(Value::as_str).unwrap_or(""),
                "label": g.get("label").and_then(Value::as_str).unwrap_or(""),
                "resetsLeft": to_finite_f64(g.get("resets_left"), 0.0) as i64,
                "resetsTotal": to_finite_f64(g.get("resets_total"), 0.0) as i64,
                "startsAt": g.get("starts_at").cloned().unwrap_or(Value::Null),
                "endsAt": g.get("ends_at").cloned().unwrap_or(Value::Null),
                "clears": g.get("clears").and_then(Value::as_array).cloned().unwrap_or_default(),
                "paused": g.get("paused").and_then(Value::as_bool) == Some(true),
                "usableNow": g.get("usable_now").and_then(Value::as_bool) == Some(true),
                "useRequiresLimit": g.get("use_requires_limit").and_then(Value::as_bool) != Some(false),
            })
        })
        .collect();
    json!({
        "availableCount": available_count,
        "nextGrantId": next.and_then(|g| g.get("id")).cloned().unwrap_or(Value::Null),
        "expiresAt": next.and_then(|g| g.get("ends_at")).cloned().unwrap_or(Value::Null),
        "clears": next.and_then(|g| g.get("clears")).and_then(Value::as_array).cloned().unwrap_or_default(),
        "cooldownUntil": obj.get("cooldown_until").cloned().unwrap_or(Value::Null),
        "weeklyResetsAt": obj.get("weekly_resets_at").cloned().unwrap_or(Value::Null),
        "grants": grants_out,
    })
}

fn parse_claude_oauth_usage_body(data: &Value) -> Value {
    let mut quotas = Map::new();
    let make_quota = |w: &Map<String, Value>| -> Option<Value> {
        let used = w.get("utilization").and_then(Value::as_f64)?;
        let remaining = (100.0 - used).max(0.0);
        Some(json!({
            "used": used,
            "total": 100,
            "remaining": remaining,
            "remainingPercentage": remaining,
            "resetAt": parse_reset_time(w.get("resets_at")),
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
                quotas.insert(
                    format!("weekly {model_name} (7d)"),
                    json!({
                        "used": used,
                        "total": 100,
                        "remaining": remaining,
                        "remainingPercentage": remaining,
                        "resetAt": parse_reset_time(limit.get("resets_at")),
                        "unlimited": false,
                    }),
                );
            }
        }
    }
    json!({
        "plan": "Claude Code",
        "extraUsage": data.get("extra_usage").cloned().unwrap_or(Value::Null),
        "resetCredits": parse_claude_reset_grants(data.get("cedar_ember")),
        "quotas": Value::Object(quotas),
    })
}

async fn fetch_claude_usage_legacy(state: &AppState, token: &str, creds: &Credentials) -> Value {
    let settings_url = usage_url_from_registry(
        "claude",
        "settingsUrl",
        "https://api.anthropic.com/v1/settings",
    );
    let org_url_tmpl = usage_url_from_registry(
        "claude",
        "orgUrl",
        "https://api.anthropic.com/v1/organizations/{org_id}/usage",
    );
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("anthropic-version".into(), ANTHROPIC_API_VERSION.into());
    let target = apply_relay_url(&settings_url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Claude connected. Usage API requires admin permissions." });
    };
    let Ok(Ok(settings_resp)) = tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    else {
        return json!({ "message": "Claude connected. Usage API requires admin permissions." });
    };

    if settings_resp.status().is_success() {
        let settings: Value = settings_resp.json().await.unwrap_or_else(|_| json!({}));
        let plan = settings
            .get("plan")
            .and_then(Value::as_str)
            .unwrap_or("Unknown");
        let org_name = settings.get("organization_name").cloned();
        if let Some(org_id) = settings
            .get("organization_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let org_url = org_url_tmpl.replace("{org_id}", org_id);
            let mut ohdrs = IndexMap::new();
            ohdrs.insert("Authorization".into(), format!("Bearer {token}"));
            ohdrs.insert("anthropic-version".into(), ANTHROPIC_API_VERSION.into());
            let otarget = apply_relay_url(&org_url, &mut ohdrs, creds);
            if let Ok(oclient) = state.http.client_for(&otarget, Some(creds)) {
                if let Ok(Ok(u_resp)) = tokio::time::timeout(
                    Duration::from_secs(12),
                    oclient.get(&otarget).headers(to_header_map(&ohdrs)).send(),
                )
                .await
                {
                    if u_resp.status().is_success() {
                        let usage: Value = u_resp.json().await.unwrap_or_else(|_| json!({}));
                        return json!({
                            "plan": plan,
                            "organization": org_name,
                            "quotas": usage,
                        });
                    }
                }
            }
        }
        return json!({
            "plan": plan,
            "organization": org_name,
            "message": "Claude connected. Usage details require admin access.",
        });
    }
    json!({ "message": "Claude connected. Usage API requires admin permissions." })
}

fn claude_cache_lookup(token: &str, force: bool, now_ms: i64) -> (Option<Value>, Option<Value>) {
    if force || token.is_empty() {
        return (None, None);
    }
    let Ok(guard) = CLAUDE_USAGE_CACHE.lock() else {
        return (None, None);
    };
    let Some(entry) = guard.get(token) else {
        return (None, None);
    };
    if entry.expires_at_ms > now_ms {
        (Some(entry.result.clone()), Some(entry.result.clone()))
    } else {
        (None, Some(entry.result.clone()))
    }
}

fn claude_is_in_429_cooldown(token: &str, now_ms: i64) -> bool {
    CLAUDE_429_COOLDOWN
        .lock()
        .ok()
        .and_then(|g| g.get(token).copied())
        .is_some_and(|until| now_ms < until)
}

async fn fetch_claude_usage(state: &AppState, creds: &Credentials, force: bool) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Claude connected. No access token available." });
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    let (fresh_hit, stale_hit) = claude_cache_lookup(token, force, now_ms);
    if let Some(hit) = fresh_hit {
        return hit;
    }

    let result = fetch_claude_usage_raw(state, token, creds, force).await;
    if result.get("quotas").is_some_and(Value::is_object) {
        if let Ok(mut g) = CLAUDE_USAGE_CACHE.lock() {
            if g.len() > 256 {
                g.clear();
            }
            g.insert(
                token.to_string(),
                CachedQuota {
                    result: result.clone(),
                    expires_at_ms: chrono::Utc::now().timestamp_millis()
                        + CLAUDE_USAGE_CACHE_TTL_MS,
                },
            );
        }
        return result;
    }
    if let Some(stale) = stale_hit {
        return stale;
    }
    result
}

async fn fetch_claude_usage_raw(
    state: &AppState,
    token: &str,
    creds: &Credentials,
    force: bool,
) -> Value {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force && claude_is_in_429_cooldown(token, now_ms) {
        return fetch_claude_usage_legacy(state, token, creds).await;
    }

    let oauth_url = usage_url_from_registry(
        "claude",
        "oauthUrl",
        "https://api.anthropic.com/api/oauth/usage",
    );
    let url_with_param = format!("{oauth_url}?cedar_ember=1");

    let send_oauth = |target_raw: &str| {
        let mut hdrs = IndexMap::new();
        hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        hdrs.insert("anthropic-beta".into(), "oauth-2025-04-20".into());
        hdrs.insert("anthropic-version".into(), ANTHROPIC_API_VERSION.into());
        hdrs.insert("User-Agent".into(), CLAUDE_CLI_USER_AGENT.into());
        let target = apply_relay_url(target_raw, &mut hdrs, creds);
        let http = state.http.clone();
        let c = creds.clone();
        async move {
            let client = http.client_for(&target, Some(&c))?;
            tokio::time::timeout(
                Duration::from_secs(12),
                client.get(&target).headers(to_header_map(&hdrs)).send(),
            )
            .await
            .map_err(|_| "Usage request timed out.".to_string())?
            .map_err(|e| format!("Unable to fetch usage: {e}"))
        }
    };

    let resp = match send_oauth(&url_with_param).await {
        Ok(r) => r,
        Err(msg) => return json!({ "message": format!("Claude connected. {msg}") }),
    };

    if resp.status().is_success() {
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        return parse_claude_oauth_usage_body(&data);
    }

    let status = resp.status().as_u16();
    if status == 429 {
        if let Ok(mut g) = CLAUDE_429_COOLDOWN.lock() {
            g.insert(
                token.to_string(),
                chrono::Utc::now().timestamp_millis() + CLAUDE_429_COOLDOWN_MS,
            );
        }
        return fetch_claude_usage_legacy(state, token, creds).await;
    }

    // Retry plain `/api/oauth/usage` without `?cedar_ember=1` when the query param is rejected.
    if status != 401 {
        if let Ok(retry_resp) = send_oauth(&oauth_url).await {
            if retry_resp.status().is_success() {
                let data: Value = retry_resp.json().await.unwrap_or_else(|_| json!({}));
                return parse_claude_oauth_usage_body(&data);
            }
            if retry_resp.status().as_u16() == 429 {
                if let Ok(mut g) = CLAUDE_429_COOLDOWN.lock() {
                    g.insert(
                        token.to_string(),
                        chrono::Utc::now().timestamp_millis() + CLAUDE_429_COOLDOWN_MS,
                    );
                }
            }
        }
    }

    let legacy = fetch_claude_usage_legacy(state, token, creds).await;
    if legacy.get("quotas").is_some() {
        return legacy;
    }
    if status == 401 {
        return json!({ "message": "Claude OAuth token expired (401). Please re-authorize." });
    }
    legacy
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Codex (`open-sse/services/usage/codex.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn format_codex_window(window: &Value) -> Value {
    let used = to_finite_f64(
        window
            .get("used_percent")
            .or_else(|| window.get("percent_used")),
        0.0,
    )
    .clamp(0.0, 100.0);
    json!({
        "used": used,
        "total": 100,
        "remaining": (100.0 - used).max(0.0),
        "resetAt": parse_reset_time(
            window
                .get("reset_at")
                .or_else(|| window.get("resets_at"))
                .or_else(|| window.get("resetAt"))
        ),
        "unlimited": false,
    })
}

fn append_codex_windows(quotas: &mut Map<String, Value>, prefix: &str, snapshot: Option<&Value>) {
    let Some(snap) = snapshot.filter(|v| v.is_object()) else {
        return;
    };
    let rl = snap
        .get("rate_limit")
        .filter(|v| v.is_object())
        .unwrap_or(snap);
    let primary = rl
        .get("primary_window")
        .or_else(|| rl.get("primary"))
        .or_else(|| snap.get("primary_window"))
        .or_else(|| snap.get("primary"));
    let secondary = rl
        .get("secondary_window")
        .or_else(|| rl.get("secondary"))
        .or_else(|| snap.get("secondary_window"))
        .or_else(|| snap.get("secondary"));
    if let Some(p) = primary.filter(|v| v.is_object()) {
        let key = if prefix.is_empty() {
            "session".to_string()
        } else {
            format!("{prefix}_session")
        };
        quotas.insert(key, format_codex_window(p));
    }
    if let Some(s) = secondary.filter(|v| v.is_object()) {
        let key = if prefix.is_empty() {
            "weekly".to_string()
        } else {
            format!("{prefix}_weekly")
        };
        quotas.insert(key, format_codex_window(s));
    }
}

pub(crate) fn build_codex_usage_headers(
    token: &str,
    creds: &Credentials,
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Bearer {token}"));
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("OpenAI-Beta".into(), "codex-1".into());
    headers.insert("originator".into(), "codex_cli_rs".into());
    if let Some(aid) = creds
        .psd_str("workspaceId")
        .or_else(|| creds.psd_str("accountId"))
        .or_else(|| creds.psd_str("chatgptAccountId"))
        .filter(|s| !s.is_empty())
    {
        headers.insert("ChatGPT-Account-ID".into(), aid.to_string());
    }
    headers
}

async fn fetch_codex_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Codex connected. No access token available." });
    };
    let url = usage_url_from_registry("codex", "url", "https://chatgpt.com/backend-api/wham/usage");
    let mut hdrs = build_codex_usage_headers(token, creds);
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let client = match state.http.client_for(&target, Some(creds)) {
        Ok(c) => c,
        Err(e) => return json!({ "message": format!("Failed to fetch Codex usage: {e}") }),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Failed to fetch Codex usage: {e}") }),
        Err(_) => return json!({ "message": "Codex connected. Usage request timed out." }),
    };
    if !resp.status().is_success() {
        return json!({
            "message": format!("Codex connected. Usage API temporarily unavailable ({}).", resp.status().as_u16())
        });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let normal_rl = data
        .get("rate_limit")
        .or_else(|| data.get("rate_limits"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/codex"));
    let review_rl = data
        .get("code_review_rate_limit")
        .or_else(|| data.get("review_rate_limit"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/code_review"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/codex_review"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/review"))
        .or_else(|| {
            data.get("additional_rate_limits")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|e| {
                        let id = e
                            .get("limit_name")
                            .or_else(|| e.get("metered_feature"))
                            .or_else(|| e.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        id.contains("review")
                    })
                })
        });
    let spark_rl = data
        .get("spark_rate_limit")
        .or_else(|| data.get("gpt_5_3_codex_spark_rate_limit"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/gpt-5.3-codex-spark"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/gpt_5_3_codex_spark"))
        .or_else(|| data.pointer("/rate_limits_by_limit_id/spark"))
        .or_else(|| {
            data.get("additional_rate_limits")
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().find(|e| {
                        let id = e
                            .get("limit_name")
                            .or_else(|| e.get("metered_feature"))
                            .or_else(|| e.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        id.contains("spark")
                    })
                })
        });
    let mut quotas = Map::new();
    append_codex_windows(&mut quotas, "", normal_rl);
    append_codex_windows(&mut quotas, "review", review_rl);
    append_codex_windows(&mut quotas, "spark", spark_rl);

    let limit_reached = |snap: Option<&Value>| -> bool {
        snap.and_then(|s| s.get("rate_limit").unwrap_or(s).get("limit_reached"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let available_credits = to_finite_f64(
        data.pointer("/rate_limit_reset_credits/available_count"),
        0.0,
    )
    .max(0.0) as i64;
    let plan = data
        .get("plan_type")
        .and_then(Value::as_str)
        .or_else(|| data.pointer("/summary/plan").and_then(Value::as_str))
        .unwrap_or("unknown");
    json!({
        "plan": plan,
        "limitReached": limit_reached(normal_rl),
        "reviewLimitReached": limit_reached(review_rl),
        "sparkLimitReached": limit_reached(spark_rl),
        "resetCredits": { "availableCount": available_credits },
        "quotas": Value::Object(quotas),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. GitHub Copilot (`open-sse/services/usage/github.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn format_github_snapshot(q: Option<&Value>, reset_at: &Value) -> Value {
    let Some(obj) = q.and_then(Value::as_object) else {
        return json!({
            "used": 0,
            "total": 0,
            "unlimited": true,
            "resetAt": reset_at,
        });
    };
    let entitlement = to_finite_f64(obj.get("entitlement"), 0.0);
    let remaining = to_finite_f64(obj.get("remaining"), 0.0);
    let unlimited = obj
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    json!({
        "used": entitlement - remaining,
        "total": entitlement,
        "remaining": remaining,
        "unlimited": unlimited,
        "resetAt": reset_at,
    })
}

async fn fetch_github_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.access_token_str() else {
        return json!({ "message": "No GitHub access token available. Please re-authorize the connection." });
    };
    let url = usage_url_from_registry(
        "github",
        "url",
        "https://api.github.com/copilot_internal/user",
    );
    let api_version = registry::oauth_config("github")
        .and_then(|o| o.get("apiVersion"))
        .and_then(Value::as_str)
        .unwrap_or("2022-11-28");
    let user_agent = registry::oauth_config("github")
        .and_then(|o| o.get("userAgent"))
        .and_then(Value::as_str)
        .unwrap_or("GitHubCopilotChat/0.26.7");

    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("token {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    hdrs.insert("X-GitHub-Api-Version".into(), api_version.into());
    hdrs.insert("User-Agent".into(), user_agent.into());
    hdrs.insert("Editor-Version".into(), "vscode/1.100.0".into());
    hdrs.insert("Editor-Plugin-Version".into(), "copilot-chat/0.26.7".into());

    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Failed to fetch GitHub usage." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Failed to fetch GitHub usage: {e}") }),
        Err(_) => return json!({ "message": "GitHub usage request timed out." }),
    };
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let err = resp.text().await.unwrap_or_default();
        return json!({ "message": format!("GitHub API error ({status}): {}", truncate_str(&err, 160)) });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if let Some(snapshots) = data.get("quota_snapshots").and_then(Value::as_object) {
        let reset_at = parse_reset_time(data.get("quota_reset_date"));
        return json!({
            "plan": data.get("copilot_plan").cloned().unwrap_or(Value::Null),
            "resetDate": data.get("quota_reset_date").cloned().unwrap_or(Value::Null),
            "quotas": {
                "chat": format_github_snapshot(snapshots.get("chat"), &reset_at),
                "completions": format_github_snapshot(snapshots.get("completions"), &reset_at),
                "premium_interactions": format_github_snapshot(snapshots.get("premium_interactions"), &reset_at),
            }
        });
    }
    if data.get("monthly_quotas").is_some() || data.get("limited_user_quotas").is_some() {
        let monthly = data.get("monthly_quotas").and_then(Value::as_object);
        let used = data.get("limited_user_quotas").and_then(Value::as_object);
        let reset_at = parse_reset_time(data.get("limited_user_reset_date"));
        let plan = data
            .get("copilot_plan")
            .or_else(|| data.get("access_type_sku"))
            .cloned()
            .unwrap_or(Value::Null);
        return json!({
            "plan": plan,
            "resetDate": data.get("limited_user_reset_date").cloned().unwrap_or(Value::Null),
            "quotas": {
                "chat": {
                    "used": to_finite_f64(used.and_then(|m| m.get("chat")), 0.0),
                    "total": to_finite_f64(monthly.and_then(|m| m.get("chat")), 0.0),
                    "unlimited": false,
                    "resetAt": reset_at,
                },
                "completions": {
                    "used": to_finite_f64(used.and_then(|m| m.get("completions")), 0.0),
                    "total": to_finite_f64(monthly.and_then(|m| m.get("completions")), 0.0),
                    "unlimited": false,
                    "resetAt": reset_at,
                },
            }
        });
    }
    json!({ "message": "GitHub Copilot connected. Unable to parse quota data." })
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Gemini CLI & Antigravity + Antigravity Weekly (`google.js`, `antigravity-weekly.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn normalize_cloud_code_project_id(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Object(map) => map
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

async fn fetch_gemini_cli_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.access_token_str() else {
        return json!({ "plan": "Free", "message": "Gemini CLI access token not available." });
    };
    let mut project_id = creds
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| normalize_cloud_code_project_id(creds.provider_specific_data.get("projectId")));
    let mut plan = "Free".to_string();

    if project_id.is_none() {
        let lca_url = usage_url_from_registry(
            "gemini-cli",
            "loadCodeAssistUrl",
            "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
        );
        let mut hdrs = IndexMap::new();
        hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        hdrs.insert("Content-Type".into(), "application/json".into());
        let target = apply_relay_url(&lca_url, &mut hdrs, creds);
        if let Ok(client) = state.http.client_for(&target, Some(creds)) {
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client
                    .post(&target)
                    .headers(to_header_map(&hdrs))
                    .json(&json!({ "metadata": cloud_code_client_metadata() }))
                    .send(),
            )
            .await
            {
                if resp.status().is_success() {
                    if let Ok(sub) = resp.json::<Value>().await {
                        project_id =
                            normalize_cloud_code_project_id(sub.get("cloudaicompanionProject"));
                        if let Some(t) = sub.pointer("/currentTier/name").and_then(Value::as_str) {
                            if !t.is_empty() {
                                plan = t.to_string();
                            }
                        }
                    }
                }
            }
        }
    }

    let Some(pid) = project_id else {
        return json!({
            "plan": plan,
            "message": "Gemini CLI project ID not available. Reconnect Gemini CLI, or configure a Google Cloud project with Gemini Code Assist access before checking quota.",
        });
    };

    let quota_url = usage_url_from_registry(
        "gemini-cli",
        "quotaUrl",
        "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota",
    );
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Content-Type".into(), "application/json".into());
    let target = apply_relay_url(&quota_url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "plan": plan, "message": "Gemini CLI HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&target)
            .headers(to_header_map(&hdrs))
            .json(&json!({ "project": pid }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Gemini CLI error: {e}") }),
        Err(_) => return json!({ "message": "Gemini CLI quota request timed out." }),
    };
    if !resp.status().is_success() {
        return json!({ "plan": plan, "message": format!("Gemini CLI quota error ({}).", resp.status().as_u16()) });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let mut quotas = Map::new();
    if let Some(buckets) = data.get("buckets").and_then(Value::as_array) {
        for bucket in buckets {
            let Some(model_id) = bucket.get("modelId").and_then(Value::as_str) else {
                continue;
            };
            if bucket.get("remainingFraction").is_none_or(Value::is_null) {
                continue;
            }
            let frac = to_finite_f64(bucket.get("remainingFraction"), 0.0);
            let total = 1000.0;
            let remaining = (total * frac).round();
            let used = (total - remaining).max(0.0);
            quotas.insert(
                model_id.to_string(),
                json!({
                    "used": used as i64,
                    "total": 1000,
                    "resetAt": parse_reset_time(bucket.get("resetTime")),
                    "remainingPercentage": frac * 100.0,
                    "unlimited": false,
                }),
            );
        }
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

/// Pure parser for Antigravity `retrieveUserQuotaSummary` (`parseWeeklyQuotaSummary` in `antigravity-weekly.js`).
pub(crate) fn parse_antigravity_weekly_quota_summary(data: &Value) -> Map<String, Value> {
    let mut result = Map::new();
    let groups = data
        .get("groups")
        .or_else(|| data.pointer("/quotaSummary/groups"))
        .and_then(Value::as_array);
    let Some(groups) = groups else {
        return result;
    };

    for group in groups {
        let Some(g_obj) = group.as_object() else {
            continue;
        };
        let display_name = g_obj
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or("");
        let display_lower = display_name.to_ascii_lowercase();
        let Some(buckets) = g_obj.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for bucket in buckets {
            let Some(b_obj) = bucket.as_object() else {
                continue;
            };
            let window_type = b_obj
                .get("window")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let bucket_text = format!(
                "{} {}",
                b_obj.get("bucketId").and_then(Value::as_str).unwrap_or(""),
                b_obj
                    .get("displayName")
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
            let disabled = b_obj.get("disabled").and_then(Value::as_bool) == Some(true);
            if disabled && is_weekly {
                continue;
            }
            let remaining_fraction = if disabled {
                0.0
            } else {
                let Some(f) = to_opt_finite_f64(b_obj.get("remainingFraction")) else {
                    continue;
                };
                f
            };

            let target = if display_lower.contains("argon") {
                if is_weekly {
                    Some(("gemini_argon_weekly", "Gemini 4 Argon (Weekly)"))
                } else {
                    Some(("gemini_argon_session", "Gemini 4 Argon (5h)"))
                }
            } else if display_lower.contains("gemini") {
                if is_weekly {
                    Some(("gemini_weekly", "Gemini (Weekly)"))
                } else {
                    Some(("gemini_session", "Gemini (5h)"))
                }
            } else if display_lower.contains("claude") || display_lower.contains("gpt") {
                if is_weekly {
                    Some(("claude_gpt_weekly", "Claude & GPT (Weekly)"))
                } else {
                    Some(("claude_gpt_session", "Claude & GPT (5h)"))
                }
            } else {
                None
            };

            if let Some((key, label)) = target {
                if result.contains_key(key) {
                    continue;
                }
                let total = 1000.0;
                let remaining = (total * remaining_fraction).round();
                let used = (total - remaining).max(0.0);
                result.insert(
                    key.to_string(),
                    json!({
                        "used": used as i64,
                        "total": 1000,
                        "resetAt": parse_reset_time(b_obj.get("resetTime")),
                        "remainingPercentage": remaining_fraction * 100.0,
                        "unlimited": false,
                        "displayName": label,
                    }),
                );
            }
        }
    }
    result
}

async fn fetch_antigravity_weekly_quota(
    state: &AppState,
    token: &str,
    project_id: Option<&str>,
    creds: &Credentials,
) -> Map<String, Value> {
    let cache_key = format!("{token}::{}", project_id.unwrap_or(""));
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Some((cached, exp)) = ANTIGRAVITY_WEEKLY_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&cache_key).cloned())
    {
        if exp > now_ms {
            return cached;
        }
    }

    let url = usage_url_from_registry(
        "antigravity",
        "quotaSummaryApiUrl",
        &format!("{ANTIGRAVITY_IDE_BASE_URL}/v1internal:retrieveUserQuotaSummary"),
    );
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("User-Agent".into(), ANTIGRAVITY_IDE_USER_AGENT.into());
    hdrs.insert("Content-Type".into(), "application/json".into());
    hdrs.insert("X-Client-Name".into(), "antigravity".into());
    hdrs.insert("X-Client-Version".into(), ANTIGRAVITY_IDE_VERSION.into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return Map::new();
    };
    let body = match project_id {
        Some(p) if !p.is_empty() => json!({ "project": p }),
        _ => json!({}),
    };
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&target)
            .headers(to_header_map(&hdrs))
            .json(&body)
            .send(),
    )
    .await
    else {
        return Map::new();
    };
    if !resp.status().is_success() {
        return Map::new();
    }
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    let parsed = parse_antigravity_weekly_quota_summary(&data);
    if !parsed.is_empty() {
        if let Ok(mut g) = ANTIGRAVITY_WEEKLY_CACHE.lock() {
            if g.len() > 256 {
                g.clear();
            }
            g.insert(
                cache_key,
                (
                    parsed.clone(),
                    chrono::Utc::now().timestamp_millis() + ANTIGRAVITY_WEEKLY_TTL_MS,
                ),
            );
        }
    }
    parsed
}

fn reconcile_exhausted_session_row(
    weekly: &mut Map<String, Value>,
    row_key: &str,
    family_models: &[(&String, &Value)],
) {
    if family_models.is_empty() {
        return;
    }
    let Some(row) = weekly.get_mut(row_key).and_then(Value::as_object_mut) else {
        return;
    };
    let row_rem = to_finite_f64(row.get("remainingPercentage"), 0.0);
    if row_rem <= 0.0 {
        return;
    }
    let all_exhausted = family_models
        .iter()
        .all(|(_, q)| to_finite_f64(q.get("remainingPercentage"), 0.0) == 0.0);
    if !all_exhausted {
        return;
    }
    let mut max_reset: Option<String> = None;
    let mut max_ms = i64::MIN;
    for (_, q) in family_models {
        if let Some(rs) = q.get("resetAt").and_then(Value::as_str) {
            if let Some(ms) = crate::util::parse_iso_ms(rs) {
                if ms > max_ms {
                    max_ms = ms;
                    max_reset = Some(rs.to_string());
                }
            }
        }
    }
    if let Some(total) = row.get("total").cloned() {
        row.insert("used".into(), total);
    }
    row.insert("remainingPercentage".into(), json!(0));
    if let Some(mr) = max_reset {
        row.insert("resetAt".into(), json!(mr));
    }
}

async fn fetch_antigravity_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.access_token_str() else {
        return json!({ "message": "Antigravity access token not available." });
    };

    // 1. Subscription info via loadCodeAssist
    let lca_url = usage_url_from_registry(
        "antigravity",
        "loadProjectApiUrl",
        "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist",
    );
    let mut sub_info: Option<Value> = None;
    {
        let mut hdrs = IndexMap::new();
        hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        hdrs.insert("User-Agent".into(), ANTIGRAVITY_IDE_USER_AGENT.into());
        hdrs.insert("Content-Type".into(), "application/json".into());
        let target = apply_relay_url(&lca_url, &mut hdrs, creds);
        if let Ok(client) = state.http.client_for(&target, Some(creds)) {
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client
                    .post(&target)
                    .headers(to_header_map(&hdrs))
                    .json(&json!({ "metadata": cloud_code_client_metadata(), "mode": 1 }))
                    .send(),
            )
            .await
            {
                if resp.status().is_success() {
                    sub_info = resp.json::<Value>().await.ok();
                }
            }
        }
    }

    let project_id = sub_info
        .as_ref()
        .and_then(|s| normalize_cloud_code_project_id(s.get("cloudaicompanionProject")));
    let paid_tier_id = sub_info
        .as_ref()
        .and_then(|s| s.pointer("/paidTier/id"))
        .and_then(Value::as_str);
    let is_free_tier = paid_tier_id.is_none() || paid_tier_id == Some("free-tier");

    // 2. Per-model quota via fetchAvailableModels
    let quota_url = usage_url_from_registry(
        "antigravity",
        "quotaApiUrl",
        &format!("{ANTIGRAVITY_IDE_BASE_URL}/v1internal:fetchAvailableModels"),
    );
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("User-Agent".into(), ANTIGRAVITY_IDE_USER_AGENT.into());
    hdrs.insert("Content-Type".into(), "application/json".into());
    hdrs.insert("X-Client-Name".into(), "antigravity".into());
    hdrs.insert("X-Client-Version".into(), ANTIGRAVITY_IDE_VERSION.into());
    let target = apply_relay_url(&quota_url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Antigravity HTTP client error." });
    };
    let body = match &project_id {
        Some(p) => json!({ "project": p }),
        None => json!({}),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&target)
            .headers(to_header_map(&hdrs))
            .json(&body)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Antigravity error: {e}") }),
        Err(_) => return json!({ "message": "Antigravity quota request timed out." }),
    };

    let status = resp.status().as_u16();
    if status == 403 {
        return json!({
            "message": "Antigravity quota API access forbidden. Chat may still work.",
            "quotas": {},
        });
    }
    if status == 401 {
        return json!({
            "message": "Antigravity quota API authentication expired. Chat may still work.",
            "quotas": {},
        });
    }
    if !resp.status().is_success() {
        return json!({ "message": format!("Antigravity API error: {status}") });
    }

    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let mut quotas = Map::new();
    if !is_free_tier {
        if let Some(models) = data.get("models").and_then(Value::as_object) {
            for (model_key, info) in models {
                let Some(qinfo) = info.get("quotaInfo").and_then(Value::as_object) else {
                    continue;
                };
                if info.get("isInternal").and_then(Value::as_bool) == Some(true)
                    || !ANTIGRAVITY_IMPORTANT_MODELS.contains(&model_key.as_str())
                {
                    continue;
                }
                let frac = to_finite_f64(qinfo.get("remainingFraction"), 0.0);
                let total = 1000.0;
                let remaining = (total * frac).round();
                let used = (total - remaining).max(0.0);
                let display_name = info
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or(model_key);
                quotas.insert(
                    model_key.clone(),
                    json!({
                        "used": used as i64,
                        "total": 1000,
                        "resetAt": parse_reset_time(qinfo.get("resetTime")),
                        "remainingPercentage": frac * 100.0,
                        "unlimited": false,
                        "displayName": display_name,
                    }),
                );
            }
        }
    }

    // 3. Best-effort weekly quota overlay
    let mut weekly =
        fetch_antigravity_weekly_quota(state, token, project_id.as_deref(), creds).await;
    if !weekly.is_empty() {
        let argon_models: Vec<(&String, &Value)> = quotas
            .iter()
            .filter(|(k, _)| k.starts_with("gemini-") && k.contains("argon"))
            .collect();
        let gemini_models: Vec<(&String, &Value)> = quotas
            .iter()
            .filter(|(k, _)| {
                k.starts_with("gemini-") && !k.contains("image") && !k.contains("argon")
            })
            .collect();
        let claude_models: Vec<(&String, &Value)> = quotas
            .iter()
            .filter(|(k, _)| k.starts_with("claude-"))
            .collect();
        reconcile_exhausted_session_row(&mut weekly, "gemini_argon_session", &argon_models);
        reconcile_exhausted_session_row(&mut weekly, "gemini_session", &gemini_models);
        reconcile_exhausted_session_row(&mut weekly, "claude_gpt_session", &claude_models);
        for (k, v) in weekly {
            quotas.insert(k, v);
        }
    }

    let plan = sub_info
        .as_ref()
        .and_then(|s| s.pointer("/currentTier/name"))
        .and_then(Value::as_str)
        .unwrap_or("Unknown");
    json!({
        "plan": plan,
        "quotas": Value::Object(quotas),
        "subscriptionInfo": sub_info.unwrap_or(Value::Null),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Google AI Plan (`open-sse/services/usage/google-ai-plan.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) fn parse_google_ai_plan_rows(
    model_id: &str,
    model_name: &str,
    body: &Value,
) -> Vec<(String, Value)> {
    let Some(items) = body.get("quotaItems").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let remaining = to_finite_f64(obj.get("remainingPercentage"), 0.0).clamp(0.0, 100.0);
            let qtype = obj
                .get("type")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let named = !qtype.is_empty() && qtype != "tokens";
            let key = if named {
                format!("{model_id}:{qtype}")
            } else {
                model_id.to_string()
            };
            let name = if named {
                format!("{model_name} ({qtype})")
            } else {
                model_name.to_string()
            };
            Some((
                key,
                json!({
                    "name": name,
                    "used": 100.0 - remaining,
                    "total": 100,
                    "remaining": remaining,
                    "remainingPercentage": remaining,
                    "resetAt": parse_reset_time(obj.get("resetTime")),
                    "unlimited": false,
                }),
            ))
        })
        .collect()
}

async fn fetch_google_ai_plan_usage(state: &AppState, creds: &Credentials) -> Value {
    const PLAN: &str = "Google AI Ultra";
    let Some(token) = creds.access_token_str() else {
        return json!({ "plan": PLAN, "message": "Google AI Ultra access token not available." });
    };
    let quota_base = usage_url_from_registry(
        "google-ai-plan",
        "quotaBaseUrl",
        "https://generativelanguage.googleapis.com/v1alpha/models",
    );
    let alias = registry::provider_alias("google-ai-plan");
    let models = registry::models::models_for_provider(&alias);
    if models.is_empty() {
        return json!({ "plan": PLAN, "message": "Google AI Ultra quota endpoint is not configured." });
    }

    let futs = models.iter().map(|model| {
        let url = format!(
            "{}/{}:getUsagePerUserQuota",
            quota_base.trim_end_matches('/'),
            js_encode_uri_component(&model.id)
        );
        let model_id = model.id.clone();
        let model_name = model.name.clone().unwrap_or_else(|| model.id.clone());
        let tok = token.to_string();
        let c = creds.clone();
        let http = state.http.clone();
        async move {
            let mut hdrs = IndexMap::new();
            hdrs.insert("Accept".into(), "application/json".into());
            hdrs.insert("Authorization".into(), format!("Bearer {tok}"));
            hdrs.insert("User-Agent".into(), GOOGLE_AI_PLAN_USER_AGENT.into());
            let target = apply_relay_url(&url, &mut hdrs, &c);
            let Ok(client) = http.client_for(&target, Some(&c)) else {
                return (0u16, Vec::new());
            };
            let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client.get(&target).headers(to_header_map(&hdrs)).send(),
            )
            .await
            else {
                return (0u16, Vec::new());
            };
            if !resp.status().is_success() {
                return (resp.status().as_u16(), Vec::new());
            }
            let body = resp.json::<Value>().await.unwrap_or(Value::Null);
            (
                0u16,
                parse_google_ai_plan_rows(&model_id, &model_name, &body),
            )
        }
    });

    let results = join_all(futs).await;
    let mut quotas = Map::new();
    for (_, rows) in &results {
        for (k, v) in rows {
            quotas.insert(k.clone(), v.clone());
        }
    }
    if !quotas.is_empty() {
        return json!({ "plan": PLAN, "quotas": Value::Object(quotas) });
    }
    if results.iter().any(|(s, _)| *s == 401) {
        return json!({ "plan": PLAN, "message": "Google AI Ultra authentication failed. Reconnect the account." });
    }
    if let Some((status, _)) = results.iter().find(|(s, _)| *s != 0) {
        if *status == 403 {
            return json!({ "plan": PLAN, "message": "This Google account doesn't have an eligible Google AI Ultra plan." });
        }
        return json!({ "plan": PLAN, "message": format!("Google AI Ultra quota error ({status}).") });
    }
    json!({ "plan": PLAN, "message": "Google AI Ultra returned no quota data." })
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. Kiro (`open-sse/services/usage/kiro.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) fn parse_kiro_quota_data(data: &Value) -> Value {
    let mut quotas = Map::new();
    let reset_at = parse_reset_time(data.get("nextDateReset").or_else(|| data.get("resetDate")));
    if let Some(list) = data.get("usageBreakdownList").and_then(Value::as_array) {
        for breakdown in list {
            let resource = breakdown
                .get("resourceType")
                .and_then(Value::as_str)
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".to_string());
            let used = to_finite_f64(breakdown.get("currentUsageWithPrecision"), 0.0);
            let total = to_finite_f64(breakdown.get("usageLimitWithPrecision"), 0.0);
            quotas.insert(
                resource.clone(),
                json!({
                    "used": used,
                    "total": total,
                    "remaining": total - used,
                    "resetAt": reset_at,
                    "unlimited": false,
                }),
            );
            if let Some(ft) = breakdown.get("freeTrialInfo").and_then(Value::as_object) {
                let ft_used = to_finite_f64(ft.get("currentUsageWithPrecision"), 0.0);
                let ft_total = to_finite_f64(ft.get("usageLimitWithPrecision"), 0.0);
                let ft_reset = parse_reset_time(ft.get("freeTrialExpiry"));
                quotas.insert(
                    format!("{resource}_freetrial"),
                    json!({
                        "used": ft_used,
                        "total": ft_total,
                        "remaining": ft_total - ft_used,
                        "resetAt": if ft_reset.is_null() { reset_at.clone() } else { ft_reset },
                        "unlimited": false,
                    }),
                );
            }
        }
    }
    let plan = data
        .pointer("/subscriptionInfo/subscriptionTitle")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Kiro");
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

async fn fetch_kiro_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Kiro access token not available.", "quotas": {} });
    };
    let auth_method = creds.psd_str("authMethod").unwrap_or("builder-id");
    let is_api_key = auth_method == "api_key";
    let is_ext_idp = auth_method == "external_idp";
    let identity = build_kiro_identity_headers(creds, "runtime");

    let default_arn = if matches!(auth_method, "google" | "github") {
        KIRO_DEFAULT_SOCIAL_PROFILE_ARN
    } else {
        KIRO_DEFAULT_BUILDER_PROFILE_ARN
    };
    let profile_arn = if is_api_key {
        creds.psd_str("profileArn").unwrap_or("")
    } else {
        creds
            .psd_str("profileArn")
            .filter(|s| !s.is_empty())
            .unwrap_or(default_arn)
    };

    let cw_host = usage_url_from_registry(
        "kiro",
        "cwHost",
        "https://codewhisperer.us-east-1.amazonaws.com",
    );
    let q_host = usage_url_from_registry("kiro", "qHost", "https://q.us-east-1.amazonaws.com");
    let limits_path = usage_url_from_registry("kiro", "limitsPath", "/getUsageLimits");

    let build_base_headers = || {
        let mut h = identity.clone();
        h.insert("Authorization".into(), format!("Bearer {token}"));
        h.insert("Accept".into(), "application/json".into());
        if is_api_key {
            h.insert("tokentype".into(), "API_KEY".into());
        } else if is_ext_idp {
            h.insert("TokenType".into(), "EXTERNAL_IDP".into());
        }
        h
    };

    // 3-endpoint fallback matching `open-sse/services/usage/kiro.js`
    let mut q_params = vec![("origin", "AI_EDITOR")];
    if !profile_arn.is_empty() {
        q_params.push(("profileArn", profile_arn));
    }
    q_params.push(("resourceType", "AGENTIC_REQUEST"));
    let q_qs = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(q_params)
        .finish();

    let mut post_body = Map::new();
    post_body.insert("origin".into(), json!("AI_EDITOR"));
    if !profile_arn.is_empty() {
        post_body.insert("profileArn".into(), json!(profile_arn));
    }
    post_body.insert("resourceType".into(), json!("AGENTIC_REQUEST"));

    let attempts: Vec<(&str, &str, String, Option<Value>)> = vec![
        (
            "codewhisperer-get",
            "GET",
            format!("{cw_host}{limits_path}?isEmailRequired=true&origin=AI_EDITOR&resourceType=AGENTIC_REQUEST"),
            None,
        ),
        (
            "codewhisperer-post",
            "POST",
            cw_host.clone(),
            Some(Value::Object(post_body)),
        ),
        ("q-get", "GET", format!("{q_host}{limits_path}?{q_qs}"), None),
    ];

    let mut saw_auth_error = false;
    let mut errors: Vec<String> = Vec::new();
    for (name, method, url, body_opt) in attempts {
        let mut hdrs = build_base_headers();
        if method == "POST" {
            hdrs.insert("Content-Type".into(), "application/x-amz-json-1.0".into());
            hdrs.insert(
                "x-amz-target".into(),
                "AmazonCodeWhispererService.GetUsageLimits".into(),
            );
        }
        let target = apply_relay_url(&url, &mut hdrs, creds);
        let client = match state.http.client_for(&target, Some(creds)) {
            Ok(c) => c,
            Err(e) => {
                errors.push(format!("{name}:{e}"));
                continue;
            }
        };
        let req = if let Some(b) = body_opt {
            client.post(&target).headers(to_header_map(&hdrs)).json(&b)
        } else {
            client.get(&target).headers(to_header_map(&hdrs))
        };
        match tokio::time::timeout(Duration::from_secs(12), req.send()).await {
            Ok(Ok(resp)) => {
                if !resp.status().is_success() {
                    let st = resp.status().as_u16();
                    if st == 401 || st == 403 {
                        saw_auth_error = true;
                    }
                    let txt = resp.text().await.unwrap_or_default();
                    let suffix = if txt.is_empty() {
                        String::new()
                    } else {
                        format!(":{}", truncate_str(&txt, 160))
                    };
                    errors.push(format!("{name}:{st}{suffix}"));
                    continue;
                }
                if let Ok(data) = resp.json::<Value>().await {
                    return parse_kiro_quota_data(&data);
                }
            }
            Ok(Err(e)) => errors.push(format!("{name}:{e}")),
            Err(_) => errors.push(format!("{name}:timeout")),
        }
    }

    if saw_auth_error && auth_method == "idc" {
        return json!({
            "message": "Kiro quota API is unavailable for the current AWS IAM Identity Center session. Chat may still work. If this persists after renewing your session, reconnect Kiro.",
            "quotas": {},
        });
    }
    if saw_auth_error && matches!(auth_method, "google" | "github") {
        return json!({
            "message": "Kiro quota API authentication expired. Chat may still work.",
            "quotas": {},
        });
    }
    if saw_auth_error {
        return json!({
            "message": "Kiro quota API rejected the current token. Chat may still work.",
            "quotas": {},
        });
    }
    let msg = errors
        .last()
        .map(|e| format!("Unable to fetch Kiro usage right now. ({e})"))
        .unwrap_or_else(|| "Unable to fetch Kiro usage right now.".to_string());
    json!({ "message": msg, "quotas": {} })
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. Qoder & Qoder CN (`misc.js::getQoderUsage`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_qoder_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let resolved = resolve_qoder_credentials(&state.http, provider, creds)
        .await
        .unwrap_or_else(|_| creds.clone());
    let Some(token) = resolved.access_token_str().or_else(|| creds.token()) else {
        return json!({ "message": "Qoder usage unavailable: no access token" });
    };
    let default_url = if provider == "qoder-cn" {
        "https://openapi.qoder.com.cn/api/v2/quota/usage"
    } else {
        "https://openapi.qoder.sh/api/v2/quota/usage"
    };
    let url = usage_url_from_registry(provider, "url", default_url);
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Qoder connected. Unable to fetch usage." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json!({ "message": format!("Qoder connected. Unable to fetch usage: {e}") })
        }
        Err(_) => return json!({ "message": "Qoder connected. Usage request timed out." }),
    };
    if !resp.status().is_success() {
        return json!({
            "message": format!("Qoder connected. Usage fetch returned {}.", resp.status().as_u16())
        });
    }
    let Ok(body) = resp.json::<Value>().await else {
        return json!({ "message": "Qoder connected. Usage response was not JSON." });
    };
    const NO_RESET_SENTINEL_MS: i64 = 253_402_214_400_000;
    let expires_at_ms = to_opt_finite_f64(body.get("expiresAt"))
        .filter(|&v| v > 0.0)
        .map(|v| v as i64);
    let never_expires = expires_at_ms == Some(NO_RESET_SENTINEL_MS);
    let reset_at = if let Some(ms) = expires_at_ms.filter(|_| !never_expires) {
        Utc.timestamp_millis_opt(ms)
            .single()
            .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let user_q = body.get("userQuota");
    let org_q = body.get("orgResourcePackage");
    let mut quotas = Map::new();
    quotas.insert(
        "user".into(),
        json!({
            "total": to_finite_f64(user_q.and_then(|v| v.get("total")), 0.0),
            "used": to_finite_f64(user_q.and_then(|v| v.get("used")), 0.0),
            "remaining": to_finite_f64(user_q.and_then(|v| v.get("remaining")), 0.0),
            "unit": user_q.and_then(|v| v.get("unit")).and_then(Value::as_str).unwrap_or("credits"),
            "resetAt": reset_at,
            "neverExpires": never_expires,
        }),
    );
    quotas.insert(
        "organization".into(),
        json!({
            "total": to_finite_f64(org_q.and_then(|v| v.get("total")), 0.0),
            "used": to_finite_f64(org_q.and_then(|v| v.get("used")), 0.0),
            "remaining": to_finite_f64(org_q.and_then(|v| v.get("remaining")), 0.0),
            "unit": org_q.and_then(|v| v.get("unit")).and_then(Value::as_str).unwrap_or("credits"),
            "resetAt": reset_at,
            "neverExpires": never_expires,
        }),
    );
    let addon_q = body.get("addOnQuota");
    let addon_total = to_finite_f64(addon_q.and_then(|v| v.get("total")), 0.0);
    if addon_total > 0.0 {
        quotas.insert(
            "addOn".into(),
            json!({
                "total": addon_total,
                "used": to_finite_f64(addon_q.and_then(|v| v.get("used")), 0.0),
                "remaining": to_finite_f64(addon_q.and_then(|v| v.get("remaining")), 0.0),
                "unit": addon_q.and_then(|v| v.get("unit")).and_then(Value::as_str).unwrap_or("credits"),
                "resetAt": Value::Null,
                "neverExpires": false,
                "detailUrl": addon_q.and_then(|v| v.get("detailUrl")).cloned().unwrap_or(Value::Null),
            }),
        );
    }
    json!({
        "quotas": Value::Object(quotas),
        "totalUsagePercentage": to_finite_f64(body.get("totalUsagePercentage"), 0.0),
        "isQuotaExceeded": body.get("isQuotaExceeded").and_then(Value::as_bool).unwrap_or(false),
        "expiresAt": expires_at_ms,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. Ollama Cloud (`misc.js::getOllamaUsage`)
// ─────────────────────────────────────────────────────────────────────────────

fn days_in_month(year: i32, month: u32) -> u32 {
    let (ny, nm) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    chrono::NaiveDate::from_ymd_opt(ny, nm, 1)
        .and_then(|d| d.pred_opt())
        .map(|d| d.day())
        .unwrap_or(28)
}

fn add_utc_months(anchor: DateTime<Utc>, months: i32) -> Option<DateTime<Utc>> {
    let total = (anchor.month0() as i32) + months;
    let year = anchor.year() + total.div_euclid(12);
    let month = (total.rem_euclid(12) as u32) + 1;
    let day = anchor.day().min(days_in_month(year, month));
    let date = chrono::NaiveDate::from_ymd_opt(year, month, day)?;
    let time = chrono::NaiveTime::from_hms_opt(anchor.hour(), anchor.minute(), anchor.second())?;
    Some(date.and_time(time).and_utc())
}

fn next_monthly_reset_from_signup(created_at: &str, now: DateTime<Utc>) -> Value {
    let Ok(anchor) = DateTime::parse_from_rfc3339(created_at.trim()) else {
        return Value::Null;
    };
    let anchor_utc = anchor.with_timezone(&Utc);
    let elapsed =
        (now.year() - anchor_utc.year()) * 12 + (now.month0() as i32 - anchor_utc.month0() as i32);
    let start = elapsed.max(0);
    for m in start..=(elapsed + 1) {
        if let Some(cand) = add_utc_months(anchor_utc, m) {
            if cand > now {
                return json!(cand.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
            }
        }
    }
    Value::Null
}

async fn fetch_ollama_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds.api_key_str().or_else(|| creds.token()) else {
        return json!({ "message": "Ollama Cloud API key not available." });
    };
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url("https://ollama.com/api/usage", &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Ollama Cloud HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Ollama Cloud error: {e}") }),
        Err(_) => return json!({ "message": "Ollama Cloud usage request timed out." }),
    };
    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return json!({ "message": "Ollama Cloud API key invalid or expired." });
    }
    if !resp.status().is_success() {
        return json!({ "message": format!("Ollama Cloud usage API error ({status}).") });
    }
    let Ok(data) = resp.json::<Value>().await else {
        return json!({ "message": "Ollama Cloud usage response was not JSON." });
    };

    // Best-effort /api/me for plan + CreatedAt
    let mut me: Option<Value> = None;
    {
        let mut me_hdrs = IndexMap::new();
        me_hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
        me_hdrs.insert("Accept".into(), "application/json".into());
        let me_target = apply_relay_url("https://ollama.com/api/me", &mut me_hdrs, creds);
        if let Ok(me_client) = state.http.client_for(&me_target, Some(creds)) {
            if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(8),
                me_client
                    .post(&me_target)
                    .headers(to_header_map(&me_hdrs))
                    .body(Vec::<u8>::new())
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    me = r.json::<Value>().await.ok();
                }
            }
        }
    }

    let plan_raw = me
        .as_ref()
        .and_then(|m| m.get("Plan"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = if plan_raw.is_empty() {
        "Ollama Cloud".to_string()
    } else {
        capitalize_first(plan_raw)
    };
    let monthly_reset = if plan_raw.eq_ignore_ascii_case("free") {
        me.as_ref()
            .and_then(|m| m.get("CreatedAt"))
            .and_then(Value::as_str)
            .map(|c| next_monthly_reset_from_signup(c, Utc::now()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    let mut quotas = Map::new();
    if let Some(limits) = data.get("limits").and_then(Value::as_object) {
        for (key, label) in [
            ("session", "Session (5h)"),
            ("weekly", "Weekly (7d)"),
            ("monthly", "Monthly"),
        ] {
            if let Some(ratio) = to_opt_finite_f64(limits.get(key).and_then(|v| v.get("usage"))) {
                let clamped = ratio.clamp(0.0, 1.0);
                let used_pct = (clamped * 100.0).round() as i64;
                quotas.insert(
                    label.into(),
                    json!({
                        "used": used_pct,
                        "total": 100,
                        "remainingPercentage": 100 - used_pct,
                        "resetAt": if key == "monthly" { monthly_reset.clone() } else { Value::Null },
                        "unlimited": false,
                    }),
                );
            }
        }
    }

    // Modern /api/balance fallback
    if quotas.is_empty() {
        let mut bal_hdrs = IndexMap::new();
        bal_hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
        bal_hdrs.insert("Accept".into(), "application/json".into());
        let bal_target = apply_relay_url("https://ollama.com/api/balance", &mut bal_hdrs, creds);
        if let Ok(bclient) = state.http.client_for(&bal_target, Some(creds)) {
            if let Ok(Ok(br)) = tokio::time::timeout(
                Duration::from_secs(10),
                bclient
                    .get(&bal_target)
                    .headers(to_header_map(&bal_hdrs))
                    .send(),
            )
            .await
            {
                if br.status().is_success() {
                    if let Ok(bdata) = br.json::<Value>().await {
                        if let Some(inc) = bdata.get("included").and_then(Value::as_object) {
                            if let Some(sess) = inc.get("session").and_then(Value::as_object) {
                                let rem_pct = to_finite_f64(sess.get("remaining_percent"), 100.0)
                                    .clamp(0.0, 100.0);
                                quotas.insert(
                                    "Session (5h)".into(),
                                    json!({
                                        "used": round2(100.0 - rem_pct),
                                        "total": 100,
                                        "remainingPercentage": rem_pct,
                                        "resetAt": sess.get("resets_at").cloned().unwrap_or(Value::Null),
                                        "unlimited": false,
                                    }),
                                );
                            }
                            if let Some(wk) = inc.get("weekly").and_then(Value::as_object) {
                                let rem_pct = to_finite_f64(wk.get("remaining_percent"), 100.0)
                                    .clamp(0.0, 100.0);
                                quotas.insert(
                                    "Weekly (7d)".into(),
                                    json!({
                                        "used": round2(100.0 - rem_pct),
                                        "total": 100,
                                        "remainingPercentage": rem_pct,
                                        "resetAt": wk.get("resets_at").cloned().unwrap_or(Value::Null),
                                        "unlimited": false,
                                    }),
                                );
                            }
                            if inc.contains_key("allowance_usd") && inc.contains_key("balance_usd")
                            {
                                let allowance = to_finite_f64(inc.get("allowance_usd"), 0.0);
                                let balance = to_finite_f64(inc.get("balance_usd"), 0.0);
                                let used = round2((allowance - balance).max(0.0));
                                let rem_pct = if allowance > 0.0 {
                                    round2((balance / allowance) * 100.0)
                                } else {
                                    0.0
                                };
                                quotas.insert(
                                    "Allowance ($)".into(),
                                    json!({
                                        "used": used,
                                        "total": allowance,
                                        "remainingPercentage": rem_pct,
                                        "resetAt": inc.get("period").and_then(|p| p.get("until")).cloned().unwrap_or(Value::Null),
                                        "unlimited": false,
                                        "unit": "USD",
                                    }),
                                );
                            }
                        }
                        let purchased = to_finite_f64(bdata.pointer("/purchased/balance_usd"), 0.0);
                        if purchased > 0.0 {
                            quotas.insert(
                                "Purchased Credits".into(),
                                json!({
                                    "used": 0,
                                    "total": purchased,
                                    "remainingPercentage": 100,
                                    "isCreditBalance": true,
                                    "currency": "$",
                                }),
                            );
                        }
                    }
                }
            }
        }
    }

    if quotas.is_empty() {
        return json!({
            "plan": plan,
            "message": "Ollama Cloud did not report quota data for this connection.",
            "quotas": {},
        });
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 9. GLM / GLMT / GLM-CN (`open-sse/services/usage/glm.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) fn parse_glm_quota_response(json_val: &Value) -> Value {
    let data = json_val.get("data").and_then(Value::as_object);
    let limits = data
        .and_then(|d| d.get("limits"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut quotas = Map::new();
    for limit in limits {
        let ltype = limit.get("type").and_then(Value::as_str).unwrap_or("");
        if ltype != "TOKENS_LIMIT" && ltype != "CREDIT_LIMIT" {
            continue;
        }
        let used_pct = to_finite_f64(limit.get("percentage"), 0.0);
        let reset_ms = to_finite_f64(limit.get("nextResetTime"), 0.0) as i64;
        let remaining = (100.0 - used_pct).max(0.0);
        let unit = limit.get("unit").and_then(Value::as_i64).unwrap_or(0);
        let number = limit.get("number").and_then(Value::as_i64).unwrap_or(0);
        let key = if unit == 3 {
            format!("Session ({number}h)")
        } else if unit == 6 {
            "Weekly (7d)".to_string()
        } else if ltype == "TOKENS_LIMIT" {
            "Tokens".to_string()
        } else {
            format!("Limit ({number})")
        };
        let reset_at = if reset_ms > 0 {
            Utc.timestamp_millis_opt(reset_ms)
                .single()
                .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                .unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        quotas.insert(
            key,
            json!({
                "used": used_pct,
                "total": 100,
                "remaining": remaining,
                "remainingPercentage": remaining,
                "resetAt": reset_at,
                "unlimited": false,
            }),
        );
    }
    let level_raw = data
        .and_then(|d| d.get("level"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = if level_raw.is_empty() {
        "Unknown".to_string()
    } else {
        capitalize_first(level_raw)
    };
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

async fn fetch_glm_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let Some(token) = creds.api_key_str().or_else(|| creds.access_token_str()) else {
        return json!({ "message": "GLM API key not available." });
    };
    let is_cn = provider == "glm-cn";
    let reg_id = if is_cn { "glm-cn" } else { "glm" };
    let default_url = if is_cn {
        "https://open.bigmodel.cn/api/monitor/usage/quota/limit"
    } else {
        "https://api.z.ai/api/monitor/usage/quota/limit"
    };
    let url = usage_url_from_registry(reg_id, "url", default_url);
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "GLM HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("GLM error: {e}") }),
        Err(_) => return json!({ "message": "GLM usage request timed out." }),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        if st == 401 {
            return json!({ "message": "GLM API key invalid or expired." });
        }
        return json!({ "message": format!("GLM quota API error ({st}).") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    parse_glm_quota_response(&data)
}

// ─────────────────────────────────────────────────────────────────────────────
// 10. MiniMax & MiniMax CN (`open-sse/services/usage/minimax.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn format_minimax_quota_name(model: &Value) -> String {
    let raw = model
        .get("model_name")
        .or_else(|| model.get("modelName"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if raw.is_empty() {
        return "MiniMax".to_string();
    }
    if raw == "MiniMax-M*" || raw == "general" {
        return "M-series".to_string();
    }
    let titled = title_case_words(raw);
    titled
        .split(' ')
        .map(|w| match w {
            "To" => "to",
            "Tts" => "TTS",
            "Hd" => "HD",
            other => other,
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn minimax_reset_at(
    model: &Value,
    captured_ms: i64,
    rem_snake: &str,
    rem_camel: &str,
    end_snake: &str,
    end_camel: &str,
) -> Value {
    let rem_ms = to_finite_f64(model.get(rem_snake).or_else(|| model.get(rem_camel)), 0.0) as i64;
    if rem_ms > 0 {
        return Utc
            .timestamp_millis_opt(captured_ms + rem_ms)
            .single()
            .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
            .unwrap_or(Value::Null);
    }
    parse_reset_time(model.get(end_snake).or_else(|| model.get(end_camel)))
}

#[allow(clippy::too_many_arguments)] // matches reference `addMiniMaxQuota` signature
fn add_minimax_quota_row(
    quotas: &mut Map<String, Value>,
    key: String,
    model: &Value,
    total_snake: &str,
    total_camel: &str,
    count_snake: &str,
    count_camel: &str,
    pct_snake: &str,
    pct_camel: &str,
    reset_at: Value,
    count_means_remaining: bool,
) {
    let total = to_finite_f64(
        model.get(total_snake).or_else(|| model.get(total_camel)),
        0.0,
    )
    .max(0.0);
    let provided_pct = to_opt_finite_f64(model.get(pct_snake).or_else(|| model.get(pct_camel)))
        .map(|p| p.clamp(0.0, 100.0));
    if total <= 0.0 && provided_pct.is_none() {
        return;
    }
    let count = to_finite_f64(
        model.get(count_snake).or_else(|| model.get(count_camel)),
        0.0,
    )
    .max(0.0);
    let (eff_total, eff_count) = if total <= 0.0 {
        let pct = provided_pct.unwrap_or(0.0);
        let c = if count_means_remaining {
            (100.0 * (pct / 100.0)).round()
        } else {
            (100.0 * (1.0 - pct / 100.0)).round()
        };
        (100.0, c)
    } else {
        (total, count)
    };
    let used = if count_means_remaining {
        (eff_total - eff_count).max(0.0)
    } else {
        eff_count.clamp(0.0, eff_total)
    };
    let remaining = (eff_total - used).max(0.0);
    let rem_pct = provided_pct.unwrap_or_else(|| {
        if eff_total > 0.0 {
            ((remaining / eff_total) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        }
    });
    quotas.insert(
        key,
        json!({
            "used": used,
            "total": eff_total,
            "remaining": remaining,
            "remainingPercentage": rem_pct,
            "resetAt": reset_at,
            "unlimited": false,
        }),
    );
}

async fn fetch_minimax_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let Some(api_key) = creds.api_key_str().or_else(|| creds.token()) else {
        return json!({ "message": "MiniMax API key not available." });
    };
    let urls: Vec<String> = registry::transport(provider)
        .and_then(|t| t.extra.get("usage"))
        .and_then(|u| u.get("urls"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| {
            if provider == "minimax-cn" {
                vec![
                    "https://www.minimaxi.com/v1/api/openplatform/coding_plan/remains".into(),
                    "https://api.minimaxi.com/v1/api/openplatform/coding_plan/remains".into(),
                ]
            } else {
                vec![
                    "https://www.minimax.io/v1/token_plan/remains".into(),
                    "https://api.minimax.io/v1/api/openplatform/coding_plan/remains".into(),
                ]
            }
        });

    let mut last_err = String::new();
    for (idx, usage_url) in urls.iter().enumerate() {
        let can_fallback = idx + 1 < urls.len();
        let mut hdrs = IndexMap::new();
        hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
        hdrs.insert("Accept".into(), "application/json".into());
        hdrs.insert("Content-Type".into(), "application/json".into());
        let target = apply_relay_url(usage_url, &mut hdrs, creds);
        let client = match state.http.client_for(&target, Some(creds)) {
            Ok(c) => c,
            Err(e) => {
                last_err = e;
                if !can_fallback {
                    break;
                }
                continue;
            }
        };
        let resp = match tokio::time::timeout(
            Duration::from_secs(12),
            client.get(&target).headers(to_header_map(&hdrs)).send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                last_err = e.to_string();
                if !can_fallback {
                    break;
                }
                continue;
            }
            Err(_) => {
                last_err = "request timed out".to_string();
                if !can_fallback {
                    break;
                }
                continue;
            }
        };
        let status = resp.status().as_u16();
        let raw_text = resp.text().await.unwrap_or_default();
        let payload: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| json!({}));
        let base_resp = payload.get("base_resp").or_else(|| payload.get("baseResp"));
        let api_code = to_finite_f64(
            base_resp.and_then(|b| b.get("status_code").or_else(|| b.get("statusCode"))),
            0.0,
        ) as i64;
        let api_msg = base_resp
            .and_then(|b| b.get("status_msg").or_else(|| b.get("statusMsg")))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let combined_lower = format!("{api_msg} {raw_text}").to_ascii_lowercase();
        let auth_like = [
            "token plan",
            "coding plan",
            "invalid api key",
            "invalid key",
            "unauthorized",
            "inactive",
        ]
        .iter()
        .any(|p| combined_lower.contains(p));
        if status == 401 || status == 403 || api_code == 1004 || auth_like {
            return json!({ "message": "MiniMax API key invalid or inactive. Use an active Token/Coding Plan key." });
        }
        if !(200..300).contains(&status) {
            last_err = format!("MiniMax usage endpoint error ({status})");
            if matches!(status, 404 | 405) || status >= 500 && can_fallback {
                continue;
            }
            return json!({ "message": format!("MiniMax connected. {last_err}") });
        }
        if api_code != 0 {
            let detail = if api_msg.is_empty() {
                "Upstream quota API error"
            } else {
                api_msg
            };
            return json!({ "message": format!("MiniMax connected. {detail}") });
        }
        let all_models = payload
            .get("model_remains")
            .or_else(|| payload.get("modelRemains"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let has_quota = |m: &&Value| -> bool {
            to_finite_f64(
                m.get("current_interval_total_count")
                    .or_else(|| m.get("currentIntervalTotalCount")),
                0.0,
            ) > 0.0
                || to_finite_f64(
                    m.get("current_weekly_total_count")
                        .or_else(|| m.get("currentWeeklyTotalCount")),
                    0.0,
                ) > 0.0
                || to_opt_finite_f64(
                    m.get("current_interval_remaining_percent")
                        .or_else(|| m.get("currentIntervalRemainingPercent")),
                )
                .is_some()
                || to_opt_finite_f64(
                    m.get("current_weekly_remaining_percent")
                        .or_else(|| m.get("currentWeeklyRemainingPercent")),
                )
                .is_some()
        };
        let quota_models: Vec<&Value> = all_models.iter().filter(has_quota).collect();
        if quota_models.is_empty() {
            return json!({ "message": "MiniMax connected. No quota data was returned." });
        }
        let captured_ms = chrono::Utc::now().timestamp_millis();
        let count_means_remaining = usage_url.contains("/coding_plan/remains");
        let mut quotas = Map::new();
        for model in quota_models {
            let display = format_minimax_quota_name(model);
            let sess_reset = minimax_reset_at(
                model,
                captured_ms,
                "remains_time",
                "remainsTime",
                "end_time",
                "endTime",
            );
            add_minimax_quota_row(
                &mut quotas,
                format!("{display} (5h)"),
                model,
                "current_interval_total_count",
                "currentIntervalTotalCount",
                "current_interval_usage_count",
                "currentIntervalUsageCount",
                "current_interval_remaining_percent",
                "currentIntervalRemainingPercent",
                sess_reset,
                count_means_remaining,
            );
            let wk_reset = minimax_reset_at(
                model,
                captured_ms,
                "weekly_remains_time",
                "weeklyRemainsTime",
                "weekly_end_time",
                "weeklyEndTime",
            );
            add_minimax_quota_row(
                &mut quotas,
                format!("{display} (7d)"),
                model,
                "current_weekly_total_count",
                "currentWeeklyTotalCount",
                "current_weekly_usage_count",
                "currentWeeklyUsageCount",
                "current_weekly_remaining_percent",
                "currentWeeklyRemainingPercent",
                wk_reset,
                count_means_remaining,
            );
        }
        if quotas.is_empty() {
            return json!({ "message": "MiniMax connected. Unable to extract quota usage." });
        }
        return json!({ "quotas": Value::Object(quotas) });
    }
    let msg = if last_err.is_empty() {
        "MiniMax connected. Unable to fetch usage.".to_string()
    } else {
        format!("MiniMax connected. Unable to fetch usage: {last_err}")
    };
    json!({ "message": msg })
}

// ─────────────────────────────────────────────────────────────────────────────
// 11. MiniMax Code / MiniMax Code Global (`open-sse/services/minimaxCodeUsage.js`)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy)]
struct MiniMaxCodeSite {
    agent: &'static str,
    platform: &'static str,
    lang: &'static str,
}

fn minimax_code_site(provider: &str) -> Option<MiniMaxCodeSite> {
    match provider {
        "minimax-code" => Some(MiniMaxCodeSite {
            agent: "https://agent.minimaxi.com",
            platform: "https://www.minimaxi.com",
            lang: "zh",
        }),
        "minimax-code-global" => Some(MiniMaxCodeSite {
            agent: "https://agent.minimax.io",
            platform: "https://platform.minimax.io",
            lang: "en",
        }),
        _ => None,
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MiniMaxSignedReq {
    pub url: String,
    pub headers: IndexMap<String, String>,
    pub body_json: Option<String>,
}

/// Build an MD5-signed MiniMax Code account API request (`signedAccountRequest` in `minimaxCodeUsage.js`).
pub(crate) fn build_minimax_signed_request(
    agent_and_lang: (&str, &str),
    path: &str,
    access: &str,
    user_id: Option<&str>,
    body: Option<&Value>,
    now_ms: i64,
    tz_offset_sec: i64,
) -> MiniMaxSignedReq {
    let (agent_base, lang) = agent_and_lang;
    let os_name = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let uid = user_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("0");
    let now_str = now_ms.to_string();
    let tz_str = tz_offset_sec.to_string();
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs([
            ("device_platform", "mcode"),
            ("biz_id", "3"),
            ("app_id", "3001"),
            ("version_code", "22201"),
            ("unix", now_str.as_str()),
            ("timezone_offset", tz_str.as_str()),
            ("sys_language", lang),
            ("lang", lang),
            ("device_id", "0"),
            ("os_name", os_name),
            ("browser_name", "mcode"),
            ("user_id", uid),
            ("client", "mcode"),
        ])
        .finish();
    let at = format!("{path}?{query}");
    let full_url = format!("{}{at}", agent_base.trim_end_matches('/'));
    let ts = now_ms.div_euclid(1000);
    let body_json = body.and_then(|b| serde_json::to_string(b).ok());
    let encoded_at = js_encode_uri_component(&at);
    let now_md5 = md5_hex(now_str.as_bytes());
    let yy_payload = match &body_json {
        None => format!("{encoded_at}_{{}}{now_md5}ooui"),
        Some(j) => format!("{encoded_at}_{j}{now_md5}ooui"),
    };
    let yy = md5_hex(yy_payload.as_bytes());
    let sig_payload = match &body_json {
        None => format!("{ts}{MINIMAX_CODE_SIGN_SECRET}"),
        Some(j) => format!("{ts}{MINIMAX_CODE_SIGN_SECRET}{j}"),
    };
    let x_sig = md5_hex(sig_payload.as_bytes());

    let mut headers = IndexMap::new();
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("User-Agent".into(), "MiniMaxCode".into());
    headers.insert("Authorization".into(), format!("Bearer {access}"));
    headers.insert("yy".into(), yy);
    headers.insert("x-timestamp".into(), ts.to_string());
    headers.insert("x-signature".into(), x_sig);

    MiniMaxSignedReq {
        url: full_url,
        headers,
        body_json,
    }
}

enum MiniMaxAccountErr {
    Refused(String),
    Other(String),
}

async fn minimax_account_call(
    state: &AppState,
    site: MiniMaxCodeSite,
    path: &str,
    auth: (&str, Option<&str>),
    body: Option<&Value>,
    what: &str,
    creds: &Credentials,
) -> Result<Value, MiniMaxAccountErr> {
    let (access, user_id) = auth;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let tz_offset_sec = i64::from(chrono::Local::now().offset().local_minus_utc());
    let mut signed = build_minimax_signed_request(
        (site.agent, site.lang),
        path,
        access,
        user_id,
        body,
        now_ms,
        tz_offset_sec,
    );
    let target = apply_relay_url(&signed.url, &mut signed.headers, creds);
    let client = state
        .http
        .client_for(&target, Some(creds))
        .map_err(MiniMaxAccountErr::Other)?;
    let req = if let Some(json_str) = signed.body_json {
        client
            .post(&target)
            .headers(to_header_map(&signed.headers))
            .body(json_str)
    } else {
        client.get(&target).headers(to_header_map(&signed.headers))
    };
    let resp = tokio::time::timeout(Duration::from_secs(15), req.send())
        .await
        .map_err(|_| MiniMaxAccountErr::Other(format!("{what}: timed out")))?
        .map_err(|e| MiniMaxAccountErr::Other(format!("{what}: {e}")))?;
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return Err(MiniMaxAccountErr::Refused(format!(
            "{what}: the sign-in was refused (HTTP {st})"
        )));
    }
    if !resp.status().is_success() {
        return Err(MiniMaxAccountErr::Other(format!("{what}: HTTP {st}")));
    }
    let text = resp.text().await.unwrap_or_default();
    let env: Value = serde_json::from_str(&text)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| MiniMaxAccountErr::Other(format!("{what}: not JSON")))?;

    if let Some(si) = env.get("statusInfo").and_then(Value::as_object) {
        if let Some(code) = si.get("code").and_then(Value::as_i64) {
            if code != 0 {
                if code == 1000048 {
                    return Err(MiniMaxAccountErr::Refused(format!(
                        "{what}: the sign-in was refused"
                    )));
                }
                let msg = si
                    .get("message")
                    .or_else(|| si.get("msg"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("status {code}"));
                return Err(MiniMaxAccountErr::Other(format!("{what}: {msg}")));
            }
        }
    }
    if let Some(br) = env.get("base_resp").and_then(Value::as_object) {
        if let Some(code) = br.get("status_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = br
                    .get("status_msg")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("status {code}"));
                return Err(MiniMaxAccountErr::Other(format!("{what}: {msg}")));
            }
        }
    }
    Ok(env)
}

#[derive(Default)]
struct MiniMaxMembership {
    has_token_plan: Option<bool>,
    op_group_id: Option<String>,
    tier: Option<String>,
    expires_at: Option<i64>,
    balance: Option<String>,
}

fn parse_minimax_membership(e: &Value) -> MiniMaxMembership {
    let d = e.get("data").and_then(Value::as_object);
    let pick = |k: &str| e.get(k).or_else(|| d.and_then(|m| m.get(k)));
    let pick_str = |k: &str| {
        pick(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let sum = e
        .get("op_credit_summary")
        .or_else(|| d.and_then(|m| m.get("op_credit_summary")))
        .and_then(Value::as_object);
    let bal = sum
        .and_then(|s| s.get("total_remaining_amount"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| match pick("opcredit_balance") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(Value::Number(n)) if n.as_f64().is_some_and(f64::is_finite) => Some(n.to_string()),
            _ => None,
        });
    MiniMaxMembership {
        has_token_plan: pick("has_token_plan").and_then(Value::as_bool),
        op_group_id: pick_str("op_group_id"),
        tier: pick_str("token_plan_tier"),
        expires_at: to_opt_finite_f64(pick("token_plan_expires_at"))
            .filter(|&v| v > 0.0)
            .map(|v| v as i64),
        balance: bal,
    }
}

fn parse_minimax_code_plan_windows(body: &Value) -> Result<Vec<(String, Value)>, String> {
    if let Some(br) = body.get("base_resp").and_then(Value::as_object) {
        if let Some(code) = br.get("status_code").and_then(Value::as_i64) {
            if code != 0 {
                let msg = br
                    .get("status_msg")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("MiniMax said {code}"));
                return Err(msg);
            }
        }
    } else if !body.get("model_remains").is_some_and(Value::is_array) {
        return Err("no plan in the reply".to_string());
    }
    let to_ms = |n: i64| if n < 1_000_000_000_000 { n * 1000 } else { n };
    let mut out = Vec::new();
    let Some(list) = body.get("model_remains").and_then(Value::as_array) else {
        return Ok(out);
    };
    for k in list {
        let name = k
            .get("model_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            continue;
        }
        let int_st = to_opt_finite_f64(k.get("current_interval_status")).map(|v| v as i64);
        let wk_st = to_opt_finite_f64(k.get("current_weekly_status")).map(|v| v as i64);
        let int_tot = to_opt_finite_f64(k.get("current_interval_total_count"));
        let wk_tot = to_opt_finite_f64(k.get("current_weekly_total_count"));
        if int_st == Some(3) && wk_st == Some(3) && int_tot == Some(0.0) && wk_tot == Some(0.0) {
            continue;
        }
        let general = name.eq_ignore_ascii_case("general");
        let windows = [
            (
                to_opt_finite_f64(k.get("current_interval_remaining_percent")),
                int_st.unwrap_or(0),
                to_finite_f64(k.get("start_time"), 0.0) as i64,
                to_finite_f64(k.get("end_time"), 0.0) as i64,
                false,
            ),
            (
                to_opt_finite_f64(k.get("current_weekly_remaining_percent")),
                wk_st.unwrap_or(0),
                to_finite_f64(k.get("weekly_start_time"), 0.0) as i64,
                to_finite_f64(k.get("weekly_end_time"), 0.0) as i64,
                true,
            ),
        ];
        for (left_opt, status, start, end, is_week) in windows {
            if status == 3 || (left_opt.is_none() && status != 2) {
                continue;
            }
            let left = if status == 2 {
                0.0
            } else {
                left_opt.unwrap_or(0.0).clamp(0.0, 100.0)
            };
            let span = if start > 0 && end > start {
                to_ms(end) - to_ms(start)
            } else if is_week {
                7 * 86_400_000
            } else {
                0
            };
            let label = if is_week {
                "7 days".to_string()
            } else if span > 86_400_000 && span % 86_400_000 == 0 {
                format!("{} days", span / 86_400_000)
            } else if span >= 3_600_000 && span % 3_600_000 == 0 {
                format!("{} hours", span / 3_600_000)
            } else if span > 0 {
                format!("{} minutes", span / 60_000)
            } else {
                "Allowance".to_string()
            };
            let window_name = if general {
                label
            } else {
                let mut ch = name.chars();
                let cap = match ch.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), ch.as_str()),
                    None => name.to_string(),
                };
                format!("{cap} \u{00b7} {label}")
            };
            let reset_at = if end > 0 {
                Utc.timestamp_millis_opt(to_ms(end))
                    .single()
                    .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            out.push((
                window_name.clone(),
                json!({
                    "name": window_name,
                    "used": 100.0 - left,
                    "total": 100,
                    "remaining": left,
                    "remainingPercentage": left,
                    "resetAt": reset_at,
                }),
            ));
        }
    }
    Ok(out)
}

async fn fetch_minimax_code_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let Some(site) = minimax_code_site(provider) else {
        return json!({ "message": format!("Usage API not implemented for {provider}") });
    };
    let Some(access) = creds.access_token_str() else {
        return json!({ "message": format!("Usage API not implemented for {provider}") });
    };

    let mut user_id = creds
        .psd_str("realUserID")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut who_email: Option<String> = None;
    let mut who_name: Option<String> = None;

    if user_id.is_none() {
        match minimax_account_call(
            state,
            site,
            "/v1/api/user/info",
            (access, None),
            None,
            "account",
            creds,
        )
        .await
        {
            Ok(env) => {
                let d = env.get("data").and_then(Value::as_object);
                let u = d
                    .and_then(|m| m.get("userInfo").or_else(|| m.get("user_info")))
                    .or_else(|| env.get("userInfo"))
                    .or_else(|| env.get("user_info"))
                    .and_then(Value::as_object);
                user_id = u
                    .and_then(|m| m.get("realUserID").or_else(|| m.get("real_user_id")))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                who_email = u.and_then(|m| {
                    ["userEmail", "email", "userMail", "user_email"]
                        .iter()
                        .find_map(|k| {
                            m.get(*k)
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                });
                who_name = u.and_then(|m| {
                    ["name", "userName", "user_name"].iter().find_map(|k| {
                        m.get(*k)
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                });
                if user_id.is_none() {
                    return json!({ "message": "account: no user id in the reply" });
                }
            }
            Err(MiniMaxAccountErr::Refused(msg)) => {
                return json!({ "message": format!("MiniMax Code sign-in expired — unauthorized, please re-authorize ({msg})") });
            }
            Err(MiniMaxAccountErr::Other(msg)) => {
                return json!({ "message": msg });
            }
        }
    }

    let uid_ref = user_id.as_deref();
    let empty_obj = json!({});
    let membership = match minimax_account_call(
        state,
        site,
        "/matrix/api/v1/user/get_user_extra_info",
        (access, uid_ref),
        Some(&empty_obj),
        "workspace",
        creds,
    )
    .await
    {
        Ok(env) => {
            let list = env
                .get("workspaces")
                .or_else(|| env.pointer("/data/workspaces"))
                .and_then(Value::as_array);
            let ws_opt = list.and_then(|arr| {
                arr.iter().find_map(|w| {
                    if to_opt_finite_f64(w.get("workspace_type")) != Some(0.0) {
                        return None;
                    }
                    let wid = w.get("workspace_id").filter(|v| {
                        v.as_i64().is_some_and(|n| n >= 0)
                            || v.as_str().is_some_and(|s| !s.trim().is_empty())
                    })?;
                    Some((wid.clone(), parse_minimax_membership(w)))
                })
            });
            if let Some((wid, ws_m)) = ws_opt {
                let req_body = json!({ "workspace_id": wid });
                match minimax_account_call(
                    state,
                    site,
                    "/matrix/api/v1/commerce/get_membership_info",
                    (access, uid_ref),
                    Some(&req_body),
                    "membership",
                    creds,
                )
                .await
                {
                    Ok(m_env) => {
                        let m = parse_minimax_membership(&m_env);
                        let has = if ws_m.has_token_plan == Some(true)
                            || m.has_token_plan == Some(true)
                        {
                            Some(true)
                        } else if ws_m.has_token_plan == Some(false)
                            || m.has_token_plan == Some(false)
                        {
                            Some(false)
                        } else {
                            None
                        };
                        MiniMaxMembership {
                            has_token_plan: has,
                            op_group_id: ws_m.op_group_id.or(m.op_group_id),
                            tier: m.tier.or(ws_m.tier),
                            expires_at: m.expires_at.or(ws_m.expires_at),
                            balance: m.balance.or(ws_m.balance),
                        }
                    }
                    Err(MiniMaxAccountErr::Refused(msg)) => {
                        return json!({ "message": format!("MiniMax Code sign-in expired — unauthorized, please re-authorize ({msg})") });
                    }
                    Err(MiniMaxAccountErr::Other(_)) => ws_m,
                }
            } else {
                MiniMaxMembership::default()
            }
        }
        Err(MiniMaxAccountErr::Refused(msg)) => {
            return json!({ "message": format!("MiniMax Code sign-in expired — unauthorized, please re-authorize ({msg})") });
        }
        Err(MiniMaxAccountErr::Other(_)) => {
            match minimax_account_call(
                state,
                site,
                "/matrix/api/v1/commerce/get_membership_info",
                (access, uid_ref),
                Some(&empty_obj),
                "membership",
                creds,
            )
            .await
            {
                Ok(m_env) => parse_minimax_membership(&m_env),
                Err(MiniMaxAccountErr::Refused(msg)) => {
                    return json!({ "message": format!("MiniMax Code sign-in expired — unauthorized, please re-authorize ({msg})") });
                }
                Err(MiniMaxAccountErr::Other(msg)) => {
                    return json!({ "message": msg });
                }
            }
        }
    };

    let mut quotas = Map::new();
    if let Some(ref bal) = membership.balance {
        let n = bal
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite())
            .unwrap_or(0.0);
        quotas.insert(
            "Credits".into(),
            json!({
                "used": 0,
                "total": n,
                "isCreditBalance": true,
                "currency": "credits",
            }),
        );
    }
    if membership.has_token_plan == Some(true) {
        if let Some(ref group) = membership.op_group_id {
            let win_url = format!("{}/v1/api/openplatform/coding_plan/remains", site.platform);
            let mut hdrs = IndexMap::new();
            hdrs.insert("Accept".into(), "application/json".into());
            hdrs.insert("Authorization".into(), format!("Bearer {access}"));
            hdrs.insert("X-Group-Id".into(), group.clone());
            let target = apply_relay_url(&win_url, &mut hdrs, creds);
            let win_res: Result<Vec<(String, Value)>, String> = async {
                let client = state.http.client_for(&target, Some(creds))?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(15),
                    client.get(&target).headers(to_header_map(&hdrs)).send(),
                )
                .await
                .map_err(|_| "M Plan: timed out".to_string())?
                .map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    return Err(format!("M Plan: HTTP {}", resp.status().as_u16()));
                }
                let body = resp.json::<Value>().await.unwrap_or(Value::Null);
                parse_minimax_code_plan_windows(&body)
            }
            .await;
            match win_res {
                Ok(wins) => {
                    for (k, v) in wins {
                        quotas.insert(k, v);
                    }
                }
                Err(e) => {
                    quotas.insert(
                        "M Plan windows".into(),
                        json!({
                            "name": "M Plan windows",
                            "used": 0,
                            "total": 0,
                            "resetAt": Value::Null,
                            "message": e,
                        }),
                    );
                }
            }
        }
    }
    if quotas.is_empty() {
        let msg = if membership.has_token_plan == Some(false) {
            "Free account (no M Plan)"
        } else {
            "No usage data returned"
        };
        quotas.insert(
            "Plan".into(),
            json!({
                "name": "Plan",
                "used": 0,
                "total": 0,
                "resetAt": Value::Null,
                "message": msg,
            }),
        );
    }

    let plan = if membership.has_token_plan == Some(true) {
        match &membership.tier {
            Some(t) => format!("M Plan {t}"),
            None => "M Plan".to_string(),
        }
    } else {
        "Free".to_string()
    };
    let mut out = Map::new();
    out.insert("quotas".into(), Value::Object(quotas));
    out.insert("plan".into(), json!(plan));
    if let Some(exp) = membership.expires_at {
        let ms = if exp < 1_000_000_000_000 {
            exp * 1000
        } else {
            exp
        };
        if let Some(dt) = Utc.timestamp_millis_opt(ms).single() {
            out.insert(
                "planExpiresAt".into(),
                json!(dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
            );
        }
    }
    let user = who_email
        .or(who_name)
        .or_else(|| creds.psd_str("realUserID").map(str::to_string))
        .or(user_id);
    out.insert("user".into(), user.map(|s| json!(s)).unwrap_or(Value::Null));
    Value::Object(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// 12. Vercel AI Gateway (`misc.js::getVercelAiGatewayUsage`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_vercel_ai_gateway_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds.api_key_str().or_else(|| creds.token()) else {
        return json!({ "message": "Vercel AI Gateway API key not available." });
    };
    let url = usage_url_from_registry(
        "vercel-ai-gateway",
        "url",
        "https://ai-gateway.vercel.sh/v1/credits",
    );
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Vercel AI Gateway HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Vercel AI Gateway error: {e}") }),
        Err(_) => return json!({ "message": "Vercel AI Gateway usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "message": "Vercel AI Gateway API key invalid or expired." });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 200))
        };
        return json!({ "message": format!("Vercel AI Gateway credits API error ({st}){tail}") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let balance = to_finite_f64(data.get("balance"), 0.0);
    let total_used = to_finite_f64(data.get("total_used"), 0.0);
    const MONTHLY_CREDIT: f64 = 5.0;
    if balance <= 0.0 && total_used <= 0.0 {
        return json!({
            "plan": "Pay-as-you-go",
            "message": "Vercel AI Gateway connected. No credit allocation found (BYOK or unfunded account).",
            "quotas": {},
        });
    }
    json!({
        "plan": "Pay-as-you-go",
        "quotas": {
            "Used (USD)": {
                "used": total_used,
                "total": 0,
                "remaining": 0,
                "remainingPercentage": 100,
                "unlimited": true,
            },
            "Remaining (USD)": {
                "used": balance,
                "total": MONTHLY_CREDIT,
                "remaining": balance,
                "remainingPercentage": (balance / MONTHLY_CREDIT) * 100.0,
                "unlimited": false,
            },
        },
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 13. CodeBuddy CN & Intl (`open-sse/services/usage/codebuddy-cn.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn codebuddy_refill_cadence(acc: &Value) -> &'static str {
    let start_iso = parse_reset_time(acc.get("CycleStartTime"));
    let end_iso = parse_reset_time(acc.get("CycleEndTime"));
    if let (Some(s), Some(e)) = (start_iso.as_str(), end_iso.as_str()) {
        if let (Some(sms), Some(ems)) = (crate::util::parse_iso_ms(s), crate::util::parse_iso_ms(e))
        {
            let days = (ems - sms) as f64 / 86_400_000.0;
            if days <= 1.5 {
                return "Daily";
            }
            if days <= 10.0 {
                return "Weekly";
            }
        }
    }
    "Monthly"
}

async fn fetch_codebuddy_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let Some(token) = creds.access_token_str().or_else(|| creds.api_key_str()) else {
        return json!({ "message": format!("CodeBuddy ({provider}) credential not available.") });
    };
    let default_url = if provider == "codebuddy-intl" {
        "https://www.codebuddy.ai/v2/billing/meter/get-user-resource"
    } else {
        "https://copilot.tencent.com/v2/billing/meter/get-user-resource"
    };
    let url = usage_url_from_registry(provider, "url", default_url);
    let mut hdrs = IndexMap::new();
    if let Some(t) = registry::transport(provider) {
        for (k, v) in &t.headers {
            hdrs.insert(k.clone(), v.clone());
        }
    }
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Content-Type".into(), "application/json".into());
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": format!("CodeBuddy ({provider}) HTTP client error.") });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client
            .post(&target)
            .headers(to_header_map(&hdrs))
            .body("{}")
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("CodeBuddy ({provider}) error: {e}") }),
        Err(_) => return json!({ "message": format!("CodeBuddy ({provider}) request timed out.") }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "message": "CodeBuddy CN credential invalid or expired." });
    }
    if !resp.status().is_success() {
        return json!({ "message": format!("CodeBuddy CN quota API error ({st}).") });
    }
    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    if body.get("code").and_then(Value::as_i64) != Some(0) {
        let msg = body.get("msg").and_then(Value::as_str).unwrap_or("unknown");
        return json!({ "message": format!("CodeBuddy CN quota error: {msg}") });
    }
    let accounts = body
        .pointer("/data/Response/Data/Accounts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if accounts.is_empty() {
        return json!({ "message": "CodeBuddy CN connected. No credit package found." });
    }

    const REFILL_GAP_MS: i64 = 2 * 24 * 60 * 60 * 1000;
    let cycle_end_ms = |acc: &Value| -> i64 {
        parse_reset_time(acc.get("CycleEndTime"))
            .as_str()
            .and_then(crate::util::parse_iso_ms)
            .unwrap_or(i64::MAX)
    };
    let is_refill = |acc: &Value| -> bool {
        let ce = cycle_end_ms(acc);
        let de = to_opt_finite_f64(acc.get("DeductionEndTime")).map(|v| v as i64);
        ce != i64::MAX && de.is_some_and(|d| d - ce > REFILL_GAP_MS)
    };

    let mut refills: Vec<&Value> = accounts.iter().filter(|a| is_refill(a)).collect();
    let mut bonuses: Vec<&Value> = accounts.iter().filter(|a| !is_refill(a)).collect();
    refills.sort_by_key(|a| cycle_end_ms(a));
    bonuses.sort_by_key(|a| cycle_end_ms(a));

    let mut quotas = Map::new();
    let mut seen_refill: HashMap<&str, usize> = HashMap::new();
    for acc in &refills {
        let base = codebuddy_refill_cadence(acc);
        let count = seen_refill.entry(base).or_insert(0);
        *count += 1;
        let name = if *count > 1 {
            format!("{base} {count}")
        } else {
            base.to_string()
        };
        quotas.insert(
            name,
            json!({
                "used": to_finite_f64(acc.get("CycleCapacityUsedPrecise").or_else(|| acc.get("CycleCapacityUsed")), 0.0),
                "total": to_finite_f64(acc.get("CycleCapacitySizePrecise").or_else(|| acc.get("CycleCapacitySize")), 0.0),
                "resetAt": parse_reset_time(acc.get("CycleEndTime")),
                "unlimited": false,
                "recurring": true,
            }),
        );
    }
    for (idx, acc) in bonuses.iter().enumerate() {
        quotas.insert(
            format!("Bonus Pack {}", idx + 1),
            json!({
                "used": to_finite_f64(acc.get("CapacityUsedPrecise").or_else(|| acc.get("CapacityUsed")), 0.0),
                "total": to_finite_f64(acc.get("CapacitySizePrecise").or_else(|| acc.get("CapacitySize")), 0.0),
                "resetAt": parse_reset_time(acc.get("CycleEndTime")),
                "unlimited": false,
                "recurring": false,
            }),
        );
    }
    let base_pkg = refills.first().copied().or_else(|| accounts.first());
    let plan = base_pkg
        .and_then(|p| p.get("PackageName").or_else(|| p.get("SubProductName")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("CodeBuddy");
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 14. Grok CLI (`open-sse/services/usage/grok-cli.js` + `grokCliQuotaFrame.js`)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GrokCreditsDecoded {
    pub percent_used: f64,
    pub reset_at: Option<String>,
}

fn probe_grpc_frame_header(buf: &[u8], offset: usize) -> Option<(u8, usize, usize)> {
    if offset > buf.len() || buf.len() - offset < 5 {
        return None;
    }
    let flag = *buf.get(offset)?;
    if !matches!(flag, 0x00 | 0x01 | 0x80 | 0x81) {
        return None;
    }
    let len_bytes: [u8; 4] = buf.get(offset + 1..offset + 5)?.try_into().ok()?;
    let payload_len = u32::from_be_bytes(len_bytes) as usize;
    let payload_start = offset + 5;
    if payload_len > buf.len().saturating_sub(payload_start) {
        return None;
    }
    Some((flag, payload_start, payload_len))
}

fn find_grpc_data_frame_payload(buf: &[u8]) -> Option<&[u8]> {
    let mut offset = 0usize;
    while offset < buf.len() {
        let (flag, start, len) = probe_grpc_frame_header(buf, offset)?;
        let end = start.checked_add(len)?;
        if (flag & 0x80) == 0 {
            return buf.get(start..end);
        }
        offset = end;
    }
    None
}

enum GrokProtoField<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed64([u8; 8]),
    Fixed32([u8; 4]),
}

fn grok_read_varint(buf: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut res = 0u64;
    let mut shift = 0u32;
    loop {
        let &byte = buf.get(offset)?;
        offset += 1;
        if shift >= 64 {
            return None;
        }
        res |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some((res, offset));
        }
        shift += 7;
    }
}

fn grok_decode_fields(buf: &[u8]) -> Option<HashMap<u32, GrokProtoField<'_>>> {
    let mut fields = HashMap::new();
    let mut offset = 0usize;
    while offset < buf.len() {
        let (tag, next) = grok_read_varint(buf, offset)?;
        let field_num = (tag >> 3) as u32;
        let wire_type = (tag & 0x7) as u8;
        if field_num == 0 {
            return None;
        }
        match wire_type {
            0 => {
                let (v, n2) = grok_read_varint(buf, next)?;
                fields.insert(field_num, GrokProtoField::Varint(v));
                offset = n2;
            }
            1 => {
                let slice: [u8; 8] = buf.get(next..next + 8)?.try_into().ok()?;
                fields.insert(field_num, GrokProtoField::Fixed64(slice));
                offset = next + 8;
            }
            2 => {
                let (len, start) = grok_read_varint(buf, next)?;
                let len_usize = usize::try_from(len).ok()?;
                let end = start.checked_add(len_usize)?;
                let bytes = buf.get(start..end)?;
                fields.insert(field_num, GrokProtoField::Bytes(bytes));
                offset = end;
            }
            5 => {
                let slice: [u8; 4] = buf.get(next..next + 4)?.try_into().ok()?;
                fields.insert(field_num, GrokProtoField::Fixed32(slice));
                offset = next + 4;
            }
            _ => return None,
        }
    }
    Some(fields)
}

/// Encode a `GetGrokCreditsConfig` gRPC-web binary frame (mirrors `grokCliQuotaFrame.js`).
#[cfg(test)]
pub(crate) fn encode_grok_credits_frame(
    usage_ratio: f32,
    reset_seconds: Option<i64>,
    reset_nanos: Option<i32>,
) -> Vec<u8> {
    use crate::executor::rpc_providers::{encode_field_bytes, encode_field_varint, encode_varint};
    let mut credits_info = Vec::new();
    // subfield 1 (fixed32 float): usage ratio
    credits_info.extend_from_slice(&encode_varint((1u64 << 3) | 5));
    credits_info.extend_from_slice(&usage_ratio.to_le_bytes());
    // subfield 5 (Timestamp{seconds, nanos})
    if let Some(secs) = reset_seconds {
        let mut ts = encode_field_varint(1, secs as u64);
        if let Some(nanos) = reset_nanos {
            ts.extend_from_slice(&encode_field_varint(2, nanos as u64));
        }
        credits_info.extend_from_slice(&encode_field_bytes(5, &ts));
    }
    let payload = encode_field_bytes(1, &credits_info);
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(0x00);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    frame
}

/// Decode a gRPC-web `GetGrokCreditsConfig` response buffer (`decodeGrokCreditsFrame` in `grokCliQuotaFrame.js`).
pub(crate) fn decode_grok_credits_frame(buffer: &[u8]) -> Option<GrokCreditsDecoded> {
    if buffer.is_empty() {
        return None;
    }
    let payload = if probe_grpc_frame_header(buffer, 0).is_some() {
        find_grpc_data_frame_payload(buffer)?
    } else {
        buffer
    };
    let top_fields = grok_decode_fields(payload)?;
    let GrokProtoField::Bytes(credits_bytes) = top_fields.get(&1)? else {
        return None;
    };
    let credits_fields = grok_decode_fields(credits_bytes)?;
    let usage_ratio = match credits_fields.get(&1) {
        None => 0.0f64, // proto3 omission = 0% used
        Some(GrokProtoField::Fixed32(b)) => f64::from(f32::from_le_bytes(*b)),
        Some(GrokProtoField::Fixed64(b)) => f64::from_le_bytes(*b),
        _ => return None,
    };
    if !usage_ratio.is_finite() || usage_ratio < 0.0 {
        return None;
    }
    let reset_at = match credits_fields.get(&5) {
        Some(GrokProtoField::Bytes(ts_bytes)) => {
            grok_decode_fields(ts_bytes).and_then(|ts_fields| {
                let secs = match ts_fields.get(&1) {
                    Some(GrokProtoField::Varint(v)) => *v as i64,
                    _ => 0,
                };
                let nanos = match ts_fields.get(&2) {
                    Some(GrokProtoField::Varint(v)) => *v as i64,
                    _ => 0,
                };
                let millis = secs
                    .checked_mul(1000)?
                    .checked_add((nanos as f64 / 1_000_000.0).round() as i64)?;
                Utc.timestamp_millis_opt(millis)
                    .single()
                    .map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            })
        }
        _ => None,
    };
    Some(GrokCreditsDecoded {
        percent_used: (usage_ratio * 100.0).min(100.0),
        reset_at,
    })
}

fn grok_unwrap_val(v: Option<&Value>) -> Option<f64> {
    let v = v?;
    if let Some(obj) = v.as_object() {
        if let Some(inner) = obj.get("val") {
            return to_opt_finite_f64(Some(inner));
        }
    }
    to_opt_finite_f64(Some(v))
}

fn grok_plan_from_jwt(token: &str) -> Option<&'static str> {
    let payload_b64 = token.split('.').nth(1)?;
    let trimmed = payload_b64.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    match payload.get("tier").and_then(Value::as_i64)? {
        0 => Some("Free"),
        1 => Some("SuperGrok"),
        2 => Some("X Basic"),
        3 => Some("X Premium"),
        4 => Some("X Premium Plus"),
        5 => Some("SuperGrok Heavy"),
        6 => Some("SuperGrok Lite"),
        _ => None,
    }
}

fn grok_make_quota(used: f64, total: f64, reset_at: Value, unlimited: bool) -> Value {
    let safe_total = total.max(0.0);
    let safe_used = used.max(0.0);
    if unlimited || safe_total == 0.0 {
        return json!({
            "used": safe_used,
            "total": 0,
            "remainingPercentage": if unlimited { 100 } else { 0 },
            "resetAt": reset_at,
            "unlimited": true,
        });
    }
    let remaining = (safe_total - safe_used).max(0.0);
    json!({
        "used": safe_used,
        "total": safe_total,
        "remainingPercentage": (remaining / safe_total) * 100.0,
        "resetAt": reset_at,
        "unlimited": false,
    })
}

fn parse_grok_cli_billing(
    billing: &Value,
    user: Option<&Value>,
) -> (String, Map<String, Value>, bool) {
    let config = billing
        .get("config")
        .filter(|v| v.is_object())
        .unwrap_or(billing);
    let period_end = [
        config.get("billingPeriodEnd"),
        config.get("billing_period_end"),
        config.pointer("/currentPeriod/end"),
        config.get("resetAt"),
        config.get("resetsAt"),
        config.get("periodEnd"),
        billing.get("billingPeriodEnd"),
        billing.get("billing_period_end"),
        billing.get("resetAt"),
        billing.get("resetsAt"),
        billing.get("periodEnd"),
    ]
    .into_iter()
    .map(parse_reset_time)
    .find(|v| !v.is_null())
    .unwrap_or(Value::Null);

    let tier = user
        .and_then(|u| {
            u.get("subscriptionTier")
                .or_else(|| u.get("subscription_tier"))
                .or_else(|| u.pointer("/subscription/tier"))
        })
        .or_else(|| {
            config
                .get("subscriptionTier")
                .or_else(|| config.get("subscription_tier"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let sub_access =
        !tier.is_empty() && !matches!(tier.to_ascii_lowercase().as_str(), "free" | "none" | "null");
    let plan = if !tier.is_empty() {
        title_case_words(tier)
    } else if user
        .and_then(|u| u.get("hasGrokCodeAccess"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        "Grok Code".to_string()
    } else {
        "Grok Build".to_string()
    };

    let mut quotas = Map::new();
    let monthly_limit = grok_unwrap_val(
        config
            .get("monthlyLimit")
            .or_else(|| config.get("monthly_limit"))
            .or_else(|| billing.get("monthlyLimit"))
            .or_else(|| billing.get("monthly_limit")),
    );
    let included_used = grok_unwrap_val(
        config
            .get("includedUsed")
            .or_else(|| config.get("included_used"))
            .or_else(|| billing.get("includedUsed"))
            .or_else(|| billing.get("included_used")),
    );
    let total_used = grok_unwrap_val(
        config
            .get("totalUsed")
            .or_else(|| config.get("total_used"))
            .or_else(|| billing.get("totalUsed"))
            .or_else(|| billing.get("total_used")),
    );
    if let Some(ml) = monthly_limit.filter(|&v| v > 0.0) {
        let u = included_used.or(total_used).unwrap_or(0.0);
        quotas.insert(
            "Monthly included".into(),
            grok_make_quota(u, ml, period_end.clone(), false),
        );
    }

    let od_cap = grok_unwrap_val(
        config
            .get("onDemandCap")
            .or_else(|| billing.get("onDemandCap")),
    );
    let od_used = grok_unwrap_val(
        config
            .get("onDemandUsed")
            .or_else(|| billing.get("onDemandUsed")),
    );
    if let Some(cap) = od_cap.filter(|&v| v > 0.0) {
        quotas.insert(
            "On-demand".into(),
            grok_make_quota(
                od_used.unwrap_or(0.0).max(0.0),
                cap,
                period_end.clone(),
                false,
            ),
        );
    } else if !sub_access && od_cap == Some(0.0) && od_used.is_some() {
        quotas.insert(
            "On-demand".into(),
            json!({
                "used": 1,
                "total": 1,
                "remainingPercentage": 0,
                "resetAt": period_end,
                "unlimited": false,
            }),
        );
    }

    if let Some(prepaid) = grok_unwrap_val(
        config
            .get("prepaidBalance")
            .or_else(|| billing.get("prepaidBalance")),
    )
    .filter(|&v| v > 0.0)
    {
        quotas.insert(
            "Prepaid".into(),
            json!({
                "used": 0,
                "total": prepaid,
                "remainingPercentage": 100,
                "resetAt": Value::Null,
                "unlimited": false,
            }),
        );
    }

    if let Some(used_pct) = grok_unwrap_val(
        config
            .get("creditUsagePercent")
            .or_else(|| config.get("credit_usage_percent"))
            .or_else(|| billing.get("creditUsagePercent")),
    )
    .filter(|&v| v >= 0.0)
    {
        quotas.insert(
            "Weekly SuperGrok".into(),
            grok_make_quota(used_pct.clamp(0.0, 100.0), 100.0, period_end.clone(), false),
        );
    }

    for bag in [
        billing.get("credits"),
        billing.get("creditBalance"),
        billing.get("usage"),
        config.get("credits"),
        config.get("includedCredits"),
        config.get("subscriptionCredits"),
    ]
    .into_iter()
    .flatten()
    .filter(|v| v.is_object())
    {
        if quotas.contains_key("Credits") {
            break;
        }
        let tot = grok_unwrap_val(
            bag.get("total")
                .or_else(|| bag.get("limit"))
                .or_else(|| bag.get("cap"))
                .or_else(|| bag.get("allocation"))
                .or_else(|| bag.get("amount")),
        );
        let used = grok_unwrap_val(
            bag.get("used")
                .or_else(|| bag.get("spent"))
                .or_else(|| bag.get("consumed")),
        );
        let rem = grok_unwrap_val(
            bag.get("remaining")
                .or_else(|| bag.get("balance"))
                .or_else(|| bag.get("left")),
        );
        if let Some(t) = tot.filter(|&v| v > 0.0) {
            let resolved_used = used
                .or_else(|| rem.map(|r| (t - r).max(0.0)))
                .unwrap_or(0.0);
            let r_at = parse_reset_time(
                bag.get("resetAt")
                    .or_else(|| bag.get("resetsAt"))
                    .or_else(|| bag.get("end")),
            );
            quotas.insert(
                "Credits".into(),
                grok_make_quota(
                    resolved_used,
                    t,
                    if r_at.is_null() {
                        period_end.clone()
                    } else {
                        r_at
                    },
                    false,
                ),
            );
        } else if let Some(r) = rem.filter(|&v| v >= 0.0) {
            quotas.insert(
                "Credits".into(),
                json!({
                    "used": 0,
                    "total": if r > 0.0 { r } else { 1.0 },
                    "remainingPercentage": if r > 0.0 { 100 } else { 0 },
                    "resetAt": period_end,
                    "unlimited": false,
                }),
            );
        }
    }

    (plan, quotas, sub_access)
}

async fn fetch_grok_cli_grpc_credits(
    state: &AppState,
    token: &str,
    creds: &Credentials,
) -> Option<GrokCreditsDecoded> {
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Content-Type".into(), "application/grpc-web+proto".into());
    hdrs.insert("X-Grpc-Web".into(), "1".into());
    hdrs.insert("Accept".into(), "application/grpc-web+proto".into());
    let target = apply_relay_url(GROK_GRPC_CREDITS_URL, &mut hdrs, creds);
    let client = state.http.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(12),
        client
            .post(&target)
            .headers(to_header_map(&hdrs))
            .body(GRPC_WEB_EMPTY_REQUEST_FRAME.to_vec())
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    decode_grok_credits_frame(&bytes)
}

async fn fetch_grok_cli_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.access_token_str() else {
        return json!({ "message": "Grok CLI access token not available." });
    };
    let billing_url = usage_url_from_registry(
        "grok-cli",
        "url",
        &format!("{GROK_CLI_BASE_URL}/billing?format=credits"),
    );
    let user_url = usage_url_from_registry(
        "grok-cli",
        "userUrl",
        &format!("{GROK_CLI_BASE_URL}/user?include=subscription"),
    );

    let mut b_hdrs = build_grok_cli_headers(token, &creds.provider_specific_data);
    let mut u_hdrs = b_hdrs.clone();
    let b_target = apply_relay_url(&billing_url, &mut b_hdrs, creds);
    let u_target = apply_relay_url(&user_url, &mut u_hdrs, creds);
    let Ok(b_client) = state.http.client_for(&b_target, Some(creds)) else {
        return json!({ "message": "Grok CLI HTTP client error." });
    };
    let u_client = state.http.client_for(&u_target, Some(creds)).ok();

    let b_fut = tokio::time::timeout(
        Duration::from_secs(12),
        b_client
            .get(&b_target)
            .headers(to_header_map(&b_hdrs))
            .send(),
    );
    let u_fut = async {
        let client = u_client?;
        tokio::time::timeout(
            Duration::from_secs(12),
            client.get(&u_target).headers(to_header_map(&u_hdrs)).send(),
        )
        .await
        .ok()?
        .ok()
    };
    let (b_res, u_resp) = tokio::join!(b_fut, u_fut);
    let b_resp = match b_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Grok CLI usage error: {e}") }),
        Err(_) => return json!({ "message": "Grok CLI usage request timed out." }),
    };
    let st = b_resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "message": "Grok CLI authentication expired. Please re-authorize." });
    }
    if !b_resp.status().is_success() {
        let err = b_resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 200))
        };
        return json!({ "message": format!("Grok CLI billing API error ({st}){tail}") });
    }
    let Ok(billing) = b_resp.json::<Value>().await else {
        return json!({ "message": "Grok CLI billing response was not JSON." });
    };
    let user = match u_resp {
        Some(r) if r.status().is_success() => r.json::<Value>().await.ok(),
        _ => None,
    };
    let (mut plan, quotas, sub_access) = parse_grok_cli_billing(&billing, user.as_ref());
    if let Some(jwt_plan) = grok_plan_from_jwt(token) {
        plan = jwt_plan.to_string();
    }

    if quotas.is_empty() {
        if let Some(decoded) = fetch_grok_cli_grpc_credits(state, token, creds).await {
            let used = decoded.percent_used.clamp(0.0, 100.0).round();
            let mut grpc_q = Map::new();
            grpc_q.insert(
                "Weekly SuperGrok".into(),
                grok_make_quota(
                    used,
                    100.0,
                    decoded.reset_at.map(|s| json!(s)).unwrap_or(Value::Null),
                    false,
                ),
            );
            return json!({ "plan": plan, "quotas": Value::Object(grpc_q) });
        }
        return json!({
            "plan": plan,
            "message": if sub_access {
                "Subscription access is active; Grok does not expose a numeric included quota."
            } else {
                "Grok Build connected, but no credit allotment was returned. Free promo may be exhausted."
            },
            "quotas": {},
        });
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 15. Kimi (`open-sse/services/usage/kimi.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn build_kimi_device_headers(device_id: Option<&str>) -> IndexMap<String, String> {
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let model = match std::env::consts::OS {
        "macos" => format!("macOS {arch}"),
        "windows" => format!("Windows {arch}"),
        "linux" => format!("Linux {arch}"),
        other => format!("{other} {arch}"),
    };
    let dev_name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    let dev_id = device_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("kimi-{}", chrono::Utc::now().timestamp_millis()));
    let mut h = IndexMap::new();
    h.insert("X-Msh-Platform".into(), "9router".into());
    h.insert("X-Msh-Version".into(), APP_VERSION.into());
    h.insert("X-Msh-Device-Name".into(), dev_name);
    h.insert("X-Msh-Device-Model".into(), model);
    h.insert("X-Msh-Device-Id".into(), dev_id);
    h
}

fn format_kimi_usage_error(status: u16, response_text: &str) -> String {
    let parsed: Option<Value> = serde_json::from_str(response_text).ok();
    let detail0 = parsed
        .as_ref()
        .and_then(|p| p.get("details"))
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let debug = detail0
        .and_then(|d| d.get("debug"))
        .or_else(|| parsed.as_ref().and_then(|p| p.get("debug")));
    let reason = debug
        .and_then(|d| d.get("reason"))
        .or_else(|| parsed.as_ref().and_then(|p| p.get("reason")))
        .and_then(Value::as_str)
        .unwrap_or("");
    let localized = debug
        .and_then(|d| d.pointer("/localizedMessage/message"))
        .or_else(|| detail0.and_then(|d| d.pointer("/localizedMessage/message")))
        .or_else(|| parsed.as_ref().and_then(|p| p.get("message")))
        .and_then(Value::as_str)
        .unwrap_or("");
    if status == 401 {
        return "Kimi authentication expired. Please re-authorize.".to_string();
    }
    let combined = format!(
        "{} {localized} {response_text}",
        parsed
            .as_ref()
            .and_then(|p| p.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    )
    .to_ascii_lowercase();
    if status == 403
        && (reason == "REASON_FEATURE_NO_PERMISSION"
            || combined.contains("permission_denied")
            || combined.contains("do not have permission")
            || combined.contains("subscribe"))
    {
        return if !localized.is_empty() {
            localized.to_string()
        } else {
            "Kimi connected, but this account has no permission to view usage. Subscribe to Kimi Code to access quota.".to_string()
        };
    }
    let snippet = truncate_str(
        if localized.is_empty() {
            response_text
        } else {
            localized
        },
        100,
    );
    if snippet.is_empty() {
        format!("Kimi Coding connected. API Error {status}")
    } else {
        format!("Kimi Coding connected. API Error {status}: {snippet}")
    }
}

async fn fetch_kimi_usage(state: &AppState, creds: &Credentials) -> Value {
    let use_api_key = creds.api_key_str().is_some();
    let use_oauth = !use_api_key && creds.access_token_str().is_some();
    if !use_api_key && !use_oauth {
        return json!({ "message": "Kimi access token or API key not available." });
    }
    let mut hdrs = IndexMap::new();
    if let Some(key) = creds.api_key_str() {
        hdrs.insert("x-api-key".into(), key.to_string());
    } else if let Some(tok) = creds.access_token_str() {
        hdrs.insert("Authorization".into(), format!("Bearer {tok}"));
        for (k, v) in build_kimi_device_headers(creds.psd_str("deviceId")) {
            hdrs.insert(k, v);
        }
    }
    hdrs.insert("Content-Type".into(), "application/json".into());
    hdrs.insert("Accept".into(), "application/json".into());

    let url = "https://api.kimi.com/coding/v1/usages";
    let target = apply_relay_url(url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Kimi Coding connected. Unable to fetch usage." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json!({ "message": format!("Kimi Coding connected. Unable to fetch usage: {e}") })
        }
        Err(_) => return json!({ "message": "Kimi Coding connected. Usage request timed out." }),
    };
    let st = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&st) {
        return json!({ "plan": "Kimi Coding", "message": format_kimi_usage_error(st, &text) });
    }
    let Ok(data) = serde_json::from_str::<Value>(&text) else {
        return json!({ "plan": "Kimi Coding", "message": "Kimi Coding connected. Invalid JSON response from API." });
    };

    let make_kimi_quota = |used: f64, total: f64, rem_opt: Option<f64>, reset_at: Value| {
        let safe_total = total.max(0.0);
        let safe_used = used.max(0.0);
        let rem_pct = if safe_total > 0.0 {
            if let Some(r) = rem_opt {
                (r.max(0.0) / safe_total) * 100.0
            } else {
                ((safe_total - safe_used).max(0.0) / safe_total) * 100.0
            }
        } else {
            0.0
        };
        json!({
            "used": safe_used,
            "total": safe_total,
            "remainingPercentage": rem_pct,
            "resetAt": reset_at,
            "unlimited": false,
        })
    };

    let mut quotas = Map::new();
    if let Some(u) = data.get("usage").and_then(Value::as_object) {
        let limit = to_finite_f64(u.get("limit").or_else(|| u.get("Limit")), 0.0);
        if limit > 0.0 {
            let used = to_finite_f64(u.get("used").or_else(|| u.get("Used")), 0.0);
            let rem = to_opt_finite_f64(u.get("remaining").or_else(|| u.get("Remaining")));
            let reset = parse_reset_time(
                u.get("resetTime")
                    .or_else(|| u.get("ResetTime"))
                    .or_else(|| u.get("reset_at"))
                    .or_else(|| u.get("resetAt")),
            );
            quotas.insert("Weekly".into(), make_kimi_quota(used, limit, rem, reset));
        }
    }
    if let Some(arr) = data.get("limits").and_then(Value::as_array) {
        for item in arr {
            let Some(detail) = item.get("detail").and_then(Value::as_object) else {
                continue;
            };
            let limit = to_finite_f64(detail.get("limit").or_else(|| detail.get("Limit")), 0.0);
            if limit > 0.0 {
                let rem =
                    to_opt_finite_f64(detail.get("remaining").or_else(|| detail.get("Remaining")))
                        .unwrap_or(limit.max(0.0));
                let reset = parse_reset_time(
                    detail
                        .get("resetTime")
                        .or_else(|| detail.get("reset_at"))
                        .or_else(|| detail.get("resetAt")),
                );
                quotas.insert(
                    "Ratelimit".into(),
                    make_kimi_quota((limit - rem).max(0.0), limit, Some(rem), reset),
                );
            }
        }
    }

    let level = data
        .pointer("/user/membership/level")
        .and_then(Value::as_str)
        .unwrap_or("");
    let plan = match level {
        "LEVEL_BASIC" => "Moderato".to_string(),
        "LEVEL_INTERMEDIATE" => "Allegretto".to_string(),
        "LEVEL_ADVANCED" => "Allegro".to_string(),
        "LEVEL_STANDARD" => "Vivace".to_string(),
        "" => "Kimi Coding".to_string(),
        other => other
            .strip_prefix("LEVEL_")
            .unwrap_or(other)
            .to_ascii_lowercase(),
    };
    if quotas.is_empty() {
        return json!({ "plan": plan, "message": "Kimi Coding connected. Usage tracked per request." });
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 16. OpenCode Go / Zen (`opencode-go.js`, `opencode-zen.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_opencode_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    let is_go = provider == "opencode-go";
    let label = if is_go { "OpenCode Go" } else { "OpenCode Zen" };
    let default_url = if is_go {
        "https://opencode.ai/inference/go/v1/usage"
    } else {
        "https://opencode.ai/zen/v1/usage"
    };
    let Some(token) = creds
        .api_key_str()
        .or_else(|| creds.access_token_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": format!("{label} API key not available. Add a key to view usage.") });
    };
    let reg_id = if is_go { "opencode-go" } else { "opencode-zen" };
    let url = usage_url_from_registry(reg_id, "url", default_url);
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": format!("{label} HTTP client error.") });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("{label} error: {e}") }),
        Err(_) => return json!({ "message": format!("{label} usage request timed out.") }),
    };
    let st = resp.status().as_u16();
    if st == 401 {
        return json!({ "plan": label, "message": format!("{label} authentication failed. Check the API key.") });
    }
    if st == 403 {
        let err: Value = resp.json().await.unwrap_or(Value::Null);
        let entitlement =
            err.pointer("/error/type").and_then(Value::as_str) == Some("EntitlementError");
        let msg = if entitlement {
            if is_go {
                "OpenCode Go subscription required for this API key."
            } else {
                "OpenCode Zen billing required for this API key."
            }
        } else {
            return json!({ "plan": label, "message": format!("{label} access forbidden for this API key.") });
        };
        return json!({ "plan": label, "message": msg });
    }
    if !resp.status().is_success() {
        return json!({ "plan": label, "message": format!("{label} usage API error ({st}).") });
    }
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    let Some(usage_obj) = data.get("usage").and_then(Value::as_object) else {
        return json!({ "plan": label, "message": format!("{label} usage response did not contain quota data.") });
    };
    let mut quotas = Map::new();
    for (period, name) in [
        ("rolling", "Rolling"),
        ("weekly", "Weekly"),
        ("monthly", "Monthly"),
    ] {
        let Some(q) = usage_obj.get(period).and_then(Value::as_object) else {
            continue;
        };
        let Some(pct) = to_opt_finite_f64(q.get("percent")) else {
            continue;
        };
        let used = pct.clamp(0.0, 100.0);
        quotas.insert(
            name.into(),
            json!({
                "used": used,
                "total": 100,
                "remaining": 100.0 - used,
                "remainingPercentage": 100.0 - used,
                "resetAt": parse_reset_time(q.get("resetsAt")),
                "unlimited": false,
            }),
        );
    }
    if quotas.is_empty() {
        return json!({ "plan": label, "message": format!("{label} usage response did not contain valid quota data.") });
    }
    json!({ "plan": label, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 17. DeepSeek (`open-sse/services/usage/deepseek.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_deepseek_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "DeepSeek API key not available. Add a key to view usage." });
    };
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Content-Type".into(), "application/json".into());
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url("https://api.deepseek.com/user/balance", &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "DeepSeek HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("DeepSeek error: {e}") }),
        Err(_) => return json!({ "message": "DeepSeek balance request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "plan": "DeepSeek", "message": "DeepSeek authentication failed. Check the API key." });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return json!({ "plan": "DeepSeek", "message": format!("DeepSeek balance API error ({st}){tail}") });
    }
    let Ok(data) = resp.json::<Value>().await else {
        return json!({ "message": "DeepSeek balance response was not JSON." });
    };
    let list = data
        .get("balance_infos")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut quotas = Map::new();
    for item in list {
        let currency = item
            .get("currency")
            .and_then(Value::as_str)
            .map(|s| s.to_ascii_uppercase())
            .unwrap_or_default();
        if currency.is_empty() {
            continue;
        }
        let total = to_finite_f64(
            item.get("total_balance")
                .or_else(|| item.get("totalBalance")),
            0.0,
        )
        .max(0.0);
        quotas.insert(
            format!("Balance ({currency})"),
            json!({
                "used": 0,
                "total": total,
                "remainingPercentage": if total > 0.0 { 100 } else { 0 },
                "resetAt": Value::Null,
                "unlimited": false,
                "isCreditBalance": true,
                "currency": currency,
            }),
        );
    }
    if quotas.is_empty() {
        return json!({ "plan": "DeepSeek", "message": "DeepSeek connected. No balance data returned." });
    }
    let is_avail = data.get("is_available").and_then(Value::as_bool) == Some(true)
        || data.get("isAvailable").and_then(Value::as_bool) == Some(true);
    json!({
        "plan": if is_avail { "DeepSeek" } else { "DeepSeek (Insufficient Balance)" },
        "quotas": Value::Object(quotas),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// 18. Groq (`open-sse/services/usage/groq.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) fn parse_groq_duration_ms(value: &str) -> Option<f64> {
    let bytes = value.as_bytes();
    let mut i = 0usize;
    let mut total_ms = 0.0f64;
    let mut matched = false;
    while let Some(&b) = bytes.get(i) {
        if !b.is_ascii_digit() {
            i += 1;
            continue;
        }
        let num_start = i;
        while bytes
            .get(i)
            .is_some_and(|ch| ch.is_ascii_digit() || *ch == b'.')
        {
            i += 1;
        }
        let Some(num_str) = value.get(num_start..i) else {
            continue;
        };
        let Ok(amount) = num_str.parse::<f64>() else {
            continue;
        };
        let unit_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
        }
        let unit_ms = match value.get(unit_start..i) {
            Some("h") => 3_600_000.0,
            Some("m") => 60_000.0,
            Some("s") => 1_000.0,
            Some("ms") => 1.0,
            _ => continue,
        };
        total_ms += amount * unit_ms;
        matched = true;
    }
    matched.then_some(total_ms)
}

fn groq_rate_limit_quota(
    headers: &HeaderMap,
    limit_k: &str,
    rem_k: &str,
    reset_k: &str,
) -> Option<Value> {
    let limit = headers
        .get(limit_k)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())?;
    let rem = headers
        .get(rem_k)?
        .to_str()
        .ok()?
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|f| f.is_finite())?;
    let reset_at = headers
        .get(reset_k)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_groq_duration_ms)
        .and_then(|ms| {
            Utc.timestamp_millis_opt(chrono::Utc::now().timestamp_millis() + ms as i64)
                .single()
        })
        .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
        .unwrap_or(Value::Null);
    Some(json!({
        "used": (limit - rem).max(0.0),
        "total": limit,
        "resetAt": reset_at,
        "unlimited": false,
    }))
}

async fn fetch_groq_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "Groq API key not available. Add a key to view usage." });
    };
    let url = usage_url_from_registry("groq", "url", "https://api.groq.com/openai/v1/models");
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Groq HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Groq error: {e}") }),
        Err(_) => return json!({ "message": "Groq usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "plan": "Groq", "message": "Groq authentication failed. Check the API key." });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return json!({ "plan": "Groq", "message": format!("Groq usage API error ({st}){tail}") });
    }
    let resp_headers = resp.headers().clone();
    let _ = resp.bytes().await;
    let reqs = groq_rate_limit_quota(
        &resp_headers,
        "x-ratelimit-limit-requests",
        "x-ratelimit-remaining-requests",
        "x-ratelimit-reset-requests",
    );
    let toks = groq_rate_limit_quota(
        &resp_headers,
        "x-ratelimit-limit-tokens",
        "x-ratelimit-remaining-tokens",
        "x-ratelimit-reset-tokens",
    );
    if reqs.is_none() && toks.is_none() {
        return json!({
            "plan": "Groq",
            "message": "Groq connected. No rate-limit data reported for this key yet.",
            "quotas": {},
        });
    }
    let mut quotas = Map::new();
    if let Some(r) = reqs {
        quotas.insert("Requests".into(), r);
    }
    if let Some(t) = toks {
        quotas.insert("Tokens".into(), t);
    }
    json!({ "plan": "Groq", "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 19. Zed (`open-sse/services/usage/zed.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn format_zed_plan_label(raw: Option<&str>) -> String {
    let s = raw.map(str::trim).unwrap_or("");
    if s.is_empty() {
        return "Zed".to_string();
    }
    match s.to_ascii_lowercase().as_str() {
        "zed_free" => "Zed Free".into(),
        "zed_pro" => "Zed Pro".into(),
        "zed_pro_trial" => "Zed Pro Trial".into(),
        "zed_student" => "Zed Student".into(),
        "zed_business" => "Zed Business".into(),
        _ => title_case_words(s),
    }
}

fn parse_zed_usage_limit(limit: Option<&Value>) -> (bool, f64) {
    let Some(v) = limit else {
        return (false, 0.0);
    };
    match v {
        Value::String(s) => {
            let t = s.trim();
            if t == "unlimited" {
                (true, 0.0)
            } else {
                (
                    false,
                    t.parse::<f64>()
                        .ok()
                        .filter(|f| f.is_finite())
                        .unwrap_or(0.0)
                        .max(0.0),
                )
            }
        }
        Value::Number(n) => (
            false,
            n.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0).max(0.0),
        ),
        Value::Object(map) => {
            if map.get("unlimited").and_then(Value::as_bool) == Some(true) {
                return (true, 0.0);
            }
            let limited = map.get("limited").or_else(|| map.get("Limited"));
            (false, to_finite_f64(limited, 0.0).max(0.0))
        }
        _ => (false, 0.0),
    }
}

fn make_zed_quota_row(
    used_raw: Option<&Value>,
    limit_raw: Option<&Value>,
    reset_at: Value,
) -> Value {
    let used = to_finite_f64(used_raw, 0.0).max(0.0);
    let (unlimited, total) = parse_zed_usage_limit(limit_raw);
    if unlimited {
        return json!({
            "used": used,
            "total": 0,
            "remainingPercentage": 100,
            "resetAt": reset_at,
            "unlimited": true,
        });
    }
    if total <= 0.0 {
        return json!({
            "used": used,
            "total": 0,
            "remainingPercentage": 0,
            "resetAt": reset_at,
            "unlimited": false,
        });
    }
    let clamped = used.min(total);
    let remaining = (total - clamped).max(0.0);
    json!({
        "used": clamped,
        "total": total,
        "remainingPercentage": (remaining / total) * 100.0,
        "resetAt": reset_at,
        "unlimited": false,
    })
}

pub(crate) fn parse_zed_authenticated_user_usage(user_info: &Value) -> Value {
    let plan_obj = user_info.get("plan").and_then(Value::as_object);
    let plan_id = plan_obj
        .and_then(|p| {
            p.get("plan_v3")
                .or_else(|| p.get("plan_v2"))
                .or_else(|| p.get("plan"))
        })
        .or_else(|| user_info.get("plan_v3"))
        .and_then(Value::as_str);
    let reset_at = parse_reset_time(plan_obj.and_then(|p| {
        p.get("subscription_period")
            .and_then(|s| s.get("ended_at"))
            .or_else(|| p.get("subscriptionPeriod").and_then(|s| s.get("endedAt")))
    }));
    let usage = plan_obj
        .and_then(|p| p.get("usage"))
        .and_then(Value::as_object);
    let mut quotas = Map::new();

    if let Some(ep) = usage
        .and_then(|u| {
            u.get("edit_predictions")
                .or_else(|| u.get("editPredictions"))
        })
        .filter(|v| v.is_object())
    {
        quotas.insert(
            "Edit Predictions".into(),
            make_zed_quota_row(ep.get("used"), ep.get("limit"), reset_at.clone()),
        );
    }

    let mut token_billing_note: Option<&str> = None;
    if let Some(mr) = usage
        .and_then(|u| u.get("model_requests").or_else(|| u.get("modelRequests")))
        .filter(|v| v.is_object())
    {
        let limit_raw = mr.get("limit").or(Some(mr));
        let (unlim, total) = parse_zed_usage_limit(limit_raw);
        if unlim || total > 0.0 {
            quotas.insert(
                "Hosted Model Requests".into(),
                make_zed_quota_row(mr.get("used"), limit_raw, reset_at.clone()),
            );
        } else {
            token_billing_note = Some(
                "Hosted AI models are billed per token (not request count). Edit Predictions are tracked below. Token spend is on dashboard.zed.dev.",
            );
        }
    }

    let mut plan_label = format_zed_plan_label(plan_id);
    let trial_started = plan_obj.is_some_and(|p| {
        p.get("trial_started_at").is_some_and(|v| !v.is_null())
            || p.get("trialStartedAt").is_some_and(|v| !v.is_null())
    });
    if trial_started && !plan_label.to_ascii_lowercase().contains("trial") {
        plan_label.push_str(" (Trial active)");
    }
    let overdue = plan_obj.is_some_and(|p| {
        p.get("has_overdue_invoices").and_then(Value::as_bool) == Some(true)
            || p.get("hasOverdueInvoices").and_then(Value::as_bool) == Some(true)
    });
    let message = if overdue {
        Some("This Zed account has overdue invoices. Usage may be blocked until billing is resolved.")
    } else {
        token_billing_note
    };
    json!({
        "plan": plan_label,
        "quotas": Value::Object(quotas),
        "message": message,
        "hasOverdueInvoices": overdue,
        "trialStarted": trial_started,
        "planId": plan_id,
        "resetAt": reset_at,
    })
}

async fn fetch_zed_usage(state: &AppState, creds: &Credentials) -> Value {
    let auth_header = match build_zed_user_auth_header(creds) {
        Ok(h) => h,
        Err(_) => {
            if creds.access_token_str().is_none() {
                return json!({ "message": "Zed access token not available. Re-connect Zed to view quota." });
            }
            return json!({ "message": "Zed credential is missing user id. Re-connect Zed to view quota." });
        }
    };
    let url = format!("{ZED_CLOUD_BASE_URL}/client/users/me");
    let mut hdrs = IndexMap::new();
    hdrs.insert("Accept".into(), "application/json".into());
    hdrs.insert("Authorization".into(), auth_header);
    if let Some(sys_id) = creds.psd_str("systemId").filter(|s| !s.is_empty()) {
        hdrs.insert(ZED_HEADER_SYSTEM_ID.into(), sys_id.to_string());
    }
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Zed error: Failed to fetch quota" });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Zed error: {e}") }),
        Err(_) => return json!({ "message": "Zed error: request timed out" }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "message": "Zed authentication failed. Sign in again from the dashboard or Zed editor." });
    }
    if !resp.status().is_success() {
        return json!({ "message": format!("Zed error: HTTP {st}") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    parse_zed_authenticated_user_usage(&data)
}

// ─────────────────────────────────────────────────────────────────────────────
// 20. Xiaomi MiMo (`open-sse/services/usage/xiaomi-mimo.js` + `mimoAccount.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn format_xiaomi_mimo_weekly(
    percent: f64,
    reset_at_num: Option<i64>,
    reset_date: Option<&str>,
) -> Value {
    let remaining = percent.round().clamp(0.0, 100.0) as i64;
    let used = 100 - remaining;
    let reset_at = if let Some(ts) = reset_at_num.filter(|&v| v > 0) {
        let ms = if ts < 1_000_000_000_000 {
            ts * 1000
        } else {
            ts
        };
        Utc.timestamp_millis_opt(ms)
            .single()
            .map(|d| json!(d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()))
            .unwrap_or(Value::Null)
    } else if let Some(rd) = reset_date {
        parse_reset_time(Some(&json!(format!("{rd}T00:00:00Z"))))
    } else {
        Value::Null
    };
    json!({
        "plan": "Xiaomi MiMo Desktop",
        "quotas": {
            "Weekly": {
                "used": used,
                "total": 100,
                "remainingPercentage": remaining,
                "resetAt": reset_at,
                "unlimited": false,
            }
        }
    })
}

async fn fetch_xiaomi_mimo_usage(state: &AppState, creds: &Credentials) -> Value {
    // 1. Primary path: 2-phase Xiaomi SSO account cookie -> `{mimo-server}/api/user/usage`
    if let Some(cookie) = get_mimo_account_cookie(&state.http, creds).await {
        let base = resolve_mimo_server_base(&creds.provider_specific_data);
        let url = format!("{base}/api/user/usage");
        let mut hdrs = IndexMap::new();
        hdrs.insert("User-Agent".into(), MIMO_API_UA.into());
        hdrs.insert("Cookie".into(), cookie);
        hdrs.insert("Accept".into(), "application/json".into());
        let target = apply_relay_url(&url, &mut hdrs, creds);
        if let Ok(client) = state.http.client_for(&target, Some(creds)) {
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client.get(&target).headers(to_header_map(&hdrs)).send(),
            )
            .await
            {
                if resp.status().is_success() {
                    if let Ok(data) = resp.json::<Value>().await {
                        if data.get("code").and_then(Value::as_i64) == Some(0) {
                            if let Some(inner) = data.get("data").and_then(Value::as_object) {
                                if let Some(pct) = to_opt_finite_f64(inner.get("percent")) {
                                    return format_xiaomi_mimo_weekly(
                                        pct,
                                        inner.get("resetAt").and_then(Value::as_i64),
                                        inner.get("resetDate").and_then(Value::as_str),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Fallback: sk- key probe (usually 401 -> clear message explaining SSO requirement)
    let Some(key) = creds
        .access_token_str()
        .or_else(|| creds.api_key_str())
        .or_else(|| creds.psd_str("apiKey"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "Xiaomi MiMo Desktop not connected. Add credentials to view usage." });
    };
    let url = "https://aistudio.xiaomimimo.com/open-apis/v1/user/usage";
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {key}"));
    hdrs.insert("X-Mimo-Source".into(), "mimocode-cli".into());
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Xiaomi MiMo Desktop HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Xiaomi MiMo Desktop usage error: {e}") }),
        Err(_) => return json!({ "message": "Xiaomi MiMo Desktop usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 {
        return json!({
            "plan": "Xiaomi MiMo Desktop",
            "message": "Weekly quota requires Xiaomi account session. API key alone is insufficient.",
        });
    }
    if !resp.status().is_success() {
        return json!({ "plan": "Xiaomi MiMo Desktop", "message": format!("Usage API error ({st})") });
    }
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if data.get("code").and_then(Value::as_i64) != Some(0) || data.get("data").is_none() {
        return json!({ "plan": "Xiaomi MiMo Desktop", "message": "Usage endpoint returned unexpected response." });
    }
    let Some(pct) = to_opt_finite_f64(data.pointer("/data/percent")) else {
        return json!({ "plan": "Xiaomi MiMo Desktop", "message": "Usage data missing percent field." });
    };
    format_xiaomi_mimo_weekly(
        pct,
        data.pointer("/data/resetAt").and_then(Value::as_i64),
        data.pointer("/data/resetDate").and_then(Value::as_str),
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 21. CommandCode (`open-sse/services/usage/commandcode.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn commandcode_plan_info(raw: Option<&str>) -> (String, f64) {
    let Some(r) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return ("Command Code".into(), 0.0);
    };
    let lower = r.to_ascii_lowercase();
    let norm = match lower.as_str() {
        "go" => "individual-go",
        "go-v1" => "individual-go-v1",
        "goat" => "individual-goat",
        "pro" => "individual-pro",
        "provider" => "individual-provider",
        "max" => "individual-max",
        "ultra" => "individual-ultra",
        other => other,
    };
    match norm {
        "individual-go" | "individual-go-v1" => ("Go".into(), 10.0),
        "individual-goat" => ("GOAT".into(), 70.0),
        "individual-pro" => ("Pro".into(), 30.0),
        "individual-pro-v1" => ("Pro".into(), 80.0),
        "individual-provider" => ("Provider".into(), 15.0),
        "individual-max" => ("Max".into(), 150.0),
        "individual-ultra" => ("Ultra".into(), 300.0),
        "teams-pro" => ("Teams Pro".into(), 40.0),
        _ => (r.to_string(), 0.0),
    }
}

fn commandcode_window_quota(win: Option<&Value>, label: &str) -> Option<Value> {
    let obj = win?.as_object()?;
    let used = to_finite_f64(obj.get("used"), 0.0);
    let total = to_finite_f64(obj.get("cap"), 0.0);
    if total <= 0.0 && used <= 0.0 {
        return None;
    }
    let reset_raw = obj.get("resetAt");
    let empty_msg = if used == 0.0 && reset_raw.is_none_or(Value::is_null) {
        json!("No usage in this window")
    } else {
        Value::Null
    };
    Some(json!({
        "name": label,
        "used": used,
        "total": total,
        "percentage": if total > 0.0 { ((used / total) * 100.0).round() as i64 } else { 0 },
        "colorPercentage": if total > 0.0 { (((total - used) / total) * 100.0).round() as i64 } else { 100 },
        "percentageIsUsed": true,
        "remaining": (total - used).max(0.0),
        "unlimited": false,
        "resetAt": parse_reset_time(reset_raw),
        "emptyMessage": empty_msg,
    }))
}

async fn fetch_commandcode_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "Command Code API key not available. Add a key to view usage." });
    };
    let base = std::env::var("COMMAND_CODE_API_BASE_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "https://api.commandcode.ai".to_string());
    let base = base.trim_end_matches('/');
    let base_hdrs = build_commandcode_headers(Some(api_key), None, Some("application/json"));

    let get_route = |route: String| {
        let mut hdrs = base_hdrs.clone();
        let url = format!("{base}{route}");
        let target = apply_relay_url(&url, &mut hdrs, creds);
        let http = state.http.clone();
        let c = creds.clone();
        async move {
            let client = http.client_for(&target, Some(&c))?;
            tokio::time::timeout(
                Duration::from_secs(12),
                client.get(&target).headers(to_header_map(&hdrs)).send(),
            )
            .await
            .map_err(|_| "timed out".to_string())?
            .map_err(|e| e.to_string())
        }
    };

    let whoami_res = match get_route("/alpha/whoami?limits=1".into()).await {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Command Code error: {e}") }),
    };
    let wst = whoami_res.status().as_u16();
    if wst == 401 || wst == 403 {
        return json!({ "plan": "Command Code", "message": "Command Code authentication failed. Check the API key." });
    }
    if !whoami_res.status().is_success() {
        return json!({ "plan": "Command Code", "message": format!("Command Code usage API error ({wst})") });
    }
    let whoami: Value = whoami_res.json().await.unwrap_or_else(|_| json!({}));
    let org_qs = whoami
        .pointer("/org/id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|id| format!("?orgId={}", js_encode_uri_component(id)))
        .unwrap_or_default();

    let (cred_res, subs_res) = tokio::join!(
        get_route(format!("/alpha/billing/credits{org_qs}")),
        get_route(format!("/alpha/billing/subscriptions{org_qs}")),
    );
    let (cred_resp, subs_resp) = match (cred_res, subs_res) {
        (Ok(c), Ok(s)) => (c, s),
        (Err(e), _) | (_, Err(e)) => {
            return json!({ "message": format!("Command Code error: {e}") })
        }
    };
    let cst = cred_resp.status().as_u16();
    let sst = subs_resp.status().as_u16();
    if matches!(cst, 401 | 403) || matches!(sst, 401 | 403) {
        return json!({ "plan": "Command Code", "message": "Command Code authentication failed. Check the API key." });
    }
    if !cred_resp.status().is_success() {
        return json!({ "plan": "Command Code", "message": format!("Command Code credits API error ({cst})") });
    }
    if !subs_resp.status().is_success() {
        return json!({ "plan": "Command Code", "message": format!("Command Code subscriptions API error ({sst})") });
    }
    let credits_body: Value = cred_resp.json().await.unwrap_or_else(|_| json!({}));
    let subs_body: Value = subs_resp.json().await.unwrap_or_else(|_| json!({}));
    let (plan, cap) =
        commandcode_plan_info(subs_body.pointer("/data/planId").and_then(Value::as_str));
    let c = credits_body.get("credits");
    let remaining = to_finite_f64(c.and_then(|v| v.get("monthlyCredits")), 0.0)
        + to_finite_f64(c.and_then(|v| v.get("purchasedCredits")), 0.0)
        + to_finite_f64(c.and_then(|v| v.get("freeCredits")), 0.0);
    let used = if cap > 0.0 {
        (cap - remaining).max(0.0)
    } else {
        0.0
    };
    let total = if cap > 0.0 { cap } else { remaining };

    let mut quotas = Map::new();
    quotas.insert(
        "Credits".into(),
        json!({
            "name": "Monthly",
            "used": used,
            "total": total,
            "percentage": if cap > 0.0 { ((used / cap) * 100.0).round() as i64 } else { 0 },
            "colorPercentage": if cap > 0.0 { ((remaining / cap) * 100.0).round() as i64 } else { 100 },
            "percentageIsUsed": true,
            "remaining": remaining,
            "unlimited": cap <= 0.0,
            "resetAt": parse_reset_time(subs_body.pointer("/data/currentPeriodEnd")),
        }),
    );
    if let Some(fh) = commandcode_window_quota(
        credits_body.pointer("/windowLimits/fiveHour"),
        "5-hour limit",
    ) {
        quotas.insert("Session (5h)".into(), fh);
    }
    if let Some(wk) =
        commandcode_window_quota(credits_body.pointer("/windowLimits/weekly"), "Weekly limit")
    {
        quotas.insert("Weekly".into(), wk);
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 22. Synthetic (`open-sse/services/usage/synthetic.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_synthetic_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(api_key) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "Synthetic API key not available. Add a key to view usage." });
    };
    let url = usage_url_from_registry("synthetic", "url", "https://api.synthetic.new/v2/quotas");
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "plan": "Synthetic", "message": "Synthetic HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json!({ "plan": "Synthetic", "message": format!("Synthetic error: {e}") })
        }
        Err(_) => return json!({ "plan": "Synthetic", "message": "Synthetic request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "plan": "Synthetic", "message": "Synthetic authentication failed. Check the API key." });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return json!({ "plan": "Synthetic", "message": format!("Synthetic quotas API error ({st}){tail}") });
    }
    let Ok(data) = resp.json::<Value>().await else {
        return json!({ "plan": "Synthetic", "message": "Synthetic quotas response was not JSON." });
    };
    let count_quota = |b: Option<&Value>| -> Option<Value> {
        let obj = b?.as_object()?;
        let total = to_finite_f64(obj.get("limit"), 0.0);
        if total <= 0.0 {
            return None;
        }
        let used = to_finite_f64(obj.get("requests"), 0.0).clamp(0.0, total);
        Some(json!({
            "used": used,
            "total": total,
            "remainingPercentage": (((total - used) / total) * 100.0).round() as i64,
            "resetAt": parse_reset_time(obj.get("renewsAt")),
            "unlimited": false,
        }))
    };
    let mut quotas = Map::new();
    if let Some(q) = count_quota(data.get("subscription")) {
        quotas.insert("Subscription".into(), q);
    }
    if let Some(q) = count_quota(data.pointer("/search/hourly")) {
        quotas.insert("Search (hourly)".into(), q);
    }
    if let Some(wk) = data.get("planWeeklyLimit").and_then(Value::as_object) {
        if let Some(raw_pct) = to_opt_finite_f64(wk.get("percentRemaining")) {
            let rem = raw_pct.clamp(0.0, 100.0);
            quotas.insert(
                "Weekly".into(),
                json!({
                    "used": round2(100.0 - rem),
                    "total": 100,
                    "remainingPercentage": rem,
                    "resetAt": parse_reset_time(wk.get("nextRegenAt")),
                    "unlimited": false,
                }),
            );
        }
    }
    if quotas.is_empty() {
        return json!({
            "plan": "Synthetic",
            "message": "Synthetic connected. No quota data reported for this key.",
            "quotas": {},
        });
    }
    json!({ "plan": "Synthetic", "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 23. DeepRelay (`open-sse/services/usage/deeprelay.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_deeprelay_usage(state: &AppState, creds: &Credentials) -> Value {
    const PLAN: &str = "DeepRelay";
    let Some(api_key) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "DeepRelay API key not available. Add a key to view usage." });
    };
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(
        "https://api.deeprelay.ai/v1/billing/balance",
        &mut hdrs,
        creds,
    );
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "DeepRelay HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("DeepRelay error: {e}") }),
        Err(_) => return json!({ "message": "DeepRelay balance request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 {
        return json!({ "plan": PLAN, "message": "DeepRelay authentication failed. Check the API key." });
    }
    if st == 403 {
        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let code = body
            .pointer("/error/code")
            .or_else(|| body.pointer("/error/type"))
            .or_else(|| body.get("code"))
            .and_then(Value::as_str);
        let msg = if code == Some("insufficient_scope") {
            "DeepRelay key is missing the billing:read scope needed to read the wallet."
        } else {
            "DeepRelay access forbidden for this API key."
        };
        return json!({ "plan": PLAN, "message": msg });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return json!({ "plan": PLAN, "message": format!("DeepRelay balance API error ({st}){tail}") });
    }
    let Ok(balance) = resp.json::<Value>().await else {
        return json!({ "plan": PLAN, "message": "DeepRelay balance response was not JSON." });
    };
    let dollars = to_opt_finite_f64(balance.get("balance_dollars"))
        .unwrap_or_else(|| to_finite_f64(balance.get("balance_cents"), 0.0).round() / 100.0);
    let mut quotas = Map::new();
    quotas.insert(
        "Balance ($)".into(),
        json!({
            "used": 0,
            "total": round2(dollars).max(0.0),
            "remainingPercentage": if dollars > 0.0 { 100 } else { 0 },
            "resetAt": Value::Null,
            "unlimited": false,
            "unit": "USD",
        }),
    );
    let burn_per_hour = to_finite_f64(balance.get("burn_cents_per_hour"), 0.0).round() / 100.0;
    if burn_per_hour > 0.0 {
        quotas.insert(
            "Burn rate ($/h)".into(),
            json!({
                "used": burn_per_hour,
                "total": 0,
                "remainingPercentage": 100,
                "resetAt": Value::Null,
                "unlimited": true,
                "unit": "USD",
            }),
        );
    }

    // Best-effort 5s spend history
    let mut u_hdrs = IndexMap::new();
    u_hdrs.insert("Authorization".into(), format!("Bearer {api_key}"));
    u_hdrs.insert("Accept".into(), "application/json".into());
    let u_target = apply_relay_url(
        "https://api.deeprelay.ai/v1/usage?bucket=day",
        &mut u_hdrs,
        creds,
    );
    if let Ok(u_client) = state.http.client_for(&u_target, Some(creds)) {
        if let Ok(Ok(u_resp)) = tokio::time::timeout(
            Duration::from_secs(5),
            u_client
                .get(&u_target)
                .headers(to_header_map(&u_hdrs))
                .send(),
        )
        .await
        {
            if u_resp.status().is_success() {
                if let Ok(u_body) = u_resp.json::<Value>().await {
                    if let Some(rows) = u_body.get("data").and_then(Value::as_array) {
                        if !rows.is_empty() {
                            let mut total_cents = 0.0f64;
                            let mut earliest: Option<String> = None;
                            for row in rows {
                                total_cents += to_finite_f64(row.get("cost_cents"), 0.0);
                                if let Some(bs) = parse_reset_time(row.get("bucket_start")).as_str()
                                {
                                    if earliest.as_deref().is_none_or(|e| bs < e) {
                                        earliest = Some(bs.to_string());
                                    }
                                }
                            }
                            quotas.insert(
                                "Spend (30d)".into(),
                                json!({
                                    "used": total_cents.round() / 100.0,
                                    "total": 0,
                                    "remainingPercentage": 100,
                                    "resetAt": Value::Null,
                                    "unlimited": true,
                                    "unit": "USD",
                                    "windowStart": earliest,
                                }),
                            );
                        }
                    }
                }
            }
        }
    }
    json!({ "plan": PLAN, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 24. OpenDesign Go (`open-sse/services/usage/opendesign.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn parse_credits_u128(v: Option<&Value>) -> Option<u128> {
    match v? {
        Value::Number(n) => n.as_u64().map(u128::from),
        Value::String(s) => {
            let t = s.trim();
            if !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()) {
                t.parse::<u128>().ok()
            } else {
                None
            }
        }
        _ => None,
    }
}

fn opendesign_remaining_pct(used: u128, limit: u128) -> Option<f64> {
    if limit == 0 {
        return None;
    }
    let remaining = limit.saturating_sub(used.min(limit));
    let scaled = remaining.saturating_mul(1_000_000_000) / limit;
    let ratio = (scaled as f64) / 10_000_000.0;
    Some(ratio.clamp(0.0, 100.0))
}

async fn opendesign_get_json(
    state: &AppState,
    url: &str,
    control_key: &str,
    workspace_id: Option<&str>,
    creds: &Credentials,
) -> Result<Value, String> {
    let mut hdrs = IndexMap::new();
    hdrs.insert(
        "Authorization".into(),
        format!("Bearer {}", control_key.trim()),
    );
    hdrs.insert("accept".into(), "application/json".into());
    if let Some(ws) = workspace_id {
        hdrs.insert("x-vela-workspace-id".into(), ws.to_string());
    }
    let target = apply_relay_url(url, &mut hdrs, creds);
    let client = state.http.client_for(&target, Some(creds))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    .map_err(|_| "request timed out".to_string())?
    .map_err(|e| e.to_string())?;
    let st = resp.status().as_u16();
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return Err(format!("HTTP {st}{tail}"));
    }
    resp.json::<Value>()
        .await
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| "response was not JSON".to_string())
}

async fn fetch_opendesign_usage(state: &AppState, creds: &Credentials) -> Value {
    const PLAN: &str = "OpenDesign Go";
    const API_BASE: &str = "https://amr-api.open-design.ai/api/v1";
    let Some(control_key) = creds
        .psd_str("opendesignControlKey")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({
            "plan": PLAN,
            "message": "OpenDesign Go: control key not configured. Add the Control Key (vela_ctrl_...) from the quota card, or reconnect the provider with OpenDesign Sign-in; the runtime key sk-amr cannot read quota.",
        });
    };

    let workspace_id = if let Some(pinned) = creds
        .psd_str("opendesignWorkspaceId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        pinned.to_string()
    } else {
        match opendesign_get_json(
            state,
            &format!("{API_BASE}/workspaces"),
            control_key,
            None,
            creds,
        )
        .await
        {
            Ok(body) => {
                let ids: Vec<String> = body
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|i| {
                                i.get("workspaceId")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    return json!({
                        "plan": PLAN,
                        "message": "Unable to resolve the OpenDesign workspace: no workspace found for this Control Key. Check the Control Key (vela_ctrl_...) or set workspaceId manually.",
                    });
                }
                if ids.len() > 1 {
                    return json!({
                        "plan": PLAN,
                        "message": format!("Unable to resolve the OpenDesign workspace: This Control Key sees {} workspaces ({}). Pick the account's workspace in the provider settings (providerSpecificData.opendesignWorkspaceId) so another workspace's quota is not shown here.. Check the Control Key (vela_ctrl_...) or set workspaceId manually.", ids.len(), ids.join(", ")),
                    });
                }
                ids.into_iter().next().unwrap_or_default()
            }
            Err(e) => {
                return json!({
                    "plan": PLAN,
                    "message": format!("Unable to resolve the OpenDesign workspace: {e}. Check the Control Key (vela_ctrl_...) or set workspaceId manually."),
                });
            }
        }
    };

    let encoded_ws = js_encode_uri_component(&workspace_id);
    let preflight_url = format!("{API_BASE}/workspaces/{encoded_ws}/billing/preflight");
    let balance_url = format!("{API_BASE}/workspaces/{encoded_ws}/wallet/balance");
    let (pre_res, bal_res) = tokio::join!(
        opendesign_get_json(
            state,
            &preflight_url,
            control_key,
            Some(&workspace_id),
            creds
        ),
        opendesign_get_json(state, &balance_url, control_key, Some(&workspace_id), creds),
    );

    let ws_matches = |body: &Value| {
        body.get("workspaceId")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim() == workspace_id)
    };

    let mut quotas = Map::new();
    let mut errors: Vec<String> = Vec::new();
    match pre_res {
        Err(e) => errors.push(format!("preflight: {e}")),
        Ok(body) if !ws_matches(&body) => errors.push("preflight: workspaceId mismatch".into()),
        Ok(body) => {
            if body
                .pointer("/codingPlan/eligible")
                .and_then(Value::as_bool)
                != Some(false)
            {
                if let Some(windows) = body
                    .pointer("/codingPlan/windows")
                    .and_then(Value::as_array)
                {
                    for (dur, name) in [(18_000i64, "Session (5h)"), (604_800i64, "Weekly (7d)")] {
                        if let Some(w) = windows
                            .iter()
                            .find(|w| to_finite_f64(w.get("durationSeconds"), -1.0) as i64 == dur)
                        {
                            if let (Some(u), Some(l)) = (
                                parse_credits_u128(w.get("usedCredits")),
                                parse_credits_u128(w.get("limitCredits")).filter(|&v| v > 0),
                            ) {
                                if let Some(rem_pct) = opendesign_remaining_pct(u, l) {
                                    quotas.insert(
                                        name.into(),
                                        json!({
                                            "used": u as f64,
                                            "total": l as f64,
                                            "remainingPercentage": round2(rem_pct),
                                            "resetAt": parse_reset_time(w.get("resetsAt")),
                                            "unlimited": false,
                                        }),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    match bal_res {
        Err(e) => errors.push(format!("wallet: {e}")),
        Ok(body) if !ws_matches(&body) => errors.push("wallet: workspaceId mismatch".into()),
        Ok(body) => {
            if let Some(raw) = body
                .get("balanceUsd")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(dollars) = raw.parse::<f64>() {
                    if dollars.is_finite() && dollars >= 0.0 {
                        quotas.insert(
                            "Balance ($)".into(),
                            json!({
                                "used": 0,
                                "total": round2(dollars),
                                "remainingPercentage": 100,
                                "resetAt": Value::Null,
                                "unlimited": false,
                                "unit": "USD",
                            }),
                        );
                    }
                }
            }
        }
    }

    if quotas.is_empty() && errors.len() >= 2 {
        return json!({
            "plan": PLAN,
            "message": format!("Could not read OpenDesign Go quota — {}", errors.join("; ")),
        });
    }
    if quotas.is_empty() {
        let tail = if errors.is_empty() {
            String::new()
        } else {
            format!(" ({})", errors.join("; "))
        };
        return json!({
            "plan": PLAN,
            "message": format!("OpenDesign Go is connected but this account reports no quota{tail}."),
            "quotas": {},
        });
    }
    json!({ "plan": PLAN, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 25. Cursor (`open-sse/services/usage/cursor.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_cursor_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds
        .access_token_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "Cursor access token not available. Reconnect Cursor to view quota." });
    };
    let machine_id = creds.psd_str("machineId");
    let period_url = usage_url_from_registry(
        "cursor",
        "url",
        "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage",
    );
    let plan_info_url = usage_url_from_registry(
        "cursor",
        "planInfoUrl",
        "https://api2.cursor.sh/aiserver.v1.DashboardService/GetPlanInfo",
    );
    let auth_usage_url = usage_url_from_registry(
        "cursor",
        "authUsageUrl",
        "https://api2.cursor.sh/auth/usage",
    );

    let post_connect_json = |url: &str| {
        let hdrs_res = build_cursor_headers(token, machine_id, true).map(|mut h| {
            h.insert("content-type".into(), "application/json".into());
            h.insert("accept".into(), "application/json".into());
            h
        });
        let http = state.http.clone();
        let c = creds.clone();
        let url_owned = url.to_string();
        async move {
            let mut hdrs = hdrs_res.map_err(|e| e.to_string())?;
            let target = apply_relay_url(&url_owned, &mut hdrs, &c);
            let client = http.client_for(&target, Some(&c))?;
            tokio::time::timeout(
                Duration::from_secs(12),
                client
                    .post(&target)
                    .headers(to_header_map(&hdrs))
                    .body("{}")
                    .send(),
            )
            .await
            .map_err(|_| "Cursor request timed out".to_string())?
            .map_err(|e| e.to_string())
        }
    };

    let period_resp = match post_connect_json(&period_url).await {
        Ok(r) => r,
        Err(e) => return json!({ "message": format!("Cursor error: {e}") }),
    };
    let p_status = period_resp.status().as_u16();
    if p_status == 401 || p_status == 403 {
        return json!({
            "plan": "Cursor",
            "message": "Cursor authentication failed. Reconnect the Cursor provider.",
        });
    }

    let mut quotas = Map::new();
    let mut period_data: Option<Value> = None;
    let mut period_err_text = String::new();
    let period_ok = period_resp.status().is_success();
    if period_ok {
        if let Ok(data) = period_resp.json::<Value>().await {
            let reset_at = parse_reset_time(data.get("billingCycleEnd"));
            if let Some(pu) = data.get("planUsage").and_then(Value::as_object) {
                let limit_cents = to_finite_f64(pu.get("limit"), 0.0);
                let used_cents = to_finite_f64(
                    pu.get("includedSpend").or_else(|| pu.get("totalSpend")),
                    0.0,
                );
                let rem_cents =
                    to_finite_f64(pu.get("remaining"), (limit_cents - used_cents).max(0.0));
                if limit_cents > 0.0 {
                    let total = round2(limit_cents / 100.0);
                    let used = round2(used_cents / 100.0);
                    let rem_usd = round2(rem_cents / 100.0);
                    let rem_pct = to_opt_finite_f64(pu.get("totalPercentUsed"))
                        .map(|p| (100.0 - p.clamp(0.0, 100.0)).max(0.0))
                        .unwrap_or_else(|| {
                            if total > 0.0 {
                                (rem_usd / total) * 100.0
                            } else {
                                0.0
                            }
                        });
                    quotas.insert(
                        "Plan (USD)".into(),
                        json!({
                            "used": used,
                            "total": total,
                            "remainingPercentage": rem_pct,
                            "resetAt": reset_at,
                        }),
                    );
                } else if let Some(tp) = to_opt_finite_f64(pu.get("totalPercentUsed")) {
                    quotas.insert(
                        "Included usage".into(),
                        json!({
                            "used": tp,
                            "total": 100,
                            "remainingPercentage": (100.0 - tp.clamp(0.0, 100.0)).max(0.0),
                            "resetAt": reset_at,
                        }),
                    );
                }
                if let Some(ap) = to_opt_finite_f64(pu.get("autoPercentUsed")) {
                    quotas.insert(
                        "Auto models (%)".into(),
                        json!({
                            "used": ap,
                            "total": 100,
                            "remainingPercentage": (100.0 - ap.clamp(0.0, 100.0)).max(0.0),
                            "resetAt": reset_at,
                        }),
                    );
                }
                if let Some(np) = to_opt_finite_f64(pu.get("apiPercentUsed")) {
                    quotas.insert(
                        "Named models (%)".into(),
                        json!({
                            "used": np,
                            "total": 100,
                            "remainingPercentage": (100.0 - np.clamp(0.0, 100.0)).max(0.0),
                            "resetAt": reset_at,
                        }),
                    );
                }
            }
            if let Some(spend) = data.get("spendLimitUsage").and_then(Value::as_object) {
                let ind_limit = to_finite_f64(spend.get("individualLimit"), 0.0);
                let pool_limit = to_finite_f64(spend.get("pooledLimit"), 0.0);
                if ind_limit > 0.0 {
                    let ind_used = to_finite_f64(spend.get("individualUsed"), 0.0);
                    let ind_rem = to_finite_f64(
                        spend.get("individualRemaining"),
                        (ind_limit - ind_used).max(0.0),
                    );
                    let total = round2(ind_limit / 100.0);
                    quotas.insert(
                        "On-demand (USD)".into(),
                        json!({
                            "used": round2(ind_used / 100.0),
                            "total": total,
                            "remainingPercentage": if total > 0.0 { (round2(ind_rem / 100.0) / total) * 100.0 } else { 0.0 },
                            "resetAt": reset_at,
                        }),
                    );
                } else if pool_limit > 0.0 {
                    let p_used = to_finite_f64(spend.get("pooledUsed"), 0.0);
                    let p_rem =
                        to_finite_f64(spend.get("pooledRemaining"), (pool_limit - p_used).max(0.0));
                    let total = round2(pool_limit / 100.0);
                    quotas.insert(
                        "Team on-demand (USD)".into(),
                        json!({
                            "used": round2(p_used / 100.0),
                            "total": total,
                            "remainingPercentage": if total > 0.0 { (round2(p_rem / 100.0) / total) * 100.0 } else { 0.0 },
                            "resetAt": reset_at,
                        }),
                    );
                }
            }
            period_data = Some(data);
        }
    } else {
        period_err_text = period_resp.text().await.unwrap_or_default();
    }

    if quotas.is_empty() {
        let clean_tok = token.split_once("::").map(|(_, t)| t).unwrap_or(token);
        let mut hdrs = IndexMap::new();
        hdrs.insert("Authorization".into(), format!("Bearer {clean_tok}"));
        hdrs.insert("Accept".into(), "application/json".into());
        let target = apply_relay_url(&auth_usage_url, &mut hdrs, creds);
        if let Ok(client) = state.http.client_for(&target, Some(creds)) {
            if let Ok(Ok(auth_resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client.get(&target).headers(to_header_map(&hdrs)).send(),
            )
            .await
            {
                if auth_resp.status().is_success() {
                    if let Ok(Value::Object(map)) = auth_resp.json::<Value>().await {
                        let reset_at = parse_reset_time(map.get("startOfMonth"));
                        for (k, v) in &map {
                            let Some(bucket) = v.as_object() else {
                                continue;
                            };
                            let total = to_finite_f64(bucket.get("maxRequestUsage"), 0.0);
                            if total <= 0.0 {
                                continue;
                            }
                            let used = to_finite_f64(bucket.get("numRequests"), 0.0);
                            quotas.insert(
                                format!("{k} requests"),
                                json!({
                                    "used": used,
                                    "total": total,
                                    "remainingPercentage": (((total - used) / total) * 100.0).max(0.0),
                                    "resetAt": reset_at,
                                }),
                            );
                        }
                    }
                } else if !period_ok {
                    let tail = if period_err_text.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", truncate_str(&period_err_text, 120))
                    };
                    return json!({
                        "plan": "Cursor",
                        "message": format!("Cursor usage API error ({p_status}){tail}"),
                    });
                }
            }
        }
    }

    if quotas.is_empty() {
        let msg = period_data
            .as_ref()
            .and_then(|d| d.get("displayMessage"))
            .and_then(Value::as_str)
            .unwrap_or("Cursor connected. No quota data returned for this plan.");
        return json!({ "plan": "Cursor", "message": msg });
    }

    let mut plan = "Cursor".to_string();
    if let Ok(plan_resp) = post_connect_json(&plan_info_url).await {
        if plan_resp.status().is_success() {
            if let Ok(pd) = plan_resp.json::<Value>().await {
                if let Some(pname) = pd
                    .pointer("/planInfo/planName")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    plan = format!("Cursor {pname}");
                }
            }
        }
    }
    json!({ "plan": plan, "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 26. Cline & ClinePass (`open-sse/services/usage/clinepass.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn fetch_clinepass_usage(state: &AppState, creds: &Credentials) -> Value {
    let mut hdrs = if let Some(key) = creds.api_key_str().map(str::trim).filter(|s| !s.is_empty()) {
        let mut h = IndexMap::new();
        h.insert("Accept".into(), "application/json".into());
        h.insert("Authorization".into(), format!("Bearer {key}"));
        h
    } else if let Some(tok) = creds
        .access_token_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        build_cline_headers(tok, &[("Accept", "application/json")])
    } else {
        return json!({ "message": "ClinePass access token or API key not available." });
    };

    let url = usage_url_from_registry(
        "clinepass",
        "url",
        "https://api.cline.bot/api/v1/users/me/plan/usage-limits",
    );
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "ClinePass HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("ClinePass usage error: {e}") }),
        Err(_) => return json!({ "message": "ClinePass usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({
            "plan": "ClinePass",
            "message": "ClinePass authentication expired. Please re-authorize.",
        });
    }
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        let tail = if err.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_str(&err, 120))
        };
        return json!({
            "plan": "ClinePass",
            "message": format!("ClinePass usage API error ({st}){tail}"),
        });
    }
    let Ok(body) = resp.json::<Value>().await else {
        return json!({ "message": "ClinePass usage response was not JSON." });
    };
    let limits = body
        .pointer("/data/limits")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut by_type: HashMap<&str, &Value> = HashMap::new();
    for item in limits {
        if let Some(t) = item.get("type").and_then(Value::as_str) {
            if matches!(t, "five_hour" | "weekly" | "monthly") {
                by_type.insert(t, item);
            }
        }
    }
    let mut quotas = Map::new();
    for (t, label) in [
        ("five_hour", "Session (5h)"),
        ("weekly", "Weekly (7d)"),
        ("monthly", "Monthly"),
    ] {
        if let Some(item) = by_type.get(t) {
            let used = to_finite_f64(item.get("percentUsed"), 0.0).clamp(0.0, 100.0);
            quotas.insert(
                label.into(),
                json!({
                    "used": used,
                    "total": 100,
                    "remainingPercentage": (100.0 - used).max(0.0),
                    "resetAt": parse_reset_time(item.get("resetsAt")),
                }),
            );
        }
    }
    if quotas.is_empty() {
        return json!({
            "plan": "ClinePass",
            "message": "ClinePass connected. No usage limits reported for this plan.",
            "quotas": {},
        });
    }
    json!({ "plan": "ClinePass", "quotas": Value::Object(quotas) })
}

// ─────────────────────────────────────────────────────────────────────────────
// 27. Normalized OpenRouter / KiloCode / Trae / Windsurf / Nous / Qwen
// ─────────────────────────────────────────────────────────────────────────────

/// One authenticated `GET` for the OpenRouter usage endpoints, returning `(status, body)`.
async fn openrouter_get(
    state: &AppState,
    creds: &Credentials,
    token: &str,
    url: &str,
) -> Option<(u16, String)> {
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(url, &mut hdrs, creds);
    let client = state.http.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    .ok()?
    .ok()?;
    let status = resp.status().as_u16();
    Some((status, resp.text().await.unwrap_or_default()))
}

/// `getOpenRouterUsage` (`open-sse/services/usage/openrouter.js`): `GET /api/v1/key`, plus
/// `/api/v1/credits` for paid accounts. Each counter becomes its own quota entry.
async fn fetch_openrouter_usage(state: &AppState, creds: &Credentials) -> Value {
    const KEY_URL: &str = "https://openrouter.ai/api/v1/key";
    const CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
    let Some(token) = creds
        .api_key_str()
        .or_else(|| creds.token())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json!({ "message": "OpenRouter API key not available. Add a key to view usage." });
    };

    let Some((status, text)) = openrouter_get(state, creds, token, KEY_URL).await else {
        return json!({
            "plan": "OpenRouter",
            "message": "Unable to fetch OpenRouter usage right now.",
            "quotas": {},
        });
    };
    if status == 401 || status == 403 {
        return json!({
            "plan": "OpenRouter",
            "message": "OpenRouter authentication failed. Check the API key."
        });
    }
    if !(200..300).contains(&status) {
        let err = text.chars().take(120).collect::<String>();
        return json!({
            "plan": "OpenRouter",
            "message": if err.is_empty() {
                format!("OpenRouter usage API error ({status})")
            } else {
                format!("OpenRouter usage API error ({status}): {err}")
            },
        });
    }
    let Ok(key_body) = serde_json::from_str::<Value>(&text) else {
        return json!({ "message": "OpenRouter usage response was not JSON." });
    };
    let Some(key) = key_body.get("data").filter(|d| d.is_object()) else {
        return json!({ "message": "OpenRouter usage response was not JSON." });
    };

    let is_free_tier = key.get("is_free_tier").and_then(Value::as_bool) == Some(true);
    let mut quotas = Map::new();

    if !is_free_tier {
        if let Some((cstatus, ctext)) = openrouter_get(state, creds, token, CREDITS_URL).await {
            if (200..300).contains(&cstatus) {
                if let Ok(cbody) = serde_json::from_str::<Value>(&ctext) {
                    let cd = cbody.get("data").unwrap_or(&cbody);
                    let total = to_opt_finite_f64(
                        cd.get("total_credits")
                            .or_else(|| cd.get("balance"))
                            .or_else(|| cd.get("credit_balance"))
                            .or_else(|| cd.get("limit")),
                    )
                    .unwrap_or(0.0);
                    let used = to_finite_f64(
                        cd.get("total_usage")
                            .or_else(|| cd.get("used"))
                            .or_else(|| cd.get("spent"))
                            .or_else(|| cd.get("usage")),
                        0.0,
                    );
                    quotas.insert(
                        "Credits".into(),
                        json!({
                            "name": "Credits",
                            "unit": "USD",
                            "used": used,
                            "total": total,
                            "resetAt": Value::Null,
                        }),
                    );
                }
            }
        }

        // Effective in-flight budget (`{ limit_usd, spend_usd, remaining_usd, resets_at }`).
        if let Some(budget) = key.get("effective_budget").filter(|b| b.is_object()) {
            quotas.insert(
                "Budget".into(),
                json!({
                    "name": "Budget",
                    "unit": "USD",
                    "used": to_finite_f64(budget.get("spend_usd"), 0.0),
                    "total": to_opt_finite_f64(budget.get("limit_usd")).unwrap_or(0.0),
                    "resetAt": parse_reset_time(budget.get("resets_at")),
                }),
            );
        }
    }

    // Free-model daily request counter, reported for free and paid keys alike.
    if let Some(fr) = key
        .get("free_model_daily_requests")
        .filter(|f| f.is_object())
    {
        let used = to_finite_f64(fr.get("used"), 0.0);
        let limit = to_opt_finite_f64(fr.get("limit")).unwrap_or(0.0);
        quotas.insert(
            "Free requests".into(),
            json!({
                "name": "Free requests",
                "unit": "requests",
                "used": used,
                "total": limit,
                "resetAt": next_utc_midnight(),
            }),
        );
    }

    json!({ "plan": "OpenRouter", "quotas": Value::Object(quotas) })
}

/// Daily reset for OpenRouter free-model credits: next UTC midnight, ISO-8601.
fn next_utc_midnight() -> String {
    let now = Utc::now();
    let tomorrow = now
        .date_naive()
        .succ_opt()
        .unwrap_or_else(|| now.date_naive());
    tomorrow
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

async fn fetch_kilocode_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Kilo Code credential not available." });
    };
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Bearer {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url("https://api.kilo.ai/api/profile", &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Kilo Code HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Kilo Code error: {e}") }),
        Err(_) => return json!({ "message": "Kilo Code usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "plan": "Kilo Code", "message": "Kilo Code authentication expired. Please re-authorize." });
    }
    if !resp.status().is_success() {
        return json!({ "plan": "Kilo Code", "message": format!("Kilo Code profile API error ({st}).") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let balance = to_opt_finite_f64(
        data.get("balance")
            .or_else(|| data.pointer("/user/balance"))
            .or_else(|| data.get("credits")),
    );
    let mut quotas = Map::new();
    if let Some(bal) = balance {
        quotas.insert(
            "Balance ($)".into(),
            json!({
                "used": 0,
                "total": round2(bal.max(0.0)),
                "remainingPercentage": if bal > 0.0 { 100 } else { 0 },
                "resetAt": Value::Null,
                "unlimited": false,
                "isCreditBalance": true,
                "currency": "USD",
            }),
        );
    }
    if quotas.is_empty() {
        return json!({
            "plan": "Kilo Code",
            "message": "Kilo Code connected. Usage tracked per request.",
            "quotas": {},
        });
    }
    json!({ "plan": "Kilo Code", "quotas": Value::Object(quotas) })
}

async fn fetch_trae_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Trae access token not available." });
    };
    let region = creds.psd_str("region").unwrap_or("cn");
    let base = match region {
        "sg" => "https://api.trae.ai",
        "us" => "https://www.trae.ai",
        _ => "https://api.marscode.com",
    };
    let url = format!("{base}/cloudide/api/v3/trae/GetUserInfo");
    let mut hdrs = IndexMap::new();
    hdrs.insert("Authorization".into(), format!("Cloud-IDE-JWT {token}"));
    hdrs.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(&url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json!({ "message": "Trae HTTP client error." });
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(10),
        client.get(&target).headers(to_header_map(&hdrs)).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("Trae error: {e}") }),
        Err(_) => return json!({ "message": "Trae usage request timed out." }),
    };
    let st = resp.status().as_u16();
    if st == 401 || st == 403 {
        return json!({ "plan": "Trae", "message": "Trae authentication expired. Please re-authorize." });
    }
    if !resp.status().is_success() {
        return json!({ "plan": "Trae", "message": format!("Trae user info error ({st}).") });
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let plan = data
        .pointer("/Result/UserType")
        .or_else(|| data.pointer("/data/plan"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Trae");
    json!({
        "plan": plan,
        "message": "Trae connected. Usage tracked per request.",
        "quotas": {},
    })
}

/// Fetch live upstream quota/usage matching `open-sse/services/usage.js` + all 27 `usage/*.js`
/// + `minimaxCodeUsage.js`.
async fn fetch_provider_usage(
    state: &AppState,
    provider: &str,
    creds: &Credentials,
    force: bool,
) -> Value {
    match provider {
        "claude" => fetch_claude_usage(state, creds, force).await,
        "codex" => fetch_codex_usage(state, creds).await,
        "github" => fetch_github_usage(state, creds).await,
        "gemini-cli" => fetch_gemini_cli_usage(state, creds).await,
        "google-ai-plan" => fetch_google_ai_plan_usage(state, creds).await,
        "antigravity" | "antigravity-weekly" => fetch_antigravity_usage(state, creds).await,
        "kiro" => fetch_kiro_usage(state, creds).await,
        "qoder" | "qoder-cn" => fetch_qoder_usage(state, provider, creds).await,
        "iflow" => json!({ "message": "iFlow connected. Usage tracked per request." }),
        "ollama" => fetch_ollama_usage(state, creds).await,
        "glm" | "glmt" | "glm-cn" => fetch_glm_usage(state, provider, creds).await,
        "minimax" | "minimax-cn" => fetch_minimax_usage(state, provider, creds).await,
        "minimax-code" | "minimax-code-global" => {
            fetch_minimax_code_usage(state, provider, creds).await
        }
        "vercel-ai-gateway" => fetch_vercel_ai_gateway_usage(state, creds).await,
        "codebuddy-cn" | "codebuddy-intl" => fetch_codebuddy_usage(state, provider, creds).await,
        "grok-cli" => fetch_grok_cli_usage(state, creds).await,
        "kimi" | "kimi-coding" => fetch_kimi_usage(state, creds).await,
        "opencode-go" | "opencode-zen" | "opencode" => {
            fetch_opencode_usage(state, provider, creds).await
        }
        "deepseek" => fetch_deepseek_usage(state, creds).await,
        "groq" => fetch_groq_usage(state, creds).await,
        "zed" => fetch_zed_usage(state, creds).await,
        "xiaomi-mimo" => fetch_xiaomi_mimo_usage(state, creds).await,
        "commandcode" => fetch_commandcode_usage(state, creds).await,
        "synthetic" => fetch_synthetic_usage(state, creds).await,
        "deeprelay" => fetch_deeprelay_usage(state, creds).await,
        "opendesign-go" | "opendesign" => fetch_opendesign_usage(state, creds).await,
        "cursor" => fetch_cursor_usage(state, creds).await,
        "clinepass" | "cline" => fetch_clinepass_usage(state, creds).await,
        "chatgpt" => json!({
            "message": "OpenAI exposes no quota API for Sign in with ChatGPT. Check plan usage at https://chatgpt.com/settings/usage."
        }),
        "openrouter" => fetch_openrouter_usage(state, creds).await,
        "kilocode" => fetch_kilocode_usage(state, creds).await,
        "trae" => fetch_trae_usage(state, creds).await,
        "windsurf" => json!({
            "plan": "Windsurf",
            "message": "Windsurf does not expose a public quota API. Usage tracked per request.",
            "quotas": {},
        }),
        "nous" => json!({
            "plan": "Nous",
            "message": "Nous does not expose a quota API. Usage tracked per request.",
            "quotas": {},
        }),
        "qwen" | "qwencloud" => json!({
            "plan": "Qwen",
            "message": "Qwen does not expose a quota API. Usage tracked per request.",
            "quotas": {},
        }),
        _ => json!({ "message": format!("Usage API not implemented for {provider}") }),
    }
}

fn quota_indicates_available(usage: &Value) -> bool {
    if let Some(quotas) = usage.get("quotas").and_then(Value::as_object) {
        for v in quotas.values() {
            if let Some(rem) = v
                .get("remaining")
                .or_else(|| v.get("remainingPercentage"))
                .and_then(Value::as_f64)
            {
                if rem > 0.0 {
                    return true;
                }
            }
            if let Some(unlim) = v.get("unlimited").and_then(Value::as_bool) {
                if unlim {
                    return true;
                }
            }
        }
    }
    if let Some(avail) = usage
        .pointer("/quotas/is_available")
        .and_then(Value::as_bool)
    {
        return avail;
    }
    false
}

#[derive(Deserialize)]
pub struct ConnectionUsageQuery {
    pub force: Option<String>,
}

/// `GET /api/usage/{connectionId}` — matches `src/app/api/usage/[connectionId]/route.js`.
pub async fn connection_usage(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
    Query(q): Query<ConnectionUsageQuery>,
) -> Response {
    let mut conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };

    let auth_type = conn.auth_type.as_str();
    let is_oauth = auth_type == "oauth";
    let is_apikey_auth = auth_type == "apikey" || auth_type == "api_key";
    let is_apikey_eligible = is_apikey_auth && is_apikey_usage_eligible(&conn.provider);
    let is_lease = is_lease_connection(&conn);

    if !is_oauth && !is_apikey_eligible && !is_lease {
        return json_response(
            200,
            &json!({ "message": "Usage not available for this connection" }),
            &[],
        );
    }

    let mut creds = Credentials::from_connection(&conn);
    hydrate_creds_proxy(&state.db, &mut creds, true).await;

    if is_oauth {
        if let Err(msg) = refresh_and_persist(&state, &mut conn, &mut creds, false).await {
            return json_response(
                401,
                &json!({ "error": format!("Credential refresh failed: {msg}") }),
                &[],
            );
        }
    }

    let is_rate_limited = conn.get("errorCode").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }) == Some(429);
    let force = q.force.as_deref() == Some("1") || is_rate_limited;

    let mut usage = fetch_provider_usage(&state, &conn.provider, &creds, force).await;

    if is_oauth
        && is_auth_expired_usage(&usage)
        && creds.refresh_token.is_some()
        && refresh_and_persist(&state, &mut conn, &mut creds, true)
            .await
            .is_ok()
    {
        usage = fetch_provider_usage(&state, &conn.provider, &creds, force).await;
    }

    if is_rate_limited && quota_indicates_available(&usage) {
        clear_local_locks(&state, &conn).await;
    }

    json_response(200, &usage, &[])
}

/// `POST /api/usage/{connectionId}/claude-reset` — matches `src/app/api/usage/[connectionId]/claude-reset/route.js`.
pub async fn claude_reset(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let grant_id = body.get("grantId").and_then(Value::as_str).unwrap_or("");

    let mut conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    if conn.provider != "claude" || conn.auth_type != "oauth" {
        return json_response(
            400,
            &json!({ "error": "Limit reset is only available for Claude OAuth connections." }),
            &[],
        );
    }

    if grant_id.is_empty()
        || grant_id.len() > 40
        || !grant_id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
    {
        return json_response(500, &json!({ "error": "Invalid reset grant id." }), &[]);
    }

    let mut creds = Credentials::from_connection(&conn);
    if let Err(msg) = refresh_and_persist(&state, &mut conn, &mut creds, false).await {
        return json_response(500, &json!({ "error": msg }), &[]);
    }
    let Some(tok) = creds.access_token_str().map(str::to_string) else {
        return json_response(
            500,
            &json!({ "error": "No Claude access token available. Please re-authorize the connection." }),
            &[],
        );
    };

    let profile_url = usage_url_from_registry(
        "claude",
        "profileUrl",
        "https://api.anthropic.com/api/oauth/profile",
    );
    let reset_url_tmpl = usage_url_from_registry(
        "claude",
        "resetUrl",
        "https://api.anthropic.com/api/organizations/{org_id}/reset_rate_limits",
    );
    let client = match state.http.client_for(&profile_url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    let profile_resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(&profile_url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("User-Agent", CLAUDE_CLI_USER_AGENT)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Claude profile request timed out" }),
                &[],
            )
        }
    };
    let profile_status = profile_resp.status().as_u16();
    let profile: Value = profile_resp.json().await.unwrap_or(Value::Null);
    let Some(org_id) = profile
        .pointer("/organization/uuid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(
            500,
            &json!({ "error": format!("Cannot resolve Claude organization ({profile_status}).") }),
            &[],
        );
    };

    let reset_url = reset_url_tmpl.replace("{org_id}", org_id);
    let req_id = uuid::Uuid::new_v4().to_string();
    let res = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(&reset_url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("User-Agent", CLAUDE_CLI_USER_AGENT)
            .json(&json!({
                "program": "cedar_ember",
                "grant_id": grant_id,
                "request_id": req_id,
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Claude reset request timed out" }),
                &[],
            )
        }
    };

    let status_u16 = res.status().as_u16();
    let ok_http = res.status().is_success();
    let data: Value = res.json().await.unwrap_or(Value::Null);
    let result_str = data.get("result").and_then(Value::as_str);
    let ok = ok_http && result_str == Some("reset");
    let reason = data.get("reason").and_then(Value::as_str);
    let resets_left = data.get("resets_left").cloned().unwrap_or(Value::Null);
    let err_msg = data
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_string);

    if ok {
        if let Ok(mut g) = CLAUDE_USAGE_CACHE.lock() {
            g.remove(&tok);
        }
        clear_local_locks(&state, &conn).await;
        return json_response(
            200,
            &json!({
                "ok": true,
                "status": status_u16,
                "result": result_str,
                "reason": reason,
                "resetsLeft": resets_left,
                "message": err_msg,
            }),
            &[],
        );
    }

    let resp_status = if (400..500).contains(&status_u16) {
        status_u16
    } else {
        409
    };
    let msg = err_msg.unwrap_or_else(|| {
        format!(
            "Reset not applied: {}",
            reason.or(result_str).unwrap_or("unknown")
        )
    });
    json_response(
        resp_status,
        &json!({
            "ok": false,
            "status": status_u16,
            "result": result_str,
            "reason": reason,
            "resetsLeft": resets_left,
            "message": msg,
        }),
        &[],
    )
}

fn codex_account_id(conn: &Connection) -> Option<String> {
    let psd = conn.provider_specific_data();
    psd.get("workspaceId")
        .or_else(|| psd.get("accountId"))
        .or_else(|| psd.get("chatgptAccountId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

async fn resolve_codex_connection(
    state: &AppState,
    connection_id: &str,
) -> Result<(Connection, bool), Response> {
    let conn = match state.db.get_provider_connection_by_id(connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(json_response(
                404,
                &json!({ "error": "Connection not found" }),
                &[],
            ));
        }
        Err(e) => return Err(json_response(500, &json!({ "error": e.to_string() }), &[])),
    };
    if conn.provider != "codex" {
        return Err(json_response(
            400,
            &json!({ "error": "Codex reset credits are only available for Codex connections." }),
            &[],
        ));
    }
    let auth_type = conn.auth_type.as_str();
    let is_oauth = auth_type == "oauth";
    let is_access = auth_type == "access_token";
    if !is_oauth && !is_access {
        return Err(json_response(
            400,
            &json!({ "error": "Codex reset credits require an OAuth or access-token connection." }),
            &[],
        ));
    }
    Ok((conn, is_oauth))
}

async fn fetch_codex_reset_credits(
    state: &AppState,
    conn: &Connection,
    creds: &Credentials,
) -> Result<Value, String> {
    let Some(tok) = creds.access_token_str() else {
        return Err("No Codex access token available. Please re-authorize the connection.".into());
    };
    let url = usage_url_from_registry(
        "codex",
        "resetCreditsUrl",
        "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits",
    );
    let client = state.http.client_for(&url, Some(creds))?;
    let mut req = client
        .get(&url)
        .header("Authorization", format!("Bearer {tok}"))
        .header("Accept", "application/json")
        .header("OpenAI-Beta", "codex-1")
        .header("originator", "codex_cli_rs");
    if let Some(aid) = codex_account_id(conn) {
        req = req.header("ChatGPT-Account-ID", aid);
    }
    let resp = tokio::time::timeout(Duration::from_secs(15), req.send())
        .await
        .map_err(|_| "Codex reset credits request timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let data: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        let msg = data
            .get("message")
            .or_else(|| data.get("error"))
            .or_else(|| data.get("detail"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| v.get("message").and_then(Value::as_str).map(str::to_string))
            })
            .unwrap_or_else(|| {
                format!("Codex reset credits API unavailable ({}).", status.as_u16())
            });
        return Err(msg);
    }
    let available = to_finite_f64(
        data.get("available_count")
            .or_else(|| data.get("availableCount")),
        0.0,
    )
    .max(0.0) as i64;
    let credits: Vec<Value> = data
        .get("credits")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    json!({
                        "status": c.get("status").and_then(Value::as_str).unwrap_or("unknown"),
                        "grantedAt": parse_reset_time(c.get("granted_at").or_else(|| c.get("grantedAt"))),
                        "expiresAt": parse_reset_time(c.get("expires_at").or_else(|| c.get("expiresAt"))),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "availableCount": available,
        "credits": credits,
    }))
}

/// `GET /api/usage/{connectionId}/codex-reset-credits` — matches `codex-reset-credits/route.js`.
pub async fn codex_reset_credits_get(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let (mut conn, is_oauth) = match resolve_codex_connection(&state, &connection_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut creds = Credentials::from_connection(&conn);
    if is_oauth {
        if let Err(msg) = refresh_and_persist(&state, &mut conn, &mut creds, false).await {
            return json_response(
                401,
                &json!({ "error": format!("Credential refresh failed: {msg}") }),
                &[],
            );
        }
    }
    match fetch_codex_reset_credits(&state, &conn, &creds).await {
        Ok(v) => json_response(200, &v, &[]),
        Err(e) if is_oauth && creds.refresh_token.is_some() && is_auth_expired_str(&e) => {
            if let Err(re) = refresh_and_persist(&state, &mut conn, &mut creds, true).await {
                return json_response(500, &json!({ "error": re }), &[]);
            }
            match fetch_codex_reset_credits(&state, &conn, &creds).await {
                Ok(v) => json_response(200, &v, &[]),
                Err(e2) => json_response(500, &json!({ "error": e2 }), &[]),
            }
        }
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

struct CodexConsumeResult {
    ok: bool,
    no_credit: bool,
    status: u16,
    code: Option<String>,
    windows_reset: i64,
    message: Option<String>,
    raw: Value,
}

async fn consume_codex_credit_once(
    state: &AppState,
    creds: &Credentials,
    redeem_request_id: &str,
) -> Result<CodexConsumeResult, String> {
    let Some(tok) = creds.access_token_str() else {
        return Err("No Codex access token available. Please re-authorize the connection.".into());
    };
    let url = usage_url_from_registry(
        "codex",
        "resetCreditsConsumeUrl",
        "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume",
    );
    let client = state.http.client_for(&url, Some(creds))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(&url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("Accept", "application/json")
            .json(&json!({ "redeem_request_id": redeem_request_id }))
            .send(),
    )
    .await
    .map_err(|_| "Failed to consume Codex reset credit: timed out".to_string())?
    .map_err(|e| format!("Failed to consume Codex reset credit: {e}"))?;
    let status = resp.status().as_u16();
    let ok_http = resp.status().is_success();
    let text = resp.text().await.unwrap_or_default();
    let raw: Value = if text.trim().is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text)
            .map_err(|e| format!("Failed to consume Codex reset credit: {e}"))?
    };
    let code = raw.get("code").and_then(Value::as_str).map(str::to_string);
    let windows_reset = to_finite_f64(raw.get("windows_reset"), 0.0) as i64;
    let ok = ok_http && (code.as_deref() == Some("reset") || windows_reset > 0);
    let no_credit = ok_http && code.as_deref() == Some("no_credit");
    let message = raw
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok(CodexConsumeResult {
        ok,
        no_credit,
        status,
        code,
        windows_reset,
        message,
        raw,
    })
}

fn is_auth_expired_consume(res: &CodexConsumeResult) -> bool {
    let candidates = [
        res.message.as_deref(),
        res.code.as_deref(),
        res.raw.get("detail").and_then(Value::as_str),
        res.raw.get("error").and_then(Value::as_str),
    ];
    candidates.into_iter().flatten().any(is_auth_expired_str)
}

/// `POST /api/usage/{connectionId}/codex-reset-credits` — matches `codex-reset-credits/route.js`.
pub async fn codex_reset_credits_post(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let (mut conn, is_oauth) = match resolve_codex_connection(&state, &connection_id).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let mut creds = Credentials::from_connection(&conn);
    if is_oauth {
        if let Err(msg) = refresh_and_persist(&state, &mut conn, &mut creds, false).await {
            return json_response(
                401,
                &json!({ "error": format!("Credential refresh failed: {msg}") }),
                &[],
            );
        }
    }

    let redeem_request_id = uuid::Uuid::new_v4().to_string();
    let mut result = match consume_codex_credit_once(&state, &creds, &redeem_request_id).await {
        Ok(r) => r,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    if is_oauth
        && is_auth_expired_consume(&result)
        && creds.refresh_token.is_some()
        && refresh_and_persist(&state, &mut conn, &mut creds, true)
            .await
            .is_ok()
    {
        if let Ok(retried) = consume_codex_credit_once(&state, &creds, &redeem_request_id).await {
            result = retried;
        }
    }

    if result.ok {
        clear_local_locks(&state, &conn).await;
        return json_response(
            200,
            &json!({
                "code": result.code,
                "reset": true,
                "windows_reset": result.windows_reset,
                "redeemRequestId": redeem_request_id,
                "credit": result.raw.get("credit").cloned().unwrap_or(Value::Null),
            }),
            &[],
        );
    }

    if result.no_credit {
        return json_response(
            409,
            &json!({
                "code": "no_credit",
                "reset": false,
                "windows_reset": result.windows_reset,
                "message": "No Codex reset credits available.",
            }),
            &[],
        );
    }

    let status = if (400..500).contains(&result.status) {
        result.status
    } else {
        502
    };
    json_response(
        status,
        &json!({
            "code": result.code.as_deref().unwrap_or("unknown_response"),
            "reset": false,
            "windows_reset": result.windows_reset,
            "message": result.message.as_deref().unwrap_or("Codex reset credit consume returned an unexpected response."),
        }),
        &[],
    )
}

/// `GET /api/usage/logs` and `GET /api/usage/request-logs` — returns `string[]` (`getRecentLogs(200)`).
pub async fn usage_live_logs(State(state): State<AppState>) -> Response {
    match state.db.get_recent_logs(200).await {
        Ok(logs) => json_response(200, &json!(logs), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch logs" }), &[]),
    }
}

/// Event-driven `GET /api/usage/stream` — matches `src/app/api/usage/stream/route.js`:
/// emits `event: activity\ndata: <activeProviders[]>\n\n`, `data: <getUsageStats("all")>\n\n`,
/// and `: ping\n\n` every 25s.
pub async fn usage_stream_live(State(state): State<AppState>) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let db = state.db.clone();
    let hub = state.live_events.clone();
    let shutdown = state.shutdown_notify.clone();
    let mut rx_events = hub.subscribe_usage();

    tokio::spawn(async move {
        // Immediate activity frame
        let init_act = json!(hub.active_providers());
        if tx
            .send(Ok(Bytes::from(format!(
                "event: activity\ndata: {init_act}\n\n"
            ))))
            .await
            .is_err()
        {
            return;
        }

        // Immediate full stats snapshot (default period = "all")
        let mut cached_stats = db
            .get_usage_stats_with_live("all", None, Some(&hub))
            .await
            .unwrap_or_else(|_| json!({}));
        if tx
            .send(Ok(Bytes::from(format!("data: {cached_stats}\n\n"))))
            .await
            .is_err()
        {
            return;
        }

        let mut keepalive = tokio::time::interval(Duration::from_secs(25));
        keepalive.tick().await;
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = shutdown.notified() => break,
                ev = rx_events.recv() => {
                    match ev {
                        Ok(LiveUsageEvent::Activity { active_providers }) => {
                            let arr = json!(active_providers);
                            if tx
                                .send(Ok(Bytes::from(format!("event: activity\ndata: {arr}\n\n"))))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(LiveUsageEvent::Pending) => {
                            if let Ok((active_requests, recent_requests, error_provider)) =
                                db.get_active_requests_snapshot(&hub).await
                            {
                                if let Some(obj) = cached_stats.as_object_mut() {
                                    obj.insert("activeRequests".into(), Value::Array(active_requests));
                                    obj.insert("recentRequests".into(), Value::Array(recent_requests));
                                    obj.insert("errorProvider".into(), json!(error_provider));
                                    obj.insert("pending".into(), hub.pending_snapshot());
                                }
                                if tx
                                    .send(Ok(Bytes::from(format!("data: {cached_stats}\n\n"))))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Ok(LiveUsageEvent::RequestCompleted { .. }) => {
                            if let Ok(stats) = db.get_usage_stats_with_live("all", None, Some(&hub)).await {
                                cached_stats = stats;
                                if tx
                                    .send(Ok(Bytes::from(format!("data: {cached_stats}\n\n"))))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = keepalive.tick() => {
                    if tx.send(Ok(Bytes::from(": ping\n\n"))).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openrouter_free_request_reset_is_next_utc_midnight() {
        let reset = next_utc_midnight();
        assert!(
            reset.ends_with("T00:00:00.000Z"),
            "unexpected reset: {reset}"
        );
        let parsed = chrono::DateTime::parse_from_rfc3339(&reset).unwrap();
        assert!(parsed.with_timezone(&Utc) > Utc::now());
        assert!(parsed.with_timezone(&Utc) - Utc::now() <= chrono::Duration::hours(24));
    }

    #[test]
    fn grok_cli_grpc_web_quota_frame_roundtrip_and_trailers() {
        // Encode a 42.5% usage ratio + reset timestamp (2026-06-01T00:00:00.500Z)
        let reset_secs = 1_780_272_000i64;
        let data_frame = encode_grok_credits_frame(0.425, Some(reset_secs), Some(500_000_000));
        let decoded = decode_grok_credits_frame(&data_frame).expect("decode data frame");
        assert!((decoded.percent_used - 42.5).abs() < 1e-3);
        assert_eq!(
            decoded.reset_at.as_deref(),
            Some("2026-06-01T00:00:00.500Z")
        );

        // Prepend a gRPC-web trailer frame (0x80) and verify decoder skips trailer to read data frame
        let trailer_payload = b"grpc-status:0\r\n";
        let mut combined = Vec::new();
        combined.push(0x80);
        combined.extend_from_slice(&(trailer_payload.len() as u32).to_be_bytes());
        combined.extend_from_slice(trailer_payload);
        combined.extend_from_slice(&data_frame);
        let decoded2 = decode_grok_credits_frame(&combined).expect("decode after trailer");
        assert!((decoded2.percent_used - 42.5).abs() < 1e-3);

        // Proto3 omitted usageRatio subfield 1 (only timestamp field 5 present) -> 0% used
        use crate::executor::rpc_providers::{encode_field_bytes, encode_field_varint};
        let ts = encode_field_varint(1, reset_secs as u64);
        let credits_info = encode_field_bytes(5, &ts);
        let raw_payload = encode_field_bytes(1, &credits_info);
        let decoded3 = decode_grok_credits_frame(&raw_payload).expect("decode raw proto3 zero");
        assert_eq!(decoded3.percent_used, 0.0);
        assert_eq!(
            decoded3.reset_at.as_deref(),
            Some("2026-06-01T00:00:00.000Z")
        );
    }

    #[test]
    fn minimax_code_md5_credit_signature_matches_reference_formula() {
        let now_ms = 1_750_000_123_456i64;
        let tz = 28_800i64;
        let body = json!({ "group_id": "grp_1" });
        let req = build_minimax_signed_request(
            ("https://agent.minimaxi.com", "zh"),
            "/v1/api/user/membership",
            "tok_abc",
            Some("42"),
            Some(&body),
            now_ms,
            tz,
        );
        assert!(req.body_json.is_some());
        assert!(req
            .url
            .starts_with("https://agent.minimaxi.com/v1/api/user/membership?"));
        assert_eq!(
            req.headers.get("User-Agent").map(String::as_str),
            Some("MiniMaxCode")
        );
        assert_eq!(
            req.headers.get("Authorization").map(String::as_str),
            Some("Bearer tok_abc")
        );
        let ts = now_ms.div_euclid(1000);
        assert_eq!(
            req.headers.get("x-timestamp").map(String::as_str),
            Some(ts.to_string().as_str())
        );
        let body_str = serde_json::to_string(&body).unwrap();
        let expected_xsig = md5_hex(format!("{ts}{MINIMAX_CODE_SIGN_SECRET}{body_str}").as_bytes());
        assert_eq!(
            req.headers.get("x-signature").map(String::as_str),
            Some(expected_xsig.as_str())
        );
        let path_and_query = req.url.strip_prefix("https://agent.minimaxi.com").unwrap();
        let expected_yy = md5_hex(
            format!(
                "{}_{}{}ooui",
                js_encode_uri_component(path_and_query),
                body_str,
                md5_hex(now_ms.to_string().as_bytes())
            )
            .as_bytes(),
        );
        assert_eq!(
            req.headers.get("yy").map(String::as_str),
            Some(expected_yy.as_str())
        );
    }

    #[test]
    fn claude_force_cache_bypass_and_429_cooldown_and_codex_headers() {
        let tok = "claude_test_tok_force_bypass";
        let now_ms = 2_000_000_000_000i64;
        {
            let mut g = CLAUDE_USAGE_CACHE.lock().unwrap();
            g.insert(
                tok.to_string(),
                CachedQuota {
                    result: json!({ "plan": "Claude Code", "quotas": { "session (5h)": { "used": 10 } } }),
                    expires_at_ms: now_ms + 60_000,
                },
            );
        }
        // Normal lookup hits fresh cache
        let (fresh, stale) = claude_cache_lookup(tok, false, now_ms);
        assert!(fresh.is_some());
        assert!(stale.is_some());

        // `?force=1` bypasses both fresh and stale cache
        let (f_fresh, f_stale) = claude_cache_lookup(tok, true, now_ms);
        assert!(f_fresh.is_none());
        assert!(f_stale.is_none());

        // Stale fallback returned when expired
        let (exp_fresh, exp_stale) = claude_cache_lookup(tok, false, now_ms + 120_000);
        assert!(exp_fresh.is_none());
        assert!(exp_stale.is_some());

        // 429 cooldown check
        {
            let mut cd = CLAUDE_429_COOLDOWN.lock().unwrap();
            cd.insert(tok.to_string(), now_ms + CLAUDE_429_COOLDOWN_MS);
        }
        assert!(claude_is_in_429_cooldown(tok, now_ms + 1_000));
        assert!(!claude_is_in_429_cooldown(
            tok,
            now_ms + CLAUDE_429_COOLDOWN_MS + 1
        ));

        // Codex `/wham/usage` required headers
        let mut creds = Credentials::default();
        creds
            .provider_specific_data
            .insert("chatgptAccountId".into(), json!("acct_codex_123"));
        let hdrs = build_codex_usage_headers("tok_codex", &creds);
        assert_eq!(
            hdrs.get("Authorization").map(String::as_str),
            Some("Bearer tok_codex")
        );
        assert_eq!(hdrs.get("OpenAI-Beta").map(String::as_str), Some("codex-1"));
        assert_eq!(
            hdrs.get("originator").map(String::as_str),
            Some("codex_cli_rs")
        );
        assert_eq!(
            hdrs.get("ChatGPT-Account-ID").map(String::as_str),
            Some("acct_codex_123")
        );
    }

    #[test]
    fn google_ai_plan_kiro_glm_zed_groq_and_opendesign_normalization() {
        // Google AI Plan rows
        let gap_rows = parse_google_ai_plan_rows(
            "gemini-4-hydrogen",
            "Gemini 4 Hydrogen",
            &json!({
                "quotaItems": [
                    { "type": "TOKENS", "remainingPercentage": 75.0, "resetTime": "2026-12-20T00:00:00Z" },
                    { "type": "REQUESTS", "remainingPercentage": 50.0, "resetTime": "2026-12-20T00:00:00Z" }
                ]
            }),
        );
        assert_eq!(gap_rows.len(), 2);
        assert_eq!(gap_rows[0].0, "gemini-4-hydrogen");
        assert_eq!(gap_rows[0].1["used"], 25.0);
        assert_eq!(gap_rows[0].1["remainingPercentage"], 75.0);
        assert_eq!(gap_rows[1].0, "gemini-4-hydrogen:requests");
        assert_eq!(gap_rows[1].1["name"], "Gemini 4 Hydrogen (requests)");

        // Kiro quota normalization (main + free trial)
        let kiro = parse_kiro_quota_data(&json!({
            "nextDateReset": 1790000000,
            "subscriptionInfo": { "subscriptionTitle": "Kiro Pro" },
            "usageBreakdownList": [{
                "resourceType": "CREDIT",
                "currentUsageWithPrecision": 12.5,
                "usageLimitWithPrecision": 50.0,
                "freeTrialInfo": {
                    "currentUsageWithPrecision": 2.0,
                    "usageLimitWithPrecision": 10.0,
                    "freeTrialExpiry": 1791000000
                }
            }]
        }));
        assert_eq!(kiro["plan"], "Kiro Pro");
        assert_eq!(kiro["quotas"]["credit"]["used"], 12.5);
        assert_eq!(kiro["quotas"]["credit"]["remaining"], 37.5);
        assert_eq!(kiro["quotas"]["credit_freetrial"]["total"], 10.0);

        // GLM quota normalization
        let glm = parse_glm_quota_response(&json!({
            "data": {
                "level": "max",
                "limits": [
                    { "type": "TOKENS_LIMIT", "unit": 3, "number": 5, "percentage": 35, "nextResetTime": 1790000000000i64 },
                    { "type": "TOKENS_LIMIT", "unit": 6, "number": 1, "percentage": 80 }
                ]
            }
        }));
        assert_eq!(glm["plan"], "Max");
        assert_eq!(glm["quotas"]["Session (5h)"]["remainingPercentage"], 65.0);
        assert_eq!(glm["quotas"]["Weekly (7d)"]["remainingPercentage"], 20.0);

        // Zed quota normalization
        let zed = parse_zed_authenticated_user_usage(&json!({
            "plan": {
                "plan_v3": "zed_pro",
                "subscription_period": { "ended_at": "2026-12-31T00:00:00Z" },
                "usage": {
                    "edit_predictions": { "used": 120, "limit": { "limited": 500 } },
                    "model_requests": { "used": 10, "limit": "unlimited" }
                }
            }
        }));
        assert_eq!(zed["plan"], "Zed Pro");
        assert_eq!(zed["quotas"]["Edit Predictions"]["used"], 120.0);
        assert_eq!(zed["quotas"]["Edit Predictions"]["total"], 500.0);
        assert_eq!(zed["quotas"]["Hosted Model Requests"]["unlimited"], true);

        // Groq Go-style duration parsing
        assert_eq!(parse_groq_duration_ms("1h2m3.5s"), Some(3_723_500.0));
        assert_eq!(parse_groq_duration_ms("250ms"), Some(250.0));
        assert_eq!(parse_groq_duration_ms(""), None);

        // OpenDesign exact u128 ratio (> 2^53)
        let rem = opendesign_remaining_pct(
            2_500_000_000_000_000_000u128,
            10_000_000_000_000_000_000u128,
        )
        .expect("exact u128 remaining pct");
        assert!((rem - 75.0).abs() < 1e-6);
    }
}

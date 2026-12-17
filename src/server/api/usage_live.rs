//! Live provider quota fetchers, rate-limit reset grants, request logs,
//! and event-driven usage SSE stream
//! (reference: `open-sse/services/usage/*.js`, `src/app/api/usage/[connectionId]/route.js`,
//! `src/app/api/usage/[connectionId]/claude-reset/route.js`,
//! `src/app/api/usage/[connectionId]/codex-reset-credits/route.js`,
//! `src/app/api/usage/{logs,request-logs,stream}/route.js`).

use crate::db::{now_iso, Connection};
use crate::error::json_response;
use crate::executor::{refresh_with_retry, DefaultExecutor};
use crate::registry;
use crate::state::AppState;
use crate::telemetry::LiveUsageEvent;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use chrono::{DateTime, TimeZone, Utc};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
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
const CLAUDE_CLI_USER_AGENT: &str = "claude-cli/2.1.63 (external, cli)";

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
                if !num.is_finite() {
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
            DateTime::parse_from_rfc3339(trimmed)
                .map(|d| {
                    json!(d
                        .with_timezone(&Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string())
                })
                .unwrap_or_else(|_| json!(trimmed))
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
    let mut patch = Map::new();
    patch.insert("updatedAt".into(), json!(now_iso()));
    if let Some(at) = refreshed.access_token {
        creds.access_token = Some(at.clone());
        patch.insert("accessToken".into(), json!(at.expose()));
    }
    if let Some(rt) = refreshed.refresh_token {
        creds.refresh_token = Some(rt.clone());
        patch.insert("refreshToken".into(), json!(rt.expose()));
    }
    if let Some(ei) = refreshed.expires_in {
        let exp = (chrono::Utc::now() + chrono::Duration::seconds(ei))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        creds.expires_at = Some(exp.clone());
        patch.insert("expiresAt".into(), json!(exp));
        patch.insert("expiresIn".into(), json!(ei));
    }
    if let Some(ct) = refreshed.copilot_token {
        let mut psd = conn.provider_specific_data().clone();
        psd.insert("copilotToken".into(), json!(ct.expose()));
        if let Some(ce) = refreshed.copilot_token_expires_at {
            psd.insert("copilotTokenExpiresAt".into(), json!(ce));
        }
        creds.copilot_token = Some(ct);
        patch.insert("providerSpecificData".into(), Value::Object(psd));
    }
    if patch.len() > 1 {
        let _ = state.db.update_provider_connection(&conn.id, patch).await;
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

async fn fetch_claude_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Claude connected. No access token available." });
    };
    let oauth_url = usage_url_from_registry(
        "claude",
        "oauthUrl",
        "https://api.anthropic.com/api/oauth/usage",
    );
    let url = format!("{oauth_url}?cedar_ember=1");
    let client = match state.http.client_for(&url, Some(creds)) {
        Ok(c) => c,
        Err(e) => {
            return json!({ "message": format!("Claude connected. Unable to fetch usage: {e}") })
        }
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("anthropic-version", ANTHROPIC_API_VERSION)
            .header("User-Agent", CLAUDE_CLI_USER_AGENT)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            return json!({ "message": format!("Claude connected. Unable to fetch usage: {e}") })
        }
        Err(_) => return json!({ "message": "Claude connected. Usage request timed out." }),
    };

    if resp.status().is_success() {
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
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
        return json!({
            "plan": "Claude Code",
            "extraUsage": data.get("extra_usage").cloned().unwrap_or(Value::Null),
            "resetCredits": parse_claude_reset_grants(data.get("cedar_ember")),
            "quotas": Value::Object(quotas),
        });
    }

    if resp.status().as_u16() == 401 {
        return json!({ "message": "Claude OAuth token expired (401). Please re-authorize." });
    }
    json!({ "message": "Claude connected. Usage API requires admin permissions." })
}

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

async fn fetch_codex_usage(state: &AppState, creds: &Credentials) -> Value {
    let Some(token) = creds.token() else {
        return json!({ "message": "Codex connected. No access token available." });
    };
    let url = usage_url_from_registry("codex", "url", "https://chatgpt.com/backend-api/wham/usage");
    let client = match state.http.client_for(&url, Some(creds)) {
        Ok(c) => c,
        Err(e) => return json!({ "message": format!("Failed to fetch Codex usage: {e}") }),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(12),
        client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send(),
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

/// Fetch live upstream quota/usage matching `open-sse/services/usage.js`.
async fn fetch_provider_usage(state: &AppState, provider: &str, creds: &Credentials) -> Value {
    match provider {
        "claude" => return fetch_claude_usage(state, creds).await,
        "codex" => return fetch_codex_usage(state, creds).await,
        "chatgpt" => {
            return json!({
                "message": "OpenAI exposes no quota API for Sign in with ChatGPT. Check plan usage at https://chatgpt.com/settings/usage."
            });
        }
        _ => {}
    }

    let Some(token) = creds.token() else {
        return json!({ "message": format!("Usage not available for {provider}") });
    };
    let (url, hdrs): (&str, Vec<(&str, String)>) = match provider {
        "github" => (
            "https://api.github.com/copilot_internal/user",
            vec![
                ("Authorization", format!("token {token}")),
                ("Editor-Version", "vscode/1.99.0".into()),
                ("Editor-Plugin-Version", "copilot-chat/0.26.7".into()),
                ("x-github-api-version", "2025-04-01".into()),
            ],
        ),
        "deepseek" => (
            "https://api.deepseek.com/user/balance",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "openrouter" => (
            "https://openrouter.ai/api/v1/auth/key",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "kimi" | "kimi-coding" => (
            "https://api.kimi.com/coding/v1/usages",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "kiro" => (
            "https://codewhisperer.us-east-1.amazonaws.com/getUsageLimits?origin=AI_EDITOR&resourceType=AGENTIC_REQUEST",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "antigravity" | "gemini-cli" => (
            "https://cloudcode-pa.googleapis.com/v1internal:retrieveUserQuota",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "minimax" | "minimax-cn" | "minimax-code" => (
            "https://api.minimax.chat/v1/api/openplatform/coding_plan/remains",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "minimax-code-global" => (
            "https://api.minimaxi.chat/v1/api/openplatform/coding_plan/remains",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "glm" | "glm-cn" => (
            "https://open.bigmodel.cn/api/monitor/usage/quota/limit",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "cursor" => (
            "https://www.cursor.com/api/usage",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "zed" => (
            "https://cloud.zed.dev/client/users/me",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "commandcode" => (
            "https://api.commandcode.ai/alpha/usage",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "opencode-go" | "opencode-zen" => (
            "https://opencode.ai/zen/v1/usage",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "grok-cli" | "xai" => (
            "https://api.x.ai/v1/api-key",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "cline" | "clinepass" => (
            "https://api.cline.bot/api/v1/users/me/balance",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "codebuddy-cn" => (
            "https://copilot.tencent.com/v2/plugin/user/quota",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "codebuddy-intl" => (
            "https://www.codebuddy.ai/v2/plugin/user/quota",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "xiaomi-mimo" => (
            "https://api.xiaomimimo.com/v1/account/quota",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "synthetic" => (
            "https://api.synthetic.new/v2/quotas",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        _ => return json!({ "message": format!("Usage API not implemented for {provider}") }),
    };

    let client = match state.http.client_for(url, Some(creds)) {
        Ok(c) => c,
        Err(e) => return json!({ "message": format!("{provider} usage fetch failed: {e}") }),
    };
    let mut req = if matches!(provider, "antigravity" | "gemini-cli") {
        client.post(url).json(&json!({}))
    } else {
        client.get(url)
    };
    for (k, v) in hdrs {
        req = req.header(k, v);
    }
    let resp = match tokio::time::timeout(Duration::from_secs(12), req.send()).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json!({ "message": format!("{provider} usage fetch failed: {e}") }),
        Err(_) => return json!({ "message": format!("{provider} usage request timed out.") }),
    };
    if !resp.status().is_success() {
        return json!({
            "message": format!("{provider} connected. Usage API returned {}.", resp.status().as_u16())
        });
    }
    let raw = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    json!({
        "plan": raw.get("plan").or_else(|| raw.get("copilot_plan")).cloned().unwrap_or_else(|| json!("standard")),
        "quotas": raw,
    })
}

fn quota_indicates_available(usage: &Value) -> bool {
    if let Some(quotas) = usage.get("quotas").and_then(Value::as_object) {
        for v in quotas.values() {
            if let Some(rem) = v.get("remaining").and_then(Value::as_f64) {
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
    if is_oauth {
        if let Err(msg) = refresh_and_persist(&state, &mut conn, &mut creds, false).await {
            return json_response(
                401,
                &json!({ "error": format!("Credential refresh failed: {msg}") }),
                &[],
            );
        }
    }

    let _force = q.force.as_deref() == Some("1");
    let is_rate_limited = conn.get("errorCode").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
    }) == Some(429);

    let mut usage = fetch_provider_usage(&state, &conn.provider, &creds).await;

    if is_oauth
        && is_auth_expired_usage(&usage)
        && creds.refresh_token.is_some()
        && refresh_and_persist(&state, &mut conn, &mut creds, true)
            .await
            .is_ok()
    {
        usage = fetch_provider_usage(&state, &conn.provider, &creds).await;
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
            .get_usage_stats_with_live("all", Some(&hub))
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
                            if let Ok(stats) = db.get_usage_stats_with_live("all", Some(&hub)).await {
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

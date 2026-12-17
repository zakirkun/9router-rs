//! Live provider quota fetchers, rate-limit reset grants, real-time request logs,
//! and event-driven usage SSE stream
//! (reference: `open-sse/services/usage/*.js`, `src/app/api/usage/[connectionId]/route.js`,
//! `src/app/api/usage/[connectionId]/claude-reset/route.js`,
//! `src/app/api/usage/[connectionId]/codex-reset-credits/route.js`,
//! `src/app/api/usage/{logs,request-logs,stream}/route.js`).

use crate::error::json_response;
use crate::executor::{refresh_with_retry, DefaultExecutor};
use crate::routing::credentials::clear_account_error;
use crate::state::AppState;
use crate::telemetry::LiveUsageEvent;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// Fetch live upstream quota/usage metadata for a single connection across supported providers.
async fn fetch_upstream_quota(
    state: &AppState,
    provider: &str,
    creds: &Credentials,
) -> Option<Value> {
    let token = creds.token()?;
    let (url, hdrs): (&str, Vec<(&str, String)>) = match provider {
        "claude" => (
            "https://api.anthropic.com/api/oauth/usage",
            vec![
                ("Authorization", format!("Bearer {token}")),
                ("anthropic-beta", "oauth-2025-04-20".into()),
                ("User-Agent", "claude-code/2.0.0".into()),
            ],
        ),
        "codex" | "chatgpt" => (
            "https://chatgpt.com/backend-api/wham/usage",
            vec![
                ("Authorization", format!("Bearer {token}")),
                ("Accept", "application/json".into()),
            ],
        ),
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
        "minimax-code" => (
            "https://api.minimax.chat/v1/api/openplatform/coding_plan/remains",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "minimax-code-global" => (
            "https://api.minimaxi.chat/v1/api/openplatform/coding_plan/remains",
            vec![("Authorization", format!("Bearer {token}"))],
        ),
        "glm" => (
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
        _ => return None,
    };

    let client = state.http.client_for(url, Some(creds)).ok()?;
    let mut req = if matches!(provider, "antigravity" | "gemini-cli") {
        client.post(url).json(&json!({}))
    } else {
        client.get(url)
    };
    for (k, v) in hdrs {
        req = req.header(k, v);
    }
    let resp = tokio::time::timeout(Duration::from_secs(12), req.send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// Inspect live quota JSON and automatically release stale 429 cooldown locks if quota is clearly available.
fn quota_indicates_available(raw: &Value) -> bool {
    if let Some(u) = raw
        .pointer("/five_hour/utilization")
        .and_then(Value::as_f64)
    {
        return u < 99.0;
    }
    if let Some(rem) = raw
        .pointer("/rate_limit/primary_window/used_percent")
        .and_then(Value::as_f64)
    {
        return rem < 99.0;
    }
    if let Some(avail) = raw.get("is_available").and_then(Value::as_bool) {
        return avail;
    }
    if let Some(rem) = raw.get("remaining").and_then(Value::as_f64) {
        return rem > 0.0;
    }
    false
}

/// `GET /api/usage/{connectionId}` — fetch live provider quota/usage + auto-release stale 429 locks.
pub async fn connection_usage(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let creds = Credentials::from_connection(&conn);
    let live = fetch_upstream_quota(&state, &conn.provider, &creds).await;

    let mut released_lock = false;
    if let Some(ref q) = live {
        let is_locked = conn.get("rateLimitedUntil").is_some_and(|v| !v.is_null());
        if is_locked && quota_indicates_available(q) {
            let _ = clear_account_error(&state.db, &creds, None).await;
            released_lock = true;
        }
    }

    let mut out = Map::new();
    out.insert("connectionId".into(), json!(conn.id));
    out.insert("provider".into(), json!(conn.provider));
    out.insert(
        "plan".into(),
        json!(conn
            .provider_specific_data()
            .get("chatgptPlanType")
            .and_then(Value::as_str)
            .unwrap_or("standard")),
    );
    out.insert("live".into(), json!(live.is_some()));
    out.insert("releasedRateLimit".into(), json!(released_lock));
    if let Some(q) = live {
        out.insert("quotas".into(), q);
    } else {
        out.insert("quotas".into(), json!({}));
        out.insert(
            "message".into(),
            json!("Live upstream quota not available for this connection"),
        );
    }
    json_response(200, &Value::Object(out), &[])
}

/// `POST /api/usage/{connectionId}/claude-reset` — consume Claude rate-limit reset grant & clear local locks.
pub async fn claude_reset(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    if conn.provider != "claude" {
        return json_response(
            400,
            &json!({ "error": "Connection is not a Claude OAuth account" }),
            &[],
        );
    }
    let mut creds = Credentials::from_connection(&conn);
    if creds.refresh_token.is_some() {
        let exec = DefaultExecutor::new("claude");
        if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await {
            if let Some(at) = refreshed.access_token {
                creds.access_token = Some(at);
            }
        }
    }
    let Some(tok) = creds.access_token_str() else {
        return json_response(
            400,
            &json!({ "error": "Missing Claude OAuth access token" }),
            &[],
        );
    };
    let url = "https://api.anthropic.com/api/oauth/claude_code/reset_rate_limit";
    let client = match state.http.client_for(url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("anthropic-beta", "oauth-2025-04-20")
            .json(&json!({}))
            .send(),
    )
    .await
    {
        Ok(Ok(resp)) => {
            let st = resp.status().as_u16();
            let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if (200..300).contains(&st) {
                let _ = clear_account_error(&state.db, &creds, None).await;
                json_response(200, &json!({ "success": true, "result": v }), &[])
            } else {
                json_response(st, &json!({ "success": false, "error": v }), &[])
            }
        }
        Ok(Err(e)) => json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => json_response(
            504,
            &json!({ "error": "Claude reset request timed out" }),
            &[],
        ),
    }
}

/// `GET /api/usage/{connectionId}/codex-reset-credits` — inspect Codex rate-limit reset credits.
pub async fn codex_reset_credits_get(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let creds = Credentials::from_connection(&conn);
    let Some(tok) = creds.access_token_str() else {
        return json_response(
            400,
            &json!({ "error": "Missing Codex OAuth access token" }),
            &[],
        );
    };
    let url = "https://chatgpt.com/backend-api/wham/usage/reset_credits";
    let client = match state.http.client_for(url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("Authorization", format!("Bearer {tok}"))
            .send(),
    )
    .await
    {
        Ok(Ok(resp)) => {
            let st = resp.status().as_u16();
            let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            json_response(st, &v, &[])
        }
        Ok(Err(e)) => json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => json_response(
            504,
            &json!({ "error": "Codex credits lookup timed out" }),
            &[],
        ),
    }
}

/// `POST /api/usage/{connectionId}/codex-reset-credits` — consume one Codex reset credit & clear locks.
pub async fn codex_reset_credits_post(
    State(state): State<AppState>,
    Path(connection_id): Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let creds = Credentials::from_connection(&conn);
    let Some(tok) = creds.access_token_str() else {
        return json_response(
            400,
            &json!({ "error": "Missing Codex OAuth access token" }),
            &[],
        );
    };
    let url = "https://chatgpt.com/backend-api/wham/usage/reset_credits";
    let client = match state.http.client_for(url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(url)
            .header("Authorization", format!("Bearer {tok}"))
            .json(&json!({}))
            .send(),
    )
    .await
    {
        Ok(Ok(resp)) => {
            let st = resp.status().as_u16();
            let v: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if (200..300).contains(&st) {
                let _ = clear_account_error(&state.db, &creds, None).await;
                json_response(200, &json!({ "success": true, "result": v }), &[])
            } else {
                json_response(st, &json!({ "success": false, "error": v }), &[])
            }
        }
        Ok(Err(e)) => json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => json_response(
            504,
            &json!({ "error": "Codex reset credit request timed out" }),
            &[],
        ),
    }
}

#[derive(Deserialize)]
pub struct LogsQuery {
    pub limit: Option<usize>,
}

/// `GET /api/usage/logs` and `GET /api/usage/request-logs` — recent live request ring buffer.
pub async fn usage_live_logs(
    State(state): State<AppState>,
    Query(q): Query<LogsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(100).clamp(1, 200);
    let logs = state.live_events.recent_request_logs(limit);
    let active_requests = state.live_events.active_requests();
    let active_providers = state.live_events.active_providers();
    json_response(
        200,
        &json!({
            "logs": logs,
            "activeRequests": active_requests,
            "activeProviders": active_providers,
        }),
        &[],
    )
}

/// Event-driven `GET /api/usage/stream` — pushes live `activity` and `stats` SSE frames
/// immediately on request start/completion plus 15s heartbeat snapshots.
pub async fn usage_stream_live(State(state): State<AppState>) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let db = state.db.clone();
    let hub = state.live_events.clone();
    let mut rx_events = hub.subscribe_usage();

    tokio::spawn(async move {
        // Initial snapshot immediately on connect
        let init_stats = db
            .get_usage_stats("24h")
            .await
            .unwrap_or_else(|_| json!({}));
        let init_payload = json!({
            "type": "stats",
            "stats": init_stats,
            "activeRequests": hub.active_requests(),
            "activeProviders": hub.active_providers(),
        });
        if tx
            .send(Ok(Bytes::from(format!("data: {init_payload}\n\n"))))
            .await
            .is_err()
        {
            return;
        }

        let mut tick = tokio::time::interval(Duration::from_secs(15));
        tick.tick().await;
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                ev = rx_events.recv() => {
                    match ev {
                        Ok(LiveUsageEvent::Activity { active_requests, active_providers }) => {
                            let msg = json!({
                                "type": "activity",
                                "activeRequests": active_requests,
                                "activeProviders": active_providers,
                            });
                            if tx.send(Ok(Bytes::from(format!("data: {msg}\n\n")))).await.is_err() {
                                break;
                            }
                        }
                        Ok(LiveUsageEvent::RequestCompleted { log }) => {
                            let stats = db.get_usage_stats("24h").await.unwrap_or_else(|_| json!({}));
                            let msg = json!({
                                "type": "stats",
                                "stats": stats,
                                "latestLog": log,
                                "activeRequests": hub.active_requests(),
                                "activeProviders": hub.active_providers(),
                            });
                            if tx.send(Ok(Bytes::from(format!("data: {msg}\n\n")))).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = tick.tick() => {
                    let stats = db.get_usage_stats("24h").await.unwrap_or_else(|_| json!({}));
                    let msg = json!({
                        "type": "stats",
                        "stats": stats,
                        "activeRequests": hub.active_requests(),
                        "activeProviders": hub.active_providers(),
                    });
                    if tx.send(Ok(Bytes::from(format!("data: {msg}\n\n")))).await.is_err() {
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
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    resp
}

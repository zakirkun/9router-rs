//! Miscellaneous public & management endpoints:
//! `/api/health`, `/api/init`, `/api/version`, `/api/models/alias`, `/api/usage/history`.

use crate::db::kv::scope;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

/// `GET /api/health`.
pub async fn health() -> Response {
    json_response(
        200,
        &json!({ "ok": true }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

/// `GET /api/init`.
pub async fn init() -> Response {
    let mut resp = Response::new(Body::from("Initialized"));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp
}

/// `GET /api/version` — returns current version and cached latest release check (offline-safe).
pub async fn version(State(state): State<AppState>) -> Response {
    type VersionCacheEntry = Option<(std::time::Instant, Option<String>)>;

    let current = env!("CARGO_PKG_VERSION");
    static VERSION_CACHE: std::sync::LazyLock<std::sync::Mutex<VersionCacheEntry>> =
        std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

    let cached = VERSION_CACHE.lock().ok().and_then(|g| {
        g.as_ref().and_then(|(at, latest)| {
            (at.elapsed() < std::time::Duration::from_secs(3600)).then(|| latest.clone())
        })
    });
    let latest = match cached {
        Some(v) => v,
        None => {
            let fetched = if let Ok(client) = state
                .http
                .client_for("https://registry.npmjs.org/9router/latest", None)
            {
                tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    client
                        .get("https://registry.npmjs.org/9router/latest")
                        .send(),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .filter(|r| r.status().is_success())
            } else {
                None
            };
            let ver = if let Some(resp) = fetched {
                resp.json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string))
            } else {
                None
            };
            if let Ok(mut g) = VERSION_CACHE.lock() {
                *g = Some((std::time::Instant::now(), ver.clone()));
            }
            ver
        }
    };
    let has_update = latest.as_deref().is_some_and(|l| l != current);
    json_response(
        200,
        &json!({
            "currentVersion": current,
            "latestVersion": latest,
            "hasUpdate": has_update,
        }),
        &[],
    )
}

/// `GET /api/models/alias`.
pub async fn get_aliases(State(state): State<AppState>) -> Response {
    match state.db.get_model_aliases().await {
        Ok(aliases) => json_response(200, &json!({ "aliases": aliases }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch aliases" }), &[]),
    }
}

/// `PUT /api/models/alias`.
pub async fn set_alias(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let alias = body
        .get("alias")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (Some(model), Some(alias)) = (model, alias) else {
        return json_response(400, &json!({ "error": "Model and alias required" }), &[]);
    };
    match state
        .db
        .kv_set(scope::MODEL_ALIASES, alias, json!(model))
        .await
    {
        Ok(()) => json_response(
            200,
            &json!({ "success": true, "model": model, "alias": alias }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to update alias" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct DeleteAliasQuery {
    pub alias: Option<String>,
}

/// `DELETE /api/models/alias?alias=...`.
pub async fn delete_alias(
    State(state): State<AppState>,
    Query(q): Query<DeleteAliasQuery>,
) -> Response {
    let Some(alias) = q.alias.filter(|s| !s.is_empty()) else {
        return json_response(400, &json!({ "error": "Alias required" }), &[]);
    };
    match state.db.kv_remove(scope::MODEL_ALIASES, &alias).await {
        Ok(()) => json_response(200, &json!({ "success": true }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete alias" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct UsageQuery {
    pub limit: Option<i64>,
}

/// `GET /api/usage/history`.
pub async fn usage_history(State(state): State<AppState>, Query(q): Query<UsageQuery>) -> Response {
    let limit = q.limit.unwrap_or(100).clamp(1, 1000);
    match state.db.recent_usage(limit).await {
        Ok(history) => json_response(200, &json!({ "history": history }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch usage history" }),
            &[],
        ),
    }
}

#[derive(Deserialize)]
pub struct StatsQuery {
    pub period: Option<String>,
}

/// `GET /api/usage/stats?period=today|24h|7d|30d|60d|all`.
pub async fn usage_stats(State(state): State<AppState>, Query(q): Query<StatsQuery>) -> Response {
    let period = q.period.as_deref().unwrap_or("7d");
    if !matches!(period, "today" | "24h" | "7d" | "30d" | "60d" | "all") {
        return json_response(400, &json!({ "error": "Invalid period" }), &[]);
    }
    match state.db.get_usage_stats(period).await {
        Ok(stats) => json_response(200, &stats, &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch usage stats" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct ChartQuery {
    pub days: Option<i64>,
    pub period: Option<String>,
}

/// `GET /api/usage/chart?period=today|24h|7d|30d|60d|all` (also preserves `?days=N`).
pub async fn usage_chart(State(state): State<AppState>, Query(q): Query<ChartQuery>) -> Response {
    let days = if let Some(ref p) = q.period {
        match p.as_str() {
            "today" | "24h" => 1,
            "7d" => 7,
            "30d" => 30,
            "60d" => 60,
            "all" => 365,
            _ => q.days.unwrap_or(30),
        }
    } else {
        q.days.unwrap_or(30)
    }
    .clamp(1, 365);
    match state.db.get_usage_chart(days).await {
        Ok(series) => json_response(
            200,
            &json!({
                "chart": series,
                "period": q.period.unwrap_or_else(|| format!("{days}d")),
                "days": days,
            }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch chart data" }), &[]),
    }
}

/// `GET /api/usage/providers` — returns both `providers` string list (backward compat) and
/// enriched `items` (`[{ id, name }]`).
pub async fn usage_providers(State(state): State<AppState>) -> Response {
    match state.db.get_usage_providers().await {
        Ok(providers) => {
            let items: Vec<Value> = providers
                .iter()
                .map(|id| {
                    let name = crate::registry::entry(id)
                        .and_then(|e| e.display.as_ref())
                        .and_then(|d| d.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(id);
                    json!({ "id": id, "name": name })
                })
                .collect();
            json_response(200, &json!({ "providers": providers, "items": items }), &[])
        }
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch usage providers" }),
            &[],
        ),
    }
}

#[derive(Deserialize)]
pub struct RequestDetailsQuery {
    pub page: Option<i64>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    #[serde(rename = "connectionId")]
    pub connection_id: Option<String>,
    pub status: Option<String>,
    #[serde(rename = "startDate")]
    pub start_date: Option<String>,
    #[serde(rename = "endDate")]
    pub end_date: Option<String>,
}

/// `GET /api/usage/request-details` — paginated metadata with conversation payload redaction.
pub async fn usage_request_details(
    State(state): State<AppState>,
    Query(q): Query<RequestDetailsQuery>,
) -> Response {
    let page = q.page.unwrap_or(1);
    let page_size = q.page_size.unwrap_or(20);
    if page < 1 {
        return json_response(400, &json!({ "error": "Page must be >= 1" }), &[]);
    }
    if !(1..=100).contains(&page_size) {
        return json_response(
            400,
            &json!({ "error": "PageSize must be between 1 and 100" }),
            &[],
        );
    }
    let filter = crate::db::request_details::RequestDetailsFilter {
        page: page as usize,
        page_size: page_size as usize,
        provider: q.provider,
        model: q.model,
        connection_id: q.connection_id,
        status: q.status,
        start_date: q.start_date,
        end_date: q.end_date,
    };
    match state.db.get_request_details(filter).await {
        Ok(mut res) => {
            if let Some(Value::Array(details)) = res.get_mut("details") {
                for item in details.iter_mut() {
                    if let Some(obj) = item.as_object_mut() {
                        for k in ["request", "providerRequest", "providerResponse", "response"] {
                            if obj.contains_key(k) {
                                obj.insert(k.to_string(), json!({ "redacted": true }));
                            }
                        }
                    }
                }
            }
            json_response(200, &res, &[])
        }
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch request details" }),
            &[],
        ),
    }
}

/// `POST /api/shutdown` and `POST /api/version/shutdown`.
pub async fn shutdown(State(state): State<AppState>) -> Response {
    let notify = std::sync::Arc::clone(&state.shutdown_notify);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        notify.notify_waiters();
    });
    json_response(
        200,
        &json!({ "success": true, "message": "Shutting down" }),
        &[],
    )
}

const SUPPORTED_LOCALES: &[&str] = &[
    "en", "vi", "zh", "zh-CN", "zh-TW", "ja", "ko", "es", "fr", "de", "pt", "ru", "id",
];

/// `GET /api/locale` — return current dashboard locale from settings (defaults to `"en"`).
pub async fn get_locale(State(state): State<AppState>) -> Response {
    let locale = state
        .db
        .get_settings()
        .await
        .ok()
        .and_then(|s| s.str_key("locale").map(str::to_string))
        .unwrap_or_else(|| "en".to_string());
    json_response(200, &json!({ "locale": locale }), &[])
}

/// `POST /api/locale` — validate, persist in `settings.locale`, and set `NEXT_LOCALE` cookie.
pub async fn set_locale(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(raw) = body
        .get("locale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Invalid locale" }), &[]);
    };
    let matched = SUPPORTED_LOCALES
        .iter()
        .find(|&&l| l.eq_ignore_ascii_case(raw))
        .copied();
    let Some(locale) = matched else {
        return json_response(400, &json!({ "error": "Invalid locale" }), &[]);
    };

    let mut patch = serde_json::Map::new();
    patch.insert("locale".into(), json!(locale));
    let _ = state.db.update_settings(patch).await;

    let cookie = format!("NEXT_LOCALE={locale}; Path=/; Max-Age=31536000; SameSite=Lax");
    json_response(
        200,
        &json!({ "success": true, "locale": locale }),
        &[("set-cookie".to_string(), cookie)],
    )
}

/// `GET /api/usage/stream` — live SSE usage & heartbeat stream (`src/app/api/usage/stream/route.js`).
pub async fn usage_stream(State(state): State<AppState>) -> Response {
    use std::convert::Infallible;
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;

    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(16);
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(10));
        let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(25));
        // Emit immediate activity & stats snapshot
        let _ = tx
            .send(Ok(Bytes::from("event: activity\ndata: []\n\n")))
            .await;
        if let Ok(stats) = state.db.get_usage_stats("7d").await {
            let frame = format!("data: {}\n\n", stats);
            if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                return;
            }
        }
        tick.tick().await;
        keepalive.tick().await;

        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = state.shutdown_notify.notified() => break,
                _ = tick.tick() => {
                    if let Ok(stats) = state.db.get_usage_stats("7d").await {
                        let frame = format!("data: {}\n\n", stats);
                        if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                            break;
                        }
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
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    resp
}

/// `POST /api/usage/{connectionId}/claude-reset` and `/codex-reset-credits` —
/// reset cooldown locks and restore `active` status on a provider connection.
pub async fn reset_connection_usage_state(
    State(state): State<AppState>,
    axum::extract::Path(connection_id): axum::extract::Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&connection_id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch connection" }), &[])
        }
    };
    let mut patch = serde_json::Map::new();
    patch.insert("testStatus".into(), json!("active"));
    patch.insert("rateLimitedUntil".into(), Value::Null);
    patch.insert("backoffLevel".into(), json!(0));
    patch.insert("lastError".into(), Value::Null);
    patch.insert("lastErrorAt".into(), Value::Null);
    patch.insert("errorCode".into(), Value::Null);
    for (k, _) in conn.lock_keys() {
        patch.insert(k.clone(), Value::Null);
    }
    match state
        .db
        .update_provider_connection(&connection_id, patch)
        .await
    {
        Ok(Some(_)) => json_response(
            200,
            &json!({ "success": true, "connectionId": connection_id }),
            &[],
        ),
        Ok(None) => json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

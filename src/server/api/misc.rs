//! Miscellaneous public & management endpoints:
//! `/api/health`, `/api/init`, `/api/version`, `/api/models/alias`, `/api/usage/history`.

use crate::db::kv::scope;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Query, RawQuery, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

/// `GET /api/health`.
pub async fn health() -> Response {
    json_response(
        200,
        &json!({ "ok": true }),
        &[
            ("access-control-allow-origin".to_string(), "*".to_string()),
            (
                "access-control-allow-methods".to_string(),
                "GET, OPTIONS".to_string(),
            ),
            ("access-control-allow-headers".to_string(), "*".to_string()),
        ],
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
pub async fn version() -> Response {
    use std::time::{Duration, Instant};
    use tokio::sync::Mutex;
    static VERSION_CACHE: Mutex<Option<(Instant, String)>> = Mutex::const_new(None);
    let current = env!("CARGO_PKG_VERSION");
    let latest = tokio::time::timeout(Duration::from_secs(4), async {
        if crate::update::checks_disabled() {
            return None;
        }
        let mut cache = VERSION_CACHE.lock().await;
        if let Some((_, version)) = cache
            .as_ref()
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(3600))
        {
            return Some(version.clone());
        }
        let client = crate::update::build_client().ok()?;
        let tag = crate::update::latest_tag(&client).await?;
        let version = tag.trim_start_matches('v').to_string();
        *cache = Some((Instant::now(), version.clone()));
        Some(version)
    })
    .await
    .unwrap_or_default();
    let has_update = latest
        .as_deref()
        .is_some_and(|l| crate::update::compare_semver(l, current) > 0);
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

/// `GET /api/usage/history` — matches `src/app/api/usage/history/route.js` (`getUsageStats("all")`).
pub async fn usage_history(State(state): State<AppState>) -> Response {
    match state
        .db
        .get_usage_stats_with_live("all", None, Some(&state.live_events))
        .await
    {
        Ok(stats) => json_response(200, &stats, &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch usage stats" }), &[]),
    }
}

struct ParsedUsageQuery {
    period: String,
    key_id: Option<String>,
}

/// `parseUsageQuery(request)` from `src/app/api/usage/usageQuery.js`.
fn parse_usage_query(raw: Option<&str>) -> Result<ParsedUsageQuery, &'static str> {
    let mut period: Option<String> = None;
    let mut key_ids: Vec<String> = Vec::new();
    if let Some(q) = raw {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            match k.as_ref() {
                "period" if period.is_none() => period = Some(v.into_owned()),
                "keyId" => key_ids.push(v.into_owned()),
                _ => {}
            }
        }
    }
    let period = period
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "7d".to_string());
    if !matches!(
        period.as_str(),
        "today" | "24h" | "7d" | "30d" | "60d" | "all"
    ) {
        return Err("Invalid period");
    }
    if !key_ids.is_empty() {
        if key_ids.len() != 1 || key_ids[0].trim().is_empty() {
            return Err("Invalid keyId");
        }
        return Ok(ParsedUsageQuery {
            period,
            key_id: Some(key_ids.remove(0)),
        });
    }
    Ok(ParsedUsageQuery {
        period,
        key_id: None,
    })
}

/// `GET /api/usage/stats?period=today|24h|7d|30d|60d|all[&keyId=...]`.
pub async fn usage_stats(State(state): State<AppState>, RawQuery(raw): RawQuery) -> Response {
    let q = match parse_usage_query(raw.as_deref()) {
        Ok(q) => q,
        Err(e) => return json_response(400, &json!({ "error": e }), &[]),
    };
    match state
        .db
        .get_usage_stats_with_live(&q.period, q.key_id.as_deref(), Some(&state.live_events))
        .await
    {
        Ok(stats) if stats.is_null() => {
            json_response(404, &json!({ "error": "Unknown keyId" }), &[])
        }
        Ok(stats) => json_response(200, &stats, &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch usage stats" }), &[]),
    }
}

/// `GET /api/usage/keys` - per-key usage summary (`getKeyUsage`).
pub async fn usage_keys(State(state): State<AppState>, RawQuery(raw): RawQuery) -> Response {
    let q = match parse_usage_query(raw.as_deref()) {
        Ok(q) => q,
        Err(e) => return json_response(400, &json!({ "error": e }), &[]),
    };
    match state.db.get_key_usage(&q.period, q.key_id.clone()).await {
        Ok(keys) if q.key_id.is_some() && keys.is_empty() => {
            json_response(404, &json!({ "error": "Unknown keyId" }), &[])
        }
        Ok(keys) => json_response(200, &json!({ "period": q.period, "keys": keys }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch usage stats" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct ChartQuery {
    pub period: Option<String>,
}

/// `GET /api/usage/chart?period=today|24h|7d|30d|60d|all` — returns `[{ label, tokens, cost, requests }]`.
pub async fn usage_chart(State(state): State<AppState>, Query(q): Query<ChartQuery>) -> Response {
    let period = q.period.as_deref().unwrap_or("7d");
    if !matches!(period, "today" | "24h" | "7d" | "30d" | "60d" | "all") {
        return json_response(400, &json!({ "error": "Invalid period" }), &[]);
    }
    match state.db.get_usage_chart(period).await {
        Ok(series) => json_response(200, &Value::Array(series), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch chart data" }), &[]),
    }
}

/// `GET /api/usage/providers` — returns `{ providers: [{ id, name }] }` from `requestDetails`.
pub async fn usage_providers(State(state): State<AppState>) -> Response {
    let provider_ids = match state.db.get_request_detail_providers().await {
        Ok(ids) => ids,
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch providers" }), &[]);
        }
    };
    let mut node_map = std::collections::HashMap::new();
    if let Ok(nodes) = state.db.get_provider_nodes(None).await {
        for n in nodes {
            if let (Some(id), Some(name)) = (
                n.get("id").and_then(Value::as_str),
                n.get("name").and_then(Value::as_str),
            ) {
                node_map.insert(id.to_string(), name.to_string());
            }
        }
    }
    let providers: Vec<Value> = provider_ids
        .into_iter()
        .map(|id| {
            let name = if let Some(n) = node_map.get(&id) {
                n.clone()
            } else {
                let resolved = crate::registry::resolve_provider_alias(&id);
                crate::registry::entry(&resolved)
                    .or_else(|| crate::registry::entry(&id))
                    .and_then(|e| e.display.as_ref())
                    .and_then(|d| d.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| id.clone())
            };
            json!({ "id": id, "name": name })
        })
        .collect();
    json_response(200, &json!({ "providers": providers }), &[])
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

/// `POST /api/shutdown` — matches `src/app/api/shutdown/route.js`.
pub async fn shutdown(State(state): State<AppState>, headers: axum::http::HeaderMap) -> Response {
    if std::env::var("NODE_ENV").ok().as_deref() == Some("production") {
        return json_response(
            403,
            &json!({ "success": false, "message": "Not allowed in production" }),
            &[],
        );
    }
    let secret = std::env::var("SHUTDOWN_SECRET")
        .ok()
        .filter(|s| !s.is_empty());
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let authorized = secret
        .as_deref()
        .is_some_and(|sec| auth == format!("Bearer {sec}"));
    if !authorized {
        return json_response(
            401,
            &json!({ "success": false, "message": "Unauthorized" }),
            &[],
        );
    }
    let notify = std::sync::Arc::clone(&state.shutdown_notify);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        notify.notify_waiters();
    });
    json_response(
        200,
        &json!({ "success": true, "message": "Shutting down..." }),
        &[],
    )
}

/// `POST /api/version/shutdown` — matches `src/app/api/version/shutdown/route.js`.
pub async fn version_shutdown(State(state): State<AppState>) -> Response {
    let notify = std::sync::Arc::clone(&state.shutdown_notify);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        notify.notify_waiters();
    });
    json_response(
        200,
        &json!({ "success": true, "message": "Shutting down for manual update..." }),
        &[],
    )
}

/// Exact 35 locales from `_reference_9router/src/i18n/config.js` (`LOCALES`).
const SUPPORTED_LOCALES: &[&str] = &[
    "en", "vi", "zh-CN", "zh-TW", "ja", "pt-BR", "pt-PT", "ko", "es", "de", "fr", "he", "ar", "ru",
    "pl", "cs", "nl", "tr", "uk", "tl", "id", "km", "th", "hi", "bn", "ur", "ro", "sv", "it", "el",
    "hu", "fi", "da", "no", "fa",
];

fn normalize_locale(raw: &str) -> Option<&'static str> {
    if raw.eq_ignore_ascii_case("zh") {
        return Some("zh-CN");
    }
    SUPPORTED_LOCALES
        .iter()
        .find(|&&l| l.eq_ignore_ascii_case(raw))
        .copied()
}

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

/// `POST /api/locale` — matches `src/app/api/locale/route.js` (`locale` cookie + settings).
pub async fn set_locale(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid locale" }), &[]);
    };
    let Some(raw) = body
        .get("locale")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Invalid locale" }), &[]);
    };
    let Some(locale) = normalize_locale(raw) else {
        return json_response(400, &json!({ "error": "Invalid locale" }), &[]);
    };

    let mut patch = serde_json::Map::new();
    patch.insert("locale".into(), json!(locale));
    let _ = state.db.update_settings(patch).await;

    let cookie = format!("locale={locale}; Path=/; Max-Age=31536000; SameSite=Lax");
    json_response(
        200,
        &json!({ "success": true, "locale": locale }),
        &[("set-cookie".to_string(), cookie)],
    )
}

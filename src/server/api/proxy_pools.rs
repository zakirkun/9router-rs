//! Proxy pools CRUD & proxy testing endpoints:
//! `GET/POST /api/proxy-pools`, `GET/PUT/DELETE /api/proxy-pools/{id}`,
//! `POST /api/proxy-pools/{id}/test`, `POST /api/settings/proxy-test`
//! (reference: `src/app/api/proxy-pools/**`, `src/app/api/settings/proxy-test/route.js`).

use crate::db::proxy_pools::ProxyPoolFilter;
use crate::db::{now_iso, ConnectionFilter};
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const VALID_PROXY_TYPES: &[&str] = &["http", "vercel", "cloudflare", "deno", "netlify"];
const DEFAULT_PROXY_TEST_URL: &str = "https://httpbin.org/get";

#[derive(Deserialize)]
pub struct ListProxyPoolsQuery {
    #[serde(rename = "isActive")]
    pub is_active: Option<String>,
    #[serde(rename = "includeUsage")]
    pub include_usage: Option<String>,
}

/// `GET /api/proxy-pools`.
pub async fn list_proxy_pools(
    State(state): State<AppState>,
    Query(q): Query<ListProxyPoolsQuery>,
) -> Response {
    let is_active = match q.is_active.as_deref() {
        Some("true") => Some(true),
        Some("false") => Some(false),
        _ => None,
    };
    let pools = match state
        .db
        .get_proxy_pools(ProxyPoolFilter {
            is_active,
            test_status: None,
        })
        .await
    {
        Ok(p) => p,
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch proxy pools" }), &[])
        }
    };

    if q.include_usage.as_deref() != Some("true") {
        return json_response(200, &json!({ "proxyPools": pools }), &[]);
    }

    let mut counts: HashMap<String, usize> = HashMap::new();
    if let Ok(conns) = state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        for c in conns {
            if let Some(pid) = c
                .provider_specific_data()
                .get("proxyPoolId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                *counts.entry(pid.to_string()).or_insert(0) += 1;
            }
        }
    }

    let enriched: Vec<Value> = pools
        .into_iter()
        .map(|mut p| {
            let id = p
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let count = counts.get(&id).copied().unwrap_or(0);
            if let Some(obj) = p.as_object_mut() {
                obj.insert("boundConnectionCount".into(), json!(count));
            }
            p
        })
        .collect();

    json_response(200, &json!({ "proxyPools": enriched }), &[])
}

/// `POST /api/proxy-pools`.
pub async fn create_proxy_pool(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if name.is_empty() {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    }
    let proxy_url = body
        .get("proxyUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if proxy_url.is_empty() {
        return json_response(400, &json!({ "error": "Proxy URL is required" }), &[]);
    }
    let no_proxy = body
        .get("noProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let is_active = body.get("isActive") != Some(&Value::Bool(false));
    let strict_proxy = body.get("strictProxy") == Some(&Value::Bool(true));
    let pool_type = body
        .get("type")
        .and_then(Value::as_str)
        .filter(|t| VALID_PROXY_TYPES.contains(t))
        .unwrap_or("http");

    let mut data = Map::new();
    data.insert("name".into(), json!(name));
    data.insert("proxyUrl".into(), json!(proxy_url));
    data.insert("noProxy".into(), json!(no_proxy));
    data.insert("type".into(), json!(pool_type));
    data.insert("isActive".into(), json!(is_active));
    data.insert("strictProxy".into(), json!(strict_proxy));

    match state.db.create_proxy_pool(data).await {
        Ok(pool) => json_response(201, &json!({ "proxyPool": pool }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to create proxy pool" }), &[]),
    }
}

/// `GET /api/proxy-pools/{id}`.
pub async fn get_proxy_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_proxy_pool_by_id(&id).await {
        Ok(Some(pool)) => json_response(200, &json!({ "proxyPool": pool }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Proxy pool not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch proxy pool" }), &[]),
    }
}

/// `PUT /api/proxy-pools/{id}`.
pub async fn update_proxy_pool(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    if !matches!(state.db.get_proxy_pool_by_id(&id).await, Ok(Some(_))) {
        return json_response(404, &json!({ "error": "Proxy pool not found" }), &[]);
    }

    let mut patch = Map::new();
    if let Some(v) = body.get("name") {
        let name = v.as_str().map(str::trim).unwrap_or("");
        if name.is_empty() {
            return json_response(400, &json!({ "error": "Name is required" }), &[]);
        }
        patch.insert("name".into(), json!(name));
    }
    if let Some(v) = body.get("proxyUrl") {
        let u = v.as_str().map(str::trim).unwrap_or("");
        if u.is_empty() {
            return json_response(400, &json!({ "error": "Proxy URL is required" }), &[]);
        }
        patch.insert("proxyUrl".into(), json!(u));
    }
    if let Some(v) = body.get("noProxy") {
        patch.insert(
            "noProxy".into(),
            json!(v.as_str().map(str::trim).unwrap_or("")),
        );
    }
    if let Some(v) = body.get("isActive") {
        patch.insert("isActive".into(), json!(v == &Value::Bool(true)));
    }
    if let Some(v) = body.get("strictProxy") {
        patch.insert("strictProxy".into(), json!(v == &Value::Bool(true)));
    }
    if let Some(v) = body.get("type") {
        let t = v
            .as_str()
            .filter(|t| VALID_PROXY_TYPES.contains(t))
            .unwrap_or("http");
        patch.insert("type".into(), json!(t));
    }

    match state.db.update_proxy_pool(&id, patch).await {
        Ok(Some(pool)) => json_response(200, &json!({ "proxyPool": pool }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Proxy pool not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update proxy pool" }), &[]),
    }
}

/// `DELETE /api/proxy-pools/{id}` — blocks deletion with 409 if bound to any connection.
pub async fn delete_proxy_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if !matches!(state.db.get_proxy_pool_by_id(&id).await, Ok(Some(_))) {
        return json_response(404, &json!({ "error": "Proxy pool not found" }), &[]);
    }
    if let Ok(conns) = state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        let bound = conns
            .iter()
            .filter(|c| {
                c.provider_specific_data()
                    .get("proxyPoolId")
                    .and_then(Value::as_str)
                    == Some(id.as_str())
            })
            .count();
        if bound > 0 {
            return json_response(
                409,
                &json!({
                    "error": "Proxy pool is currently in use",
                    "boundConnectionCount": bound,
                }),
                &[],
            );
        }
    }
    match state.db.delete_proxy_pool(&id).await {
        Ok(Some(_)) => json_response(200, &json!({ "success": true }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Proxy pool not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete proxy pool" }), &[]),
    }
}

/// `POST /api/proxy-pools/{id}/test`.
pub async fn test_proxy_pool(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(pool) = state.db.get_proxy_pool_by_id(&id).await.ok().flatten() else {
        return json_response(404, &json!({ "error": "Proxy pool not found" }), &[]);
    };
    let proxy_url = pool.get("proxyUrl").and_then(Value::as_str).unwrap_or("");
    let pool_type = pool.get("type").and_then(Value::as_str).unwrap_or("http");
    let timeout = Duration::from_secs(10);

    let (ok, status, status_text, err_msg, elapsed_ms) =
        if matches!(pool_type, "vercel" | "cloudflare" | "deno" | "netlify") {
            let started = Instant::now();
            match tokio::time::timeout(
                timeout,
                state
                    .http
                    .direct()
                    .get(proxy_url)
                    .header("x-relay-target", "https://httpbin.org")
                    .header("x-relay-path", "/get")
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => {
                    let st = r.status();
                    (
                        st.is_success(),
                        st.as_u16(),
                        st.canonical_reason().map(str::to_string),
                        None,
                        started.elapsed().as_millis() as u64,
                    )
                }
                Ok(Err(e)) => (
                    false,
                    500,
                    None,
                    Some(e.to_string()),
                    started.elapsed().as_millis() as u64,
                ),
                Err(_) => (
                    false,
                    504,
                    None,
                    Some("Relay test timed out".to_string()),
                    started.elapsed().as_millis() as u64,
                ),
            }
        } else {
            match state
                .http
                .test_proxy(proxy_url, DEFAULT_PROXY_TEST_URL, timeout)
                .await
            {
                Ok((st, ms)) => {
                    let reason = axum::http::StatusCode::from_u16(st)
                        .ok()
                        .and_then(|code| code.canonical_reason())
                        .map(str::to_string);
                    ((200..400).contains(&st), st, reason, None, ms)
                }
                Err(e) => (false, 500, None, Some(e), 0),
            }
        };

    let now = now_iso();
    let mut patch = Map::new();
    patch.insert(
        "testStatus".into(),
        json!(if ok { "active" } else { "error" }),
    );
    patch.insert("lastTestedAt".into(), json!(now));
    patch.insert(
        "lastError".into(),
        if ok {
            Value::Null
        } else {
            json!(err_msg
                .clone()
                .unwrap_or_else(|| format!("Proxy test failed with status {status}")))
        },
    );
    patch.insert("isActive".into(), json!(ok));
    let _ = state.db.update_proxy_pool(&id, patch).await;

    json_response(
        200,
        &json!({
            "ok": ok,
            "status": status,
            "statusText": status_text,
            "error": err_msg,
            "elapsedMs": elapsed_ms,
            "testedAt": now,
        }),
        &[],
    )
}

/// `POST /api/settings/proxy-test` — ad-hoc outbound proxy test.
pub async fn test_outbound_proxy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let proxy_url = body
        .get("proxyUrl")
        .or_else(|| body.get("outboundProxyUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if proxy_url.is_empty() {
        return json_response(400, &json!({ "error": "Proxy URL is required" }), &[]);
    }
    let target = body
        .get("targetUrl")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .unwrap_or(DEFAULT_PROXY_TEST_URL);
    match state
        .http
        .test_proxy(proxy_url, target, Duration::from_secs(10))
        .await
    {
        Ok((status, elapsed_ms)) => json_response(
            200,
            &json!({
                "ok": (200..400).contains(&status),
                "status": status,
                "elapsedMs": elapsed_ms,
            }),
            &[],
        ),
        Err(e) => json_response(
            200,
            &json!({
                "ok": false,
                "status": 500,
                "error": e,
            }),
            &[],
        ),
    }
}

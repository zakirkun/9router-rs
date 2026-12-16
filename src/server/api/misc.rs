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

/// `GET /api/version`.
pub async fn version() -> Response {
    json_response(
        200,
        &json!({
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "latestVersion": Value::Null,
            "hasUpdate": false,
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

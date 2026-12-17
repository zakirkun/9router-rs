//! Model availability inspection and cooldown clearing
//! (reference: `src/app/api/models/availability/route.js`).

use crate::db::connections::MODEL_LOCK_PREFIX;
use crate::db::ConnectionFilter;
use crate::error::json_response;
use crate::state::AppState;
use crate::util::parse_iso_ms;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Map, Value};

/// `GET /api/models/availability` — matches `src/app/api/models/availability/route.js`.
pub async fn get_availability(State(state): State<AppState>) -> Response {
    let connections = match state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        Ok(list) => list,
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to fetch model availability" }),
                &[],
            )
        }
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut models: Vec<Value> = Vec::new();

    for conn in &connections {
        let conn_name = conn.display_name();
        let last_error = conn.str_field("lastError").map(str::to_string);
        let mut active_locks = 0usize;

        for (lock_key, val) in conn.lock_keys() {
            let Some(until_str) = val.as_str() else {
                continue;
            };
            let Some(until_ms) = parse_iso_ms(until_str) else {
                continue;
            };
            if until_ms <= now_ms {
                continue;
            }
            active_locks += 1;
            let raw_model = lock_key.strip_prefix(MODEL_LOCK_PREFIX).unwrap_or(lock_key);
            let model = if raw_model.is_empty() {
                "__all"
            } else {
                raw_model
            };
            models.push(json!({
                "provider": conn.provider,
                "model": model,
                "status": "cooldown",
                "until": until_str,
                "connectionId": conn.id,
                "connectionName": conn_name,
                "lastError": last_error,
            }));
        }

        if active_locks == 0 && conn.str_field("testStatus") == Some("unavailable") {
            models.push(json!({
                "provider": conn.provider,
                "model": "__all",
                "status": "unavailable",
                "connectionId": conn.id,
                "connectionName": conn_name,
                "lastError": last_error,
            }));
        }
    }

    let unavailable_count = models.len();
    json_response(
        200,
        &json!({
            "models": models,
            "unavailableCount": unavailable_count,
        }),
        &[],
    )
}

/// `POST /api/models/availability` — matches `src/app/api/models/availability/route.js`.
pub async fn post_availability(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid request" }), &[]);
    };
    let action = body.get("action").and_then(Value::as_str).unwrap_or("");
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let (Some(provider), Some(model)) = (provider, model) else {
        return json_response(400, &json!({ "error": "Invalid request" }), &[]);
    };
    if action != "clearCooldown" {
        return json_response(400, &json!({ "error": "Invalid request" }), &[]);
    }

    let connections = match state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some(provider.to_string()),
            is_active: None,
        })
        .await
    {
        Ok(list) => list,
        Err(_) => return json_response(500, &json!({ "error": "Failed to clear cooldown" }), &[]),
    };

    let lock_key = format!("{MODEL_LOCK_PREFIX}{model}");
    for conn in connections {
        let has_lock = conn.get(&lock_key).is_some_and(|v| !v.is_null());
        let is_all_unavail =
            model == "__all" && conn.str_field("testStatus") == Some("unavailable");
        if !has_lock && !is_all_unavail {
            continue;
        }
        let mut patch = Map::new();
        if has_lock {
            patch.insert(lock_key.clone(), Value::Null);
        }
        if conn.str_field("testStatus") == Some("unavailable") {
            patch.insert("testStatus".into(), json!("active"));
            patch.insert("lastError".into(), Value::Null);
            patch.insert("lastErrorAt".into(), Value::Null);
            patch.insert("backoffLevel".into(), json!(0));
        }
        let _ = state.db.update_provider_connection(&conn.id, patch).await;
    }

    json_response(200, &json!({ "ok": true }), &[])
}

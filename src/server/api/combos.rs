//! Combos CRUD endpoints: `GET/POST /api/combos`, `GET/PUT/DELETE /api/combos/{id}`
//! (reference: `src/app/api/combos/route.js`, `src/app/api/combos/[id]/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::{json, Value};

fn is_valid_combo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `GET /api/combos`.
pub async fn list_combos(State(state): State<AppState>) -> Response {
    match state.db.get_combos().await {
        Ok(combos) => json_response(200, &json!({ "combos": combos }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch combos" }), &[]),
    }
}

/// `POST /api/combos`.
pub async fn create_combo(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    };
    if !is_valid_combo_name(name) {
        return json_response(
            400,
            &json!({ "error": "Name can only contain letters, numbers, -, _ and ." }),
            &[],
        );
    }
    if matches!(state.db.get_combo_by_name(name).await, Ok(Some(_))) {
        return json_response(400, &json!({ "error": "Combo name already exists" }), &[]);
    }
    let models: Vec<String> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match state.db.create_combo(name, models, kind).await {
        Ok(combo) => json_response(201, &json!(combo), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to create combo" }), &[]),
    }
}

/// `GET /api/combos/{id}`.
pub async fn get_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_combo_by_id(&id).await {
        Ok(Some(combo)) => json_response(200, &json!(combo), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch combo" }), &[]),
    }
}

/// `PUT /api/combos/{id}`.
pub async fn update_combo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    if let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if !is_valid_combo_name(name) {
            return json_response(
                400,
                &json!({ "error": "Name can only contain letters, numbers, -, _ and ." }),
                &[],
            );
        }
        if let Ok(Some(existing)) = state.db.get_combo_by_name(name).await {
            if existing.id != id {
                return json_response(400, &json!({ "error": "Combo name already exists" }), &[]);
            }
        }
    }

    let prev = state.db.get_combo_by_id(&id).await.ok().flatten();
    match state.db.update_combo(&id, body).await {
        Ok(Some(combo)) => {
            if let Some(ref p) = prev {
                state.combo_rotation.reset(Some(&p.name));
            }
            if prev.as_ref().is_none_or(|p| p.name != combo.name) {
                state.combo_rotation.reset(Some(&combo.name));
            }
            json_response(200, &json!(combo), &[])
        }
        Ok(None) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update combo" }), &[]),
    }
}

/// `DELETE /api/combos/{id}`.
pub async fn delete_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let prev = state.db.get_combo_by_id(&id).await.ok().flatten();
    match state.db.delete_combo(&id).await {
        Ok(true) => {
            if let Some(ref p) = prev {
                state.combo_rotation.reset(Some(&p.name));
            }
            json_response(200, &json!({ "success": true }), &[])
        }
        Ok(false) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete combo" }), &[]),
    }
}

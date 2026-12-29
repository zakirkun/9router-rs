//! API keys CRUD endpoints: `GET/POST /api/keys`, `GET/PUT/DELETE /api/keys/{id}`
//! (reference: `src/app/api/keys/route.js`, `src/app/api/keys/[id]/route.js`).

use crate::auth::api_key::{
    generate_api_key_with_machine, key_limit_status_json, limit_period_bounds,
    validate_key_access_input, validate_key_limit_input, API_KEY_NAME_MAX_LENGTH,
    API_KEY_NOTE_MAX_LENGTH,
};
use crate::db::api_keys::ApiKey;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::{json, Value};

/// Serialize keys with current-period `limitStatus` (used by `/api/keys` and org key lists).
pub(crate) async fn keys_with_limit_status(state: &AppState, keys: Vec<ApiKey>) -> Vec<Value> {
    let mut out = Vec::with_capacity(keys.len());
    for k in keys {
        let (cost, tokens) = if let Some(ref lim) = k.limit {
            let (start, _) = limit_period_bounds(&lim.reset);
            state
                .db
                .get_api_key_period_usage(&k.key, start)
                .await
                .unwrap_or((0.0, 0))
        } else {
            (0.0, 0)
        };
        let status = key_limit_status_json(&k, cost, tokens);
        if let Ok(mut val) = serde_json::to_value(&k) {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("limitStatus".into(), status);
            }
            out.push(val);
        }
    }
    out
}

/// Parse optional `organizationId` body field; `Ok(None)` absent, `Ok(Some(None))` clears.
pub(crate) fn parse_organization_id_field(
    body: &Value,
) -> Result<Option<Option<String>>, &'static str> {
    let Some(val) = body.get("organizationId") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(Some(None));
    }
    let Some(s) = val.as_str() else {
        return Err("organizationId must be a string or null");
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(Some(None));
    }
    Ok(Some(Some(trimmed.to_string())))
}

/// `GET /api/keys`.
pub async fn list_keys(State(state): State<AppState>) -> Response {
    let keys = match state.db.get_api_keys().await {
        Ok(k) => k,
        Err(_) => return json_response(500, &json!({ "error": "Failed to fetch keys" }), &[]),
    };
    let out = keys_with_limit_status(&state, keys).await;
    json_response(200, &json!({ "keys": out }), &[])
}

/// `POST /api/keys` (+ optional additive `organizationId`).
pub async fn create_key(State(state): State<AppState>, body_bytes: Bytes) -> Response {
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
    let limits = match validate_key_limit_input(&body) {
        Ok(l) => l,
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    };
    let org_id = match parse_organization_id_field(&body) {
        Ok(v) => v.flatten(),
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    };
    if let Some(ref org) = org_id {
        match state.db.get_organization_by_id(org).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                return json_response(400, &json!({ "error": "Organization not found" }), &[]);
            }
            Err(_) => {
                return json_response(500, &json!({ "error": "Failed to create key" }), &[]);
            }
        }
    }
    let machine_id = state.machine.consistent_id(None);
    let (generated_key, _key_id) =
        generate_api_key_with_machine(state.config.api_key_secret.expose(), &machine_id);
    match state
        .db
        .insert_api_key_with_org(
            name,
            &generated_key,
            &machine_id,
            limits.limit.flatten(),
            limits.expires_at.flatten(),
            org_id.as_deref(),
        )
        .await
    {
        Ok(api_key) => json_response(
            201,
            &json!({
                "key": api_key.key,
                "name": api_key.name,
                "id": api_key.id,
                "machineId": api_key.machine_id,
                "organizationId": api_key.organization_id,
            }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to create key" }), &[]),
    }
}

/// `GET /api/keys/{id}`.
pub async fn get_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_api_key_by_id(&id).await {
        Ok(Some(key)) => json_response(200, &json!({ "key": key }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Key not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch key" }), &[]),
    }
}

/// `PUT /api/keys/{id}`.
pub async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let mut existing = match state.db.get_api_key_by_id(&id).await {
        Ok(Some(k)) => k,
        Ok(None) => return json_response(404, &json!({ "error": "Key not found" }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Failed to fetch key" }), &[]),
    };

    if let Some(active) = body.get("isActive").and_then(Value::as_bool) {
        existing.is_active = active;
    }
    if let Some(name_val) = body.get("name") {
        let Some(name_str) = name_val.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
            return json_response(400, &json!({ "error": "Name is required" }), &[]);
        };
        if name_str.chars().count() > API_KEY_NAME_MAX_LENGTH {
            return json_response(
                400,
                &json!({ "error": format!("Name must be {API_KEY_NAME_MAX_LENGTH} characters or fewer") }),
                &[],
            );
        }
        existing.name = Some(name_str.to_string());
    }
    if let Some(note_val) = body.get("note") {
        if note_val.is_null() {
            existing.note = None;
        } else if let Some(s) = note_val.as_str() {
            let trimmed = s.trim();
            if trimmed.chars().count() > API_KEY_NOTE_MAX_LENGTH {
                return json_response(
                    400,
                    &json!({ "error": format!("Note must be {API_KEY_NOTE_MAX_LENGTH} characters or fewer") }),
                    &[],
                );
            }
            existing.note = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        } else {
            return json_response(400, &json!({ "error": "Note must be a string" }), &[]);
        }
    }
    if let Some(access_val) = body.get("access") {
        match validate_key_access_input(access_val) {
            Ok(a) => existing.access = a,
            Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
        }
    }
    match validate_key_limit_input(&body) {
        Ok(limits) => {
            if let Some(lim) = limits.limit {
                existing.limit = lim;
            }
            if let Some(exp) = limits.expires_at {
                existing.expires_at = exp;
            }
        }
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    }
    if let Some(org_patch) = match parse_organization_id_field(&body) {
        Ok(v) => v,
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    } {
        if let Some(ref org) = org_patch {
            match state.db.get_organization_by_id(org).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return json_response(400, &json!({ "error": "Organization not found" }), &[]);
                }
                Err(_) => {
                    return json_response(500, &json!({ "error": "Failed to update key" }), &[]);
                }
            }
        }
        existing.organization_id = org_patch;
    }

    match state.db.update_api_key(existing).await {
        Ok(Some(updated)) => json_response(200, &json!({ "key": updated }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Key not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update key" }), &[]),
    }
}

/// `DELETE /api/keys/{id}`.
pub async fn delete_key(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_api_key(&id).await {
        Ok(true) => json_response(200, &json!({ "message": "Key deleted successfully" }), &[]),
        Ok(false) => json_response(404, &json!({ "error": "Key not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete key" }), &[]),
    }
}

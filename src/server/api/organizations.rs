//! Organizations CRUD and organization API keys (additive fork extension).

use super::keys::{keys_with_limit_status, parse_organization_id_field};
use crate::auth::api_key::{generate_api_key_with_machine, validate_key_limit_input};
use crate::db::organizations::Organization;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::{json, Value};

const ORG_NAME_MAX_LENGTH: usize = 100;
const ORG_NOTE_MAX_LENGTH: usize = 500;

/// `GET /api/organizations`.
pub async fn list_organizations(State(state): State<AppState>) -> Response {
    match state.db.get_organizations().await {
        Ok(orgs) => json_response(200, &json!({ "organizations": orgs }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch organizations" }),
            &[],
        ),
    }
}

fn parse_name(v: &Value) -> Result<String, Response> {
    let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return Err(json_response(
            400,
            &json!({ "error": "Name is required" }),
            &[],
        ));
    };
    if s.chars().count() > ORG_NAME_MAX_LENGTH {
        return Err(json_response(
            400,
            &json!({ "error": format!("Name must be {ORG_NAME_MAX_LENGTH} characters or fewer") }),
            &[],
        ));
    }
    Ok(s.to_string())
}

fn parse_note(v: &Value) -> Result<Option<String>, Response> {
    if v.is_null() {
        return Ok(None);
    }
    let Some(s) = v.as_str() else {
        return Err(json_response(
            400,
            &json!({ "error": "Note must be a string" }),
            &[],
        ));
    };
    let trimmed = s.trim();
    if trimmed.chars().count() > ORG_NOTE_MAX_LENGTH {
        return Err(json_response(
            400,
            &json!({ "error": format!("Note must be {ORG_NOTE_MAX_LENGTH} characters or fewer") }),
            &[],
        ));
    }
    Ok(if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    })
}

/// `POST /api/organizations`.
pub async fn create_organization(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let name = match parse_name(body.get("name").unwrap_or(&Value::Null)) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let note = match body.get("note") {
        Some(v) => match parse_note(v) {
            Ok(n) => n,
            Err(resp) => return resp,
        },
        None => None,
    };
    match state.db.insert_organization(&name, note).await {
        Ok(org) => json_response(201, &json!({ "organization": org }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to create organization" }),
            &[],
        ),
    }
}

/// `GET /api/organizations/{id}`.
pub async fn get_organization(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_organization_by_id(&id).await {
        Ok(Some(org)) => json_response(200, &json!({ "organization": org }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch organization" }),
            &[],
        ),
    }
}

/// `PUT /api/organizations/{id}`.
pub async fn update_organization(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let mut existing: Organization = match state.db.get_organization_by_id(&id).await {
        Ok(Some(o)) => o,
        Ok(None) => return json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to fetch organization" }),
                &[],
            )
        }
    };
    if let Some(name_val) = body.get("name") {
        match parse_name(name_val) {
            Ok(n) => existing.name = n,
            Err(resp) => return resp,
        }
    }
    if let Some(note_val) = body.get("note") {
        match parse_note(note_val) {
            Ok(n) => existing.note = n,
            Err(resp) => return resp,
        }
    }
    if let Some(active) = body.get("isActive") {
        let Some(b) = active.as_bool() else {
            return json_response(400, &json!({ "error": "isActive must be a boolean" }), &[]);
        };
        existing.is_active = b;
    }
    existing.updated_at = crate::db::now_iso();
    match state.db.update_organization(existing).await {
        Ok(Some(org)) => json_response(200, &json!({ "organization": org }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to update organization" }),
            &[],
        ),
    }
}

/// `DELETE /api/organizations/{id}` (untags its keys).
pub async fn delete_organization(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.db.delete_organization(&id).await {
        Ok(true) => json_response(
            200,
            &json!({ "message": "Organization deleted successfully" }),
            &[],
        ),
        Ok(false) => json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to delete organization" }),
            &[],
        ),
    }
}

/// `GET /api/organizations/{id}/keys`.
pub async fn list_organization_keys(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.db.get_organization_by_id(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to fetch organization keys" }),
                &[],
            )
        }
    }
    match state.db.get_api_keys_by_org(&id).await {
        Ok(keys) => {
            let out = keys_with_limit_status(&state, keys).await;
            json_response(200, &json!({ "keys": out }), &[])
        }
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch organization keys" }),
            &[],
        ),
    }
}

/// `POST /api/organizations/{id}/keys`.
pub async fn create_organization_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    match state.db.get_organization_by_id(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return json_response(404, &json!({ "error": "Organization not found" }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to create organization key" }),
                &[],
            )
        }
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    };
    if name.chars().count() > crate::auth::api_key::API_KEY_NAME_MAX_LENGTH {
        return json_response(
            400,
            &json!({ "error": format!("Name must be {} characters or fewer", crate::auth::api_key::API_KEY_NAME_MAX_LENGTH) }),
            &[],
        );
    }
    // Body may omit organizationId; if present it must match the path.
    match parse_organization_id_field(&body) {
        Ok(Some(Some(other))) if other != id => {
            return json_response(
                400,
                &json!({ "error": "organizationId must match path organization" }),
                &[],
            );
        }
        Ok(_) => {}
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    }
    let limits = match validate_key_limit_input(&body) {
        Ok(l) => l,
        Err(msg) => return json_response(400, &json!({ "error": msg }), &[]),
    };
    let machine_id = state.machine.consistent_id(None);
    let (generated_key, _) =
        generate_api_key_with_machine(state.config.api_key_secret.expose(), &machine_id);
    match state
        .db
        .insert_api_key_with_org(
            name,
            &generated_key,
            &machine_id,
            limits.limit.flatten(),
            limits.expires_at.flatten(),
            Some(&id),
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
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to create organization key" }),
            &[],
        ),
    }
}

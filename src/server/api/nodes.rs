//! Provider nodes CRUD endpoints: `GET/POST /api/provider-nodes`,
//! `PUT/DELETE /api/provider-nodes/{id}`
//! (reference: `src/app/api/provider-nodes/route.js`, `src/app/api/provider-nodes/[id]/route.js`).

use crate::db::ConnectionFilter;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::{json, Map, Value};

const OPENAI_DEFAULT_BASE: &str = "https://api.openai.com/v1";
const ANTHROPIC_DEFAULT_BASE: &str = "https://api.anthropic.com/v1";

/// `GET /api/provider-nodes`.
pub async fn list_nodes(State(state): State<AppState>) -> Response {
    match state.db.get_provider_nodes(None).await {
        Ok(nodes) => json_response(200, &json!({ "nodes": nodes }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch provider nodes" }),
            &[],
        ),
    }
}

/// `POST /api/provider-nodes`.
pub async fn create_node(State(state): State<AppState>, body_bytes: Bytes) -> Response {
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
    let Some(prefix) = body
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Prefix is required" }), &[]);
    };

    let node_type = body
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("openai-compatible");
    let raw_base = body.get("baseUrl").and_then(Value::as_str).map(str::trim);
    let uid = uuid::Uuid::new_v4().to_string();

    let mut data = Map::new();
    match node_type {
        "openai-compatible" => {
            let api_type = body.get("apiType").and_then(Value::as_str).unwrap_or("");
            if !matches!(api_type, "chat" | "responses") {
                return json_response(
                    400,
                    &json!({ "error": "Invalid OpenAI compatible API type" }),
                    &[],
                );
            }
            data.insert(
                "id".into(),
                json!(format!("openai-compatible-{api_type}-{uid}")),
            );
            data.insert("type".into(), json!("openai-compatible"));
            data.insert("prefix".into(), json!(prefix));
            data.insert("apiType".into(), json!(api_type));
            data.insert(
                "baseUrl".into(),
                json!(raw_base
                    .filter(|s| !s.is_empty())
                    .unwrap_or(OPENAI_DEFAULT_BASE)),
            );
            data.insert("name".into(), json!(name));
        }
        "custom-embedding" => {
            let base = raw_base
                .filter(|s| !s.is_empty())
                .unwrap_or(OPENAI_DEFAULT_BASE)
                .trim_end_matches('/')
                .trim_end_matches("/embeddings");
            data.insert("id".into(), json!(format!("custom-embedding-{uid}")));
            data.insert("type".into(), json!("custom-embedding"));
            data.insert("prefix".into(), json!(prefix));
            data.insert("baseUrl".into(), json!(base));
            data.insert("name".into(), json!(name));
        }
        "anthropic-compatible" => {
            let base = raw_base
                .filter(|s| !s.is_empty())
                .unwrap_or(ANTHROPIC_DEFAULT_BASE)
                .trim_end_matches('/')
                .trim_end_matches("/messages");
            data.insert("id".into(), json!(format!("anthropic-compatible-{uid}")));
            data.insert("type".into(), json!("anthropic-compatible"));
            data.insert("prefix".into(), json!(prefix));
            data.insert("baseUrl".into(), json!(base));
            data.insert("name".into(), json!(name));
        }
        _ => {
            return json_response(400, &json!({ "error": "Invalid provider node type" }), &[]);
        }
    }

    match state.db.create_provider_node(data).await {
        Ok(node) => json_response(201, &json!({ "node": node }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to create provider node" }),
            &[],
        ),
    }
}

/// `PUT /api/provider-nodes/{id}`.
pub async fn update_node(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(node) = state.db.get_provider_node_by_id(&id).await.ok().flatten() else {
        return json_response(404, &json!({ "error": "Provider node not found" }), &[]);
    };

    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    };
    let Some(prefix) = body
        .get("prefix")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Prefix is required" }), &[]);
    };
    let node_type = node.get("type").and_then(Value::as_str).unwrap_or("");
    let api_type = body.get("apiType").and_then(Value::as_str).unwrap_or("");
    if node_type == "openai-compatible" && !matches!(api_type, "chat" | "responses") {
        return json_response(
            400,
            &json!({ "error": "Invalid OpenAI compatible API type" }),
            &[],
        );
    }
    let Some(raw_base) = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Base URL is required" }), &[]);
    };

    let sanitized_base = match node_type {
        "anthropic-compatible" => raw_base.trim_end_matches('/').trim_end_matches("/messages"),
        "custom-embedding" => raw_base
            .trim_end_matches('/')
            .trim_end_matches("/embeddings"),
        _ => raw_base,
    };

    let mut updates = Map::new();
    updates.insert("name".into(), json!(name));
    updates.insert("prefix".into(), json!(prefix));
    updates.insert("baseUrl".into(), json!(sanitized_base));
    if node_type == "openai-compatible" {
        updates.insert("apiType".into(), json!(api_type));
    }

    let updated = match state.db.update_provider_node(&id, updates).await {
        Ok(Some(u)) => u,
        Ok(None) => return json_response(404, &json!({ "error": "Provider node not found" }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to update provider node" }),
                &[],
            )
        }
    };

    // Propagate node metadata to all child connections
    if let Ok(conns) = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some(id.clone()),
            is_active: None,
        })
        .await
    {
        for conn in conns {
            let mut psd = conn.provider_specific_data();
            psd.insert("prefix".into(), json!(prefix));
            if node_type == "openai-compatible" {
                psd.insert("apiType".into(), json!(api_type));
            }
            psd.insert("baseUrl".into(), json!(sanitized_base));
            psd.insert("nodeName".into(), json!(name));
            let mut patch = Map::new();
            patch.insert("providerSpecificData".into(), Value::Object(psd));
            let _ = state.db.update_provider_connection(&conn.id, patch).await;
        }
    }

    json_response(200, &json!({ "node": updated }), &[])
}

/// `DELETE /api/provider-nodes/{id}`.
pub async fn delete_node(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if state
        .db
        .get_provider_node_by_id(&id)
        .await
        .ok()
        .flatten()
        .is_none()
    {
        return json_response(404, &json!({ "error": "Provider node not found" }), &[]);
    }
    if let Ok(conns) = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some(id.clone()),
            is_active: None,
        })
        .await
    {
        for conn in conns {
            let _ = state.db.delete_provider_connection(&conn.id).await;
        }
    }
    match state.db.delete_provider_node(&id).await {
        Ok(Some(_)) => json_response(200, &json!({ "success": true }), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Provider node not found" }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to delete provider node" }),
            &[],
        ),
    }
}

/// `POST /api/provider-nodes/validate` — validate a custom OpenAI/Anthropic-compatible base URL & API key.
pub async fn validate_node(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(base_url) = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "baseUrl is required" }), &[]);
    };
    let api_key = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let node_type = body
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("openai-compatible");
    let root = base_url.trim_end_matches('/');
    let probe_url = format!("{root}/models");
    let client = match state.http.client_for(&probe_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(200, &json!({ "valid": false, "error": e }), &[]),
    };
    let mut req = client.get(&probe_url).header("User-Agent", "9Router");
    if node_type == "anthropic-compatible" {
        if !api_key.is_empty() {
            req = req
                .header("x-api-key", api_key)
                .header("Authorization", format!("Bearer {api_key}"));
        }
        req = req.header("anthropic-version", "2023-06-01");
    } else if !api_key.is_empty() {
        req = req.header("Authorization", format!("Bearer {api_key}"));
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), req.send()).await {
        Ok(Ok(resp)) => {
            let status = resp.status().as_u16();
            let valid = status != 401 && status != 403 && status < 500;
            json_response(
                200,
                &json!({
                    "valid": valid,
                    "status": status,
                    "error": if valid { Value::Null } else { json!(format!("Upstream returned HTTP {status}")) },
                }),
                &[],
            )
        }
        Ok(Err(e)) => json_response(200, &json!({ "valid": false, "error": e.to_string() }), &[]),
        Err(_) => json_response(
            200,
            &json!({ "valid": false, "error": "Node validation timed out" }),
            &[],
        ),
    }
}

//! Provider connection CRUD endpoints: `GET/POST /api/providers`,
//! `GET/PUT/DELETE /api/providers/{id}`
//! (reference: `src/app/api/providers/route.js`, `src/app/api/providers/[id]/route.js`,
//! `src/lib/providerConnectionResponse.js`).

use crate::db::{Connection, ConnectionFilter, DbError};
use crate::error::json_response;
use crate::registry;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Redact secret credential fields before sending a connection to clients
/// (`toProviderConnectionResponse`).
pub fn to_provider_connection_response(conn: &Connection) -> Value {
    let mut val = conn.to_value();
    if let Some(obj) = val.as_object_mut() {
        for secret_key in ["apiKey", "accessToken", "refreshToken", "idToken"] {
            obj.remove(secret_key);
        }
        if let Some(Value::Object(psd)) = obj.get_mut("providerSpecificData") {
            psd.remove("sessionToken");
            psd.remove("opendesignControlKey");
            psd.remove("dpopJwk");
        }
    }
    val
}

/// `GET /api/providers`.
pub async fn list_providers(State(state): State<AppState>) -> Response {
    let connections = match state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        Ok(c) => c,
        Err(_) => return json_response(500, &json!({ "error": "Failed to fetch providers" }), &[]),
    };

    let mut node_names: HashMap<String, String> = HashMap::new();
    if let Ok(nodes) = state.db.get_provider_nodes(None).await {
        for node in nodes {
            if let (Some(id), Some(name)) = (
                node.get("id").and_then(Value::as_str),
                node.get("name").and_then(Value::as_str),
            ) {
                node_names.insert(id.to_string(), name.to_string());
            }
        }
    }

    let safe: Vec<Value> = connections
        .iter()
        .map(|c| {
            let mut v = to_provider_connection_response(c);
            let is_compat = registry::is_openai_compatible(&c.provider)
                || registry::is_anthropic_compatible(&c.provider);
            if is_compat {
                let enriched = c
                    .name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| node_names.get(&c.provider).cloned())
                    .or_else(|| {
                        c.provider_specific_data()
                            .get("nodeName")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| c.provider.clone());
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("name".into(), json!(enriched));
                }
            }
            v
        })
        .collect();

    json_response(200, &json!({ "connections": safe }), &[])
}

/// `POST /api/providers`.
pub async fn create_provider(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let raw_provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_provider.is_empty() {
        return json_response(400, &json!({ "error": "Invalid provider" }), &[]);
    }
    let provider = registry::resolve_provider_alias(raw_provider);

    let proxy_enabled = body.get("connectionProxyEnabled") == Some(&Value::Bool(true));
    let proxy_url = body
        .get("connectionProxyUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let no_proxy = body
        .get("connectionNoProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    if proxy_enabled && proxy_url.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Connection proxy URL is required when connection proxy is enabled" }),
            &[],
        );
    }

    let is_compat_openai = registry::is_openai_compatible(&provider);
    let is_compat_anthropic = registry::is_anthropic_compatible(&provider);
    let is_compat_embed = registry::is_custom_embedding(&provider);
    let reg_entry = registry::entry(&provider);
    if reg_entry.is_none() && !is_compat_openai && !is_compat_anthropic && !is_compat_embed {
        return json_response(400, &json!({ "error": "Invalid provider" }), &[]);
    }

    let auth_type_in = body
        .get("authType")
        .and_then(Value::as_str)
        .unwrap_or("apikey");
    let api_key = body.get("apiKey").and_then(Value::as_str).unwrap_or("");
    let access_token = body
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    if auth_type_in != "oauth"
        && api_key.is_empty()
        && access_token.is_empty()
        && provider != "ollama-local"
    {
        return json_response(400, &json!({ "error": "API Key is required" }), &[]);
    }

    let default_name = reg_entry
        .and_then(|e| e.display.as_ref())
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let conn_name = body
        .get("name")
        .or_else(|| body.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or(default_name);
    let Some(name) = conn_name else {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    };

    let mut psd = body
        .get("providerSpecificData")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if is_compat_openai || is_compat_anthropic || is_compat_embed {
        let Some(node) = state
            .db
            .get_provider_node_by_id(&provider)
            .await
            .ok()
            .flatten()
        else {
            let label = if is_compat_openai {
                "OpenAI Compatible"
            } else if is_compat_anthropic {
                "Anthropic Compatible"
            } else {
                "Custom Embedding"
            };
            return json_response(
                404,
                &json!({ "error": format!("{label} node not found") }),
                &[],
            );
        };
        if let Some(v) = node.get("prefix") {
            psd.insert("prefix".into(), v.clone());
        }
        if is_compat_openai {
            if let Some(v) = node.get("apiType") {
                psd.insert("apiType".into(), v.clone());
            }
        }
        if let Some(v) = node.get("baseUrl") {
            psd.insert("baseUrl".into(), v.clone());
        }
        if let Some(v) = node.get("name") {
            psd.insert("nodeName".into(), v.clone());
        }
    }

    psd.insert("connectionProxyEnabled".into(), json!(proxy_enabled));
    psd.insert("connectionProxyUrl".into(), json!(proxy_url));
    psd.insert("connectionNoProxy".into(), json!(no_proxy));

    let allow_overwrite = body.get("id").is_some_and(|v| !v.is_null())
        || body.get("allowOverwrite") == Some(&Value::Bool(true))
        || body.get("overwrite") == Some(&Value::Bool(true));

    let mut data = Map::new();
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!(auth_type_in));
    data.insert("name".into(), json!(name));
    if !api_key.is_empty() {
        data.insert("apiKey".into(), json!(api_key));
    }
    if !access_token.is_empty() {
        data.insert("accessToken".into(), json!(access_token));
    }
    if let Some(rt) = body.get("refreshToken").and_then(Value::as_str) {
        data.insert("refreshToken".into(), json!(rt));
    }
    if let Some(em) = body.get("email").and_then(Value::as_str) {
        data.insert("email".into(), json!(em));
    }
    if let Some(p) = body.get("priority") {
        data.insert("priority".into(), p.clone());
    }
    if let Some(gp) = body.get("globalPriority") {
        data.insert("globalPriority".into(), gp.clone());
    }
    if let Some(dm) = body.get("defaultModel") {
        data.insert("defaultModel".into(), dm.clone());
    }
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("isActive".into(), json!(true));
    data.insert(
        "testStatus".into(),
        body.get("testStatus")
            .cloned()
            .unwrap_or_else(|| json!("unknown")),
    );
    data.insert("allowOverwrite".into(), json!(allow_overwrite));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            201,
            &json!({ "connection": to_provider_connection_response(&conn) }),
            &[],
        ),
        Err(DbError::Conflict {
            code,
            message,
            existing_id,
        }) => json_response(
            409,
            &json!({
                "error": message,
                "code": code,
                "existingId": existing_id,
            }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to create provider" }), &[]),
    }
}

/// `GET /api/providers/{id}`.
pub async fn get_provider(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(conn)) => json_response(
            200,
            &json!({ "connection": to_provider_connection_response(&conn) }),
            &[],
        ),
        Ok(None) => json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch connection" }), &[]),
    }
}

/// `PUT /api/providers/{id}`.
pub async fn update_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let existing = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch connection" }), &[])
        }
    };

    let has_proxy = body.get("connectionProxyEnabled").is_some()
        || body.get("connectionProxyUrl").is_some()
        || body.get("connectionNoProxy").is_some();
    if has_proxy
        && body.get("connectionProxyEnabled") == Some(&Value::Bool(true))
        && body
            .get("connectionProxyUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
    {
        return json_response(
            400,
            &json!({ "error": "Connection proxy URL is required when connection proxy is enabled" }),
            &[],
        );
    }

    let mut patch = Map::new();
    for field in [
        "name",
        "priority",
        "globalPriority",
        "defaultModel",
        "isActive",
        "testStatus",
        "lastError",
        "lastErrorAt",
    ] {
        if let Some(v) = body.get(field) {
            patch.insert(field.to_string(), v.clone());
        }
    }
    if existing.auth_type == "apikey" {
        if let Some(key) = body
            .get("apiKey")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            patch.insert("apiKey".into(), json!(key));
        }
    }

    if body.get("providerSpecificData").is_some() || has_proxy {
        let mut merged_psd = existing.provider_specific_data();
        if let Some(incoming) = body.get("providerSpecificData").and_then(Value::as_object) {
            for (k, v) in incoming {
                merged_psd.insert(k.clone(), v.clone());
            }
        }
        if has_proxy {
            merged_psd.insert(
                "connectionProxyEnabled".into(),
                json!(body.get("connectionProxyEnabled") == Some(&Value::Bool(true))),
            );
            merged_psd.insert(
                "connectionProxyUrl".into(),
                json!(body
                    .get("connectionProxyUrl")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")),
            );
            merged_psd.insert(
                "connectionNoProxy".into(),
                json!(body
                    .get("connectionNoProxy")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")),
            );
        }
        patch.insert("providerSpecificData".into(), Value::Object(merged_psd));
    }

    match state.db.update_provider_connection(&id, patch).await {
        Ok(Some(updated)) => json_response(
            200,
            &json!({ "connection": to_provider_connection_response(&updated) }),
            &[],
        ),
        Ok(None) => json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update connection" }), &[]),
    }
}

/// `DELETE /api/providers/{id}`.
pub async fn delete_provider(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.delete_provider_connection(&id).await {
        Ok(true) => json_response(
            200,
            &json!({ "message": "Connection deleted successfully" }),
            &[],
        ),
        Ok(false) => json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete connection" }), &[]),
    }
}

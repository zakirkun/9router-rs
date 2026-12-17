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

fn models_error_message(status: u16) -> String {
    match status {
        401 | 403 => "API key unauthorized".to_string(),
        404 => "/models endpoint not found - try chat validation with model ID".to_string(),
        500..=599 => "Server error - try again later".to_string(),
        _ => format!("Unexpected response ({status})"),
    }
}

fn chat_error_message(status: u16) -> String {
    match status {
        401 | 403 => "API key unauthorized".to_string(),
        400 => "Invalid model or bad request".to_string(),
        404 => "Chat endpoint not found".to_string(),
        500..=599 => "Server error - try again later".to_string(),
        _ => format!("Chat request failed ({status})"),
    }
}

/// `POST /api/provider-nodes/validate` — matches `src/app/api/provider-nodes/validate/route.js`.
pub async fn validate_node(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    axum::Extension(peer): axum::Extension<crate::server::peer::PeerInfo>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "error": "Base URL and API key required" }),
            &[],
        );
    };
    let base_url = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let api_key = body
        .get("apiKey")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (Some(base_url), Some(api_key)) = (base_url, api_key) else {
        return json_response(
            400,
            &json!({ "error": "Base URL and API key required" }),
            &[],
        );
    };
    let Ok(parsed_url) = url::Url::parse(base_url) else {
        return json_response(400, &json!({ "error": "Invalid URL format" }), &[]);
    };
    if !matches!(parsed_url.scheme(), "http" | "https") {
        return json_response(400, &json!({ "error": "Invalid URL format" }), &[]);
    }
    if !peer.is_local_request(&headers)
        && parsed_url
            .host_str()
            .is_none_or(crate::util::is_loopback_hostname)
    {
        return json_response(400, &json!({ "error": "URL not allowed" }), &[]);
    }

    let node_type = body
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("openai-compatible");
    let model_id = body
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let timeout = std::time::Duration::from_secs(10);

    // Custom Embedding Validation — POST /embeddings directly
    if node_type == "custom-embedding" {
        let Some(mid) = model_id else {
            return json_response(
                200,
                &json!({ "valid": false, "error": "Model ID required for embedding validation" }),
                &[],
            );
        };
        let normalized_base = base_url.trim_end_matches('/');
        let embed_url = format!("{normalized_base}/embeddings");
        let client = match state.http.client_for(&embed_url, None) {
            Ok(c) => c,
            Err(e) => return json_response(500, &json!({ "valid": false, "error": e }), &[]),
        };
        return match tokio::time::timeout(
            timeout,
            client
                .post(&embed_url)
                .header("Authorization", format!("Bearer {api_key}"))
                .json(&json!({ "model": mid, "input": "ping" }))
                .send(),
        )
        .await
        {
            Ok(Ok(resp)) => {
                let status = resp.status().as_u16();
                if resp.status().is_success() {
                    let data: Value = resp.json().await.unwrap_or(Value::Null);
                    let dims = data
                        .pointer("/data/0/embedding")
                        .and_then(Value::as_array)
                        .map(Vec::len);
                    json_response(
                        200,
                        &json!({ "valid": true, "method": "embeddings", "dimensions": dims }),
                        &[],
                    )
                } else if status == 401 || status == 403 {
                    json_response(
                        200,
                        &json!({ "valid": false, "error": "API key unauthorized" }),
                        &[],
                    )
                } else {
                    let err_body = resp.text().await.unwrap_or_default();
                    let snippet: String = err_body.chars().take(200).collect();
                    let msg = if snippet.is_empty() {
                        format!("Embeddings request failed ({status})")
                    } else {
                        format!("Embeddings request failed ({status}): {snippet}")
                    };
                    json_response(
                        200,
                        &json!({ "valid": false, "error": msg, "method": "embeddings" }),
                        &[],
                    )
                }
            }
            Ok(Err(e)) => {
                json_response(500, &json!({ "valid": false, "error": e.to_string() }), &[])
            }
            Err(_) => json_response(
                500,
                &json!({ "valid": false, "error": "Request timeout (>10s) - provider node not responding" }),
                &[],
            ),
        };
    }

    // Anthropic-compatible & OpenAI-compatible validation
    let mut normalized_base = base_url.trim_end_matches('/').to_string();
    if node_type == "anthropic-compatible" && normalized_base.ends_with("/messages") {
        normalized_base.truncate(normalized_base.len() - "/messages".len());
    }
    let models_url = format!("{normalized_base}/models");
    let client = match state.http.client_for(&models_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "valid": false, "error": e }), &[]),
    };
    let mut req = client.get(&models_url);
    if node_type == "anthropic-compatible" {
        req = req
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Authorization", format!("Bearer {api_key}"));
    } else {
        req = req.header("Authorization", format!("Bearer {api_key}"));
    }

    match tokio::time::timeout(timeout, req.send()).await {
        Ok(Ok(resp)) => {
            if resp.status().is_success() {
                return json_response(200, &json!({ "valid": true }), &[]);
            }
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                return json_response(
                    200,
                    &json!({ "valid": false, "error": "API key unauthorized" }),
                    &[],
                );
            }
            if let Some(mid) = model_id {
                let chat_url = format!("{normalized_base}/chat/completions");
                let mut chat_req = client
                    .post(&chat_url)
                    .header("Authorization", format!("Bearer {api_key}"))
                    .json(&json!({
                        "model": mid,
                        "messages": [{ "role": "user", "content": "ping" }],
                        "max_tokens": 1
                    }));
                if node_type == "anthropic-compatible" {
                    chat_req = chat_req
                        .header("x-api-key", api_key)
                        .header("anthropic-version", "2023-06-01");
                }
                if let Ok(Ok(chat_resp)) = tokio::time::timeout(timeout, chat_req.send()).await {
                    if chat_resp.status().is_success() {
                        return json_response(
                            200,
                            &json!({ "valid": true, "method": "chat" }),
                            &[],
                        );
                    }
                    return json_response(
                        200,
                        &json!({
                            "valid": false,
                            "error": chat_error_message(chat_resp.status().as_u16()),
                            "method": "chat",
                        }),
                        &[],
                    );
                }
            }
            json_response(
                200,
                &json!({ "valid": false, "error": models_error_message(status) }),
                &[],
            )
        }
        Ok(Err(e)) => json_response(500, &json!({ "valid": false, "error": e.to_string() }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "valid": false, "error": "Request timeout (>10s) - provider node not responding" }),
            &[],
        ),
    }
}

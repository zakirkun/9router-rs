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

    let proxy_pool_id: Option<String> = match body.get("proxyPoolId") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v
                .as_str()
                .map(str::trim)
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string().trim().to_string());
            if s.is_empty() || s == "__none__" {
                None
            } else {
                match state.db.get_proxy_pool_by_id(&s).await {
                    Ok(Some(_)) => Some(s),
                    _ => {
                        return json_response(
                            400,
                            &json!({ "error": "Proxy pool not found" }),
                            &[],
                        );
                    }
                }
            }
        }
    };

    let is_compat_openai = registry::is_openai_compatible(&provider);
    let is_compat_anthropic = registry::is_anthropic_compatible(&provider);
    let is_compat_embed = registry::is_custom_embedding(&provider);
    let reg_entry = registry::entry(&provider);
    if reg_entry.is_none() && !is_compat_openai && !is_compat_anthropic && !is_compat_embed {
        return json_response(400, &json!({ "error": "Invalid provider" }), &[]);
    }

    let is_web_cookie = reg_entry
        .and_then(|e| e.auth_type.as_deref())
        .is_some_and(|a| a == "cookie")
        || matches!(provider.as_str(), "grok-web" | "perplexity-web");
    let auth_type_in = body
        .get("authType")
        .and_then(Value::as_str)
        .unwrap_or(if is_web_cookie { "cookie" } else { "apikey" });
    let api_key = body.get("apiKey").and_then(Value::as_str).unwrap_or("");
    let access_token = body
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    let api_key_sub_field = reg_entry
        .and_then(|e| e.extra.get("apiKeyOptionalWith"))
        .and_then(Value::as_str);
    let has_api_key_substitute = api_key_sub_field.is_some_and(|f| {
        body.get("providerSpecificData")
            .and_then(|psd| psd.get(f))
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    });
    if auth_type_in != "oauth"
        && api_key.is_empty()
        && access_token.is_empty()
        && provider != "ollama-local"
        && !registry::is_no_auth_provider(&provider)
        && !crate::executor::bedrock::is_bedrock_provider(&provider)
        && !has_api_key_substitute
    {
        let label = if is_web_cookie {
            "Cookie value"
        } else {
            "API Key"
        };
        return json_response(
            400,
            &json!({ "error": format!("{label} is required") }),
            &[],
        );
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
    if let Some(pid) = proxy_pool_id {
        psd.insert("proxyPoolId".into(), json!(pid));
    } else {
        psd.remove("proxyPoolId");
    }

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

    let has_proxy_pool = body.get("proxyPoolId").is_some();
    let next_proxy_pool: Option<String> = if has_proxy_pool {
        match body.get("proxyPoolId") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let s = v
                    .as_str()
                    .map(str::trim)
                    .map(str::to_string)
                    .unwrap_or_else(|| v.to_string().trim().to_string());
                if s.is_empty() || s == "__none__" {
                    None
                } else {
                    match state.db.get_proxy_pool_by_id(&s).await {
                        Ok(Some(_)) => Some(s),
                        _ => {
                            return json_response(
                                400,
                                &json!({ "error": "Proxy pool not found" }),
                                &[],
                            );
                        }
                    }
                }
            }
        }
    } else {
        None
    };

    if body.get("providerSpecificData").is_some() || has_proxy || has_proxy_pool {
        let mut merged_psd = existing.provider_specific_data();
        let is_aws = crate::executor::bedrock::is_bedrock_provider(&existing.provider);
        if let Some(incoming) = body.get("providerSpecificData").and_then(Value::as_object) {
            for (k, v) in incoming {
                if is_aws && k == "sessionToken" {
                    if v.as_str() == Some("") {
                        continue;
                    }
                    if v.is_null() {
                        merged_psd.remove("sessionToken");
                        continue;
                    }
                }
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
        if has_proxy_pool {
            if let Some(pid) = next_proxy_pool {
                merged_psd.insert("proxyPoolId".into(), json!(pid));
            } else {
                merged_psd.remove("proxyPoolId");
            }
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

/// `POST /api/providers/{id}/test` — probe an existing connection and update its
/// `testStatus`, `lastTested`, and `lastError` in SQLite.
pub async fn test_provider(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch connection" }), &[])
        }
    };

    let now = crate::db::now_iso();
    let psd = conn.provider_specific_data();
    let (valid, err_msg) = probe_connection(&state, &conn, &psd).await;

    let mut patch = Map::new();
    patch.insert(
        "testStatus".into(),
        json!(if valid { "active" } else { "error" }),
    );
    patch.insert("lastTested".into(), json!(now));
    patch.insert(
        "lastError".into(),
        match &err_msg {
            Some(m) => json!(m),
            None => Value::Null,
        },
    );
    if !valid {
        patch.insert("lastErrorAt".into(), json!(now));
    }
    let _ = state.db.update_provider_connection(&id, patch).await;

    json_response(
        200,
        &json!({
            "valid": valid,
            "error": err_msg,
            "refreshed": false,
        }),
        &[],
    )
}

async fn probe_connection(
    state: &AppState,
    conn: &Connection,
    psd: &Map<String, Value>,
) -> (bool, Option<String>) {
    let provider = conn.provider.as_str();
    let timeout = std::time::Duration::from_secs(15);

    // AWS Bedrock SigV4 credential probe (`GET bedrock.{region}/foundation-models`)
    if crate::executor::bedrock::is_bedrock_provider(provider) {
        let creds = crate::types::Credentials::from_connection(conn);
        return crate::executor::bedrock::probe_bedrock_credentials(&state.http, &creds).await;
    }

    // OAuth expiry check if token + expiry exist without a dedicated probe endpoint
    if conn.auth_type == "oauth" && matches!(provider, "claude" | "kiro" | "kimi" | "kimi-coding") {
        let has_tok = conn.access_token().is_some();
        if !has_tok {
            return (false, Some("No OAuth access token stored".to_string()));
        }
        if let Some(exp) = conn
            .str_field("expiresAt")
            .and_then(crate::util::parse_iso_ms)
        {
            if exp <= chrono::Utc::now().timestamp_millis()
                && conn.str_field("refreshToken").is_none()
            {
                return (false, Some("OAuth token expired".to_string()));
            }
        }
        return (true, None);
    }

    let (url, auth_header): (String, Option<(&'static str, String)>) = if provider == "ollama-local"
    {
        let host = psd
            .get("baseUrl")
            .or_else(|| psd.get("ollamaHost"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("http://localhost:11434")
            .trim_end_matches('/');
        (format!("{host}/api/tags"), None)
    } else if provider == "github" {
        let tok = conn
            .access_token()
            .or_else(|| conn.api_key())
            .unwrap_or("")
            .to_string();
        (
            "https://api.github.com/user".to_string(),
            Some(("Authorization", format!("Bearer {tok}"))),
        )
    } else if matches!(provider, "gemini-cli" | "antigravity") {
        let tok = conn.access_token().unwrap_or("").to_string();
        (
            "https://www.googleapis.com/oauth2/v1/userinfo?alt=json".to_string(),
            Some(("Authorization", format!("Bearer {tok}"))),
        )
    } else if provider == "gemini" {
        let key = conn.api_key().or_else(|| conn.access_token()).unwrap_or("");
        (
            format!("https://generativelanguage.googleapis.com/v1beta/models?key={key}"),
            None,
        )
    } else if provider == "anthropic" || registry::is_anthropic_compatible(provider) {
        let base = psd
            .get("baseUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.anthropic.com/v1")
            .trim_end_matches('/');
        let key = conn
            .api_key()
            .or_else(|| conn.access_token())
            .unwrap_or("")
            .to_string();
        (format!("{base}/models"), Some(("x-api-key", key)))
    } else {
        let base = if registry::is_openai_compatible(provider) {
            psd.get("baseUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.openai.com/v1")
                .to_string()
        } else {
            registry::transport(provider)
                .and_then(|t| t.base_url.clone().or_else(|| t.base_urls.first().cloned()))
                .unwrap_or_else(|| "https://api.openai.com/v1".to_string())
        };
        let root = base
            .trim_end_matches('/')
            .trim_end_matches("/chat/completions")
            .trim_end_matches("/responses");
        let tok = conn
            .api_key()
            .or_else(|| conn.access_token())
            .unwrap_or("")
            .to_string();
        (
            format!("{root}/models"),
            if tok.is_empty() {
                None
            } else {
                Some(("Authorization", format!("Bearer {tok}")))
            },
        )
    };

    let client = match state.http.client_for(&url, None) {
        Ok(c) => c,
        Err(e) => return (false, Some(e)),
    };
    let mut req = client.get(&url).header("User-Agent", "9Router");
    if let Some((hk, hv)) = auth_header {
        req = req.header(hk, hv);
    }
    if provider == "anthropic" || registry::is_anthropic_compatible(provider) {
        req = req.header("anthropic-version", "2023-06-01");
    }

    match tokio::time::timeout(timeout, req.send()).await {
        Ok(Ok(resp)) => {
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                (true, None)
            } else if status == 401 || status == 403 {
                (
                    false,
                    Some(format!("Authentication failed (HTTP {status})")),
                )
            } else if status == 404 || status == 405 {
                // Some OpenAI-compatible gateways don't implement GET /models; non-401 proves host reachable.
                (true, None)
            } else {
                (false, Some(format!("Upstream returned HTTP {status}")))
            }
        }
        Ok(Err(e)) => (false, Some(e.to_string())),
        Err(_) => (false, Some("Connection test timed out".to_string())),
    }
}

/// `GET /api/providers/{id}/overrides` — matches `src/app/api/providers/[id]/overrides/route.js`.
pub async fn get_provider_overrides(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> Response {
    let id = registry::resolve_provider_alias(&raw_id);
    let settings = state.db.get_settings().await.unwrap_or_default();
    let overrides = settings
        .provider_overrides(&id)
        .or_else(|| settings.provider_overrides(&raw_id))
        .cloned()
        .map(Value::Object)
        .unwrap_or_else(|| json!({}));
    let builtin_headers: Map<String, Value> = registry::transport(&id)
        .map(|t| {
            t.headers
                .iter()
                .map(|(k, v)| (k.clone(), json!(v)))
                .collect()
        })
        .unwrap_or_default();
    let headers_obj = overrides
        .get("headers")
        .cloned()
        .unwrap_or_else(|| json!({}));
    json_response(
        200,
        &json!({
            "headers": headers_obj,
            "builtinHeaders": Value::Object(builtin_headers),
        }),
        &[],
    )
}

const MAX_OVERRIDE_HEADERS: usize = 20;
const MAX_OVERRIDE_HEADER_VALUE_LEN: usize = 8192;
const BLOCKED_OVERRIDE_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "content-type",
    "connection",
    "transfer-encoding",
    "authorization",
    "cookie",
];

/// `PUT /api/providers/{id}/overrides` — matches `src/app/api/providers/[id]/overrides/route.js`.
pub async fn update_provider_overrides(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let id = registry::resolve_provider_alias(&raw_id);
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let headers_field = body.get("headers");
    let mut clean_headers = Map::new();
    if let Some(hv) = headers_field.filter(|v| !v.is_null()) {
        let Some(hdrs) = hv.as_object() else {
            return json_response(400, &json!({ "error": "headers must be an object" }), &[]);
        };
        let entries: Vec<(&String, &Value)> = hdrs
            .iter()
            .filter(|(_, v)| !v.is_null() && v.as_str() != Some(""))
            .collect();
        if entries.len() > MAX_OVERRIDE_HEADERS {
            return json_response(
                400,
                &json!({ "error": format!("Too many headers (max {MAX_OVERRIDE_HEADERS})") }),
                &[],
            );
        }
        for (name, val) in entries {
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return json_response(
                    400,
                    &json!({ "error": format!("Invalid header name: {name}") }),
                    &[],
                );
            }
            let Some(val_str) = val.as_str() else {
                return json_response(
                    400,
                    &json!({ "error": format!("Invalid value for header {name}") }),
                    &[],
                );
            };
            if val_str.contains('\r') || val_str.contains('\n') {
                return json_response(
                    400,
                    &json!({ "error": format!("Invalid value for header {name}") }),
                    &[],
                );
            }
            if val_str.len() > MAX_OVERRIDE_HEADER_VALUE_LEN {
                return json_response(
                    400,
                    &json!({ "error": format!("Header {name} value too long (max {MAX_OVERRIDE_HEADER_VALUE_LEN})") }),
                    &[],
                );
            }
            let lower = name.to_ascii_lowercase();
            if BLOCKED_OVERRIDE_HEADERS.contains(&lower.as_str()) {
                return json_response(
                    400,
                    &json!({ "error": format!("Header {name} cannot be overridden") }),
                    &[],
                );
            }
            clean_headers.insert(name.clone(), json!(val_str));
        }
    }

    let settings = state.db.get_settings().await.unwrap_or_default();
    let mut all = settings
        .get("providerOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if clean_headers.is_empty() {
        all.remove(&id);
    } else {
        all.insert(
            id.clone(),
            json!({ "headers": Value::Object(clean_headers.clone()) }),
        );
    }
    let mut patch = Map::new();
    patch.insert("providerOverrides".into(), Value::Object(all));
    match state.db.update_settings(patch).await {
        Ok(_) => json_response(
            200,
            &json!({ "headers": Value::Object(clean_headers) }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to save overrides" }), &[]),
    }
}

/// `POST /api/providers/validate` — validate an API key or AWS Bedrock credentials before saving.
pub async fn validate_provider(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let raw_provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_provider.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Provider and API key required" }),
            &[],
        );
    }
    let provider = registry::resolve_provider_alias(raw_provider);
    let api_key = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let psd = body
        .get("providerSpecificData")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let is_no_auth = registry::is_no_auth_provider(&provider) || provider == "ollama-local";
    let is_bedrock = crate::executor::bedrock::is_bedrock_provider(&provider);
    if !is_no_auth && !is_bedrock && api_key.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Provider and API key required" }),
            &[],
        );
    }

    let mut data = Map::new();
    data.insert("id".into(), json!("validate-probe"));
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!("apikey"));
    if !api_key.is_empty() {
        data.insert("apiKey".into(), json!(api_key));
    }
    data.insert("providerSpecificData".into(), Value::Object(psd.clone()));
    let synthetic = Connection::from_value(&data);

    let (valid, err_msg) = probe_connection(&state, &synthetic, &psd).await;
    json_response(
        200,
        &json!({
            "valid": valid,
            "error": if valid { Value::Null } else { json!(err_msg.unwrap_or_else(|| "Invalid API key".into())) },
        }),
        &[],
    )
}

/// `POST /api/providers/test-batch` — test active connections filtered by `mode`
/// (`provider`, `oauth`, `free`, `apikey`, `compatible`, `all`).
pub async fn test_batch(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(mode) = body.get("mode").and_then(Value::as_str).map(str::trim) else {
        return json_response(400, &json!({ "error": "mode is required" }), &[]);
    };
    let provider_id = body
        .get("providerId")
        .and_then(Value::as_str)
        .map(registry::resolve_provider_alias);

    let all = match state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: None,
            is_active: Some(true),
        })
        .await
    {
        Ok(list) => list,
        Err(_) => return json_response(500, &json!({ "error": "Batch test failed" }), &[]),
    };

    let targets: Vec<Connection> = match mode {
        "provider" => all
            .into_iter()
            .filter(|c| provider_id.as_deref() == Some(c.provider.as_str()))
            .collect(),
        "oauth" => all.into_iter().filter(|c| c.auth_type == "oauth").collect(),
        "free" => all
            .into_iter()
            .filter(|c| {
                registry::entry(&c.provider).and_then(|e| e.category.as_deref()) == Some("free")
            })
            .collect(),
        "apikey" => all
            .into_iter()
            .filter(|c| c.auth_type == "apikey")
            .collect(),
        "compatible" => all
            .into_iter()
            .filter(|c| {
                registry::is_openai_compatible(&c.provider)
                    || registry::is_anthropic_compatible(&c.provider)
            })
            .collect(),
        "all" => all,
        _ => {
            return json_response(
                400,
                &json!({ "error": "Invalid mode. Use: provider, oauth, free, apikey, compatible, all" }),
                &[],
            )
        }
    };

    let mut results = Vec::with_capacity(targets.len());
    let mut passed = 0usize;
    for conn in &targets {
        let started = std::time::Instant::now();
        let psd = conn.provider_specific_data();
        let (valid, err_msg) = probe_connection(&state, conn, &psd).await;
        let latency_ms = started.elapsed().as_millis() as u64;
        if valid {
            passed += 1;
        }
        let tested_at = crate::db::now_iso();
        let mut patch = Map::new();
        patch.insert(
            "testStatus".into(),
            json!(if valid { "active" } else { "error" }),
        );
        patch.insert("lastTested".into(), json!(tested_at));
        patch.insert(
            "lastError".into(),
            err_msg.as_deref().map(|m| json!(m)).unwrap_or(Value::Null),
        );
        let _ = state.db.update_provider_connection(&conn.id, patch).await;

        results.push(json!({
            "provider": conn.provider,
            "connectionId": conn.id,
            "connectionName": conn.display_name(),
            "authType": conn.auth_type,
            "valid": valid,
            "latencyMs": latency_ms,
            "error": err_msg,
            "testedAt": tested_at,
        }));
    }

    let total = results.len();
    json_response(
        200,
        &json!({
            "mode": mode,
            "providerId": provider_id,
            "results": results,
            "testedAt": crate::db::now_iso(),
            "summary": {
                "total": total,
                "passed": passed,
                "failed": total.saturating_sub(passed),
            },
        }),
        &[],
    )
}

/// `POST /api/providers/reorder` — update connection priorities in order (`{ ids: [...] }`).
pub async fn reorder_providers(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let ids = body
        .get("ids")
        .or_else(|| body.get("order"))
        .or_else(|| body.get("connectionIds"))
        .and_then(Value::as_array);
    let Some(ids) = ids else {
        return json_response(400, &json!({ "error": "ids array is required" }), &[]);
    };

    let mut updated = 0usize;
    for (idx, id_val) in ids.iter().enumerate() {
        let Some(id) = id_val.as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let mut patch = Map::new();
        patch.insert("priority".into(), json!((idx + 1) as i64));
        if state
            .db
            .update_provider_connection(id, patch)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            updated += 1;
        }
    }
    json_response(200, &json!({ "success": true, "updated": updated }), &[])
}

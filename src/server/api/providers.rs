//! Provider connection CRUD endpoints: `GET/POST /api/providers`,
//! `GET/PUT/DELETE /api/providers/{id}`
//! (reference: `src/app/api/providers/route.js`, `src/app/api/providers/[id]/route.js`,
//! `src/lib/providerConnectionResponse.js`).

use crate::db::{now_iso, Connection, ConnectionFilter, DbError};
use crate::error::json_response;
use crate::executor::qoder_zed::{
    build_zed_user_auth_header, get_mimo_account_cookie, ZED_CLOUD_BASE_URL, ZED_HEADER_SYSTEM_ID,
};
use crate::executor::{persist_refreshed_credentials_to_db, DefaultExecutor, RefreshedCredentials};
use crate::registry;
use crate::secret::Secret;
use crate::server::api::providers_ext::{
    apply_refreshed_to_creds, apply_relay_url, build_cline_headers, build_commandcode_headers,
    default_model_for_provider, hydrate_creds_proxy, resolve_ollama_local_host,
    resolve_qoder_credentials, resolve_qoder_models, resolve_xiaomi_tokenplan_base_url,
    ANTIGRAVITY_IDE_USER_AGENT, GOOGLE_AI_PLAN_USER_AGENT, GROK_CLI_PAGER_USER_AGENT,
    GROK_CLI_VERSION, KIMI_PLATFORM_MODELS_URL, KIMI_VALIDATION_MODEL, NOUS_CHAT_COMPLETIONS_URL,
    NOUS_VALIDATION_MODEL,
};
use crate::state::AppState;
use crate::translator::request::openai_to_commandcode::openai_to_commandcode_request;
use crate::translator::RequestCtx;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use base64::Engine;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::time::Duration;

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

/// `GET /api/providers` — `?include=models` also returns the saved live catalogs.
pub async fn list_providers(
    State(state): State<AppState>,
    axum::extract::RawQuery(raw_query): axum::extract::RawQuery,
) -> Response {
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

    // `?include=models` also returns the saved live catalog per active provider
    // (reference: `readProviderCatalogs(activeCatalogProviders(connections))`).
    let include_models = raw_query
        .as_deref()
        .unwrap_or_default()
        .split('&')
        .any(|part| matches!(part.split_once('='), Some(("include", "models"))));
    if include_models {
        let providers: std::collections::HashSet<String> = connections
            .iter()
            .filter(|c| crate::catalog_providers::supports_live_catalog(c))
            .map(|c| c.provider.clone())
            .collect();
        let live = state
            .db
            .read_provider_catalogs(&providers)
            .await
            .unwrap_or_default();
        let live_models = crate::catalog_providers::catalog_models_by_provider(&live);
        return json_response(
            200,
            &json!({ "connections": safe, "liveModels": live_models }),
            &[],
        );
    }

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

const CLOUD_CODE_ASSIST_TEST_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
const WEB_IDENTITY_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";
const CHROME_136_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

fn index_to_header_map(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            out.insert(hn, hv);
        }
    }
    out
}

fn url_encode_query_val(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn parse_provider_error_message(body_text: &str, fallback: &str) -> String {
    let trimmed = body_text.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
        let candidate = parsed
            .pointer("/error/message")
            .or_else(|| parsed.get("message"))
            .or_else(|| parsed.get("error"));
        if let Some(v) = candidate {
            if let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                return s.to_string();
            }
            if !v.is_null() {
                return v.to_string();
            }
        }
    }
    trimmed.to_string()
}

fn codex_cli_version() -> String {
    registry::transport("codex")
        .and_then(|t| t.extra.get("cliVersion"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("0.114.0")
        .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OAuthProbeClassification {
    pub valid: bool,
    pub error: Option<String>,
    pub soft: bool,
}

/// Classify an OAuth probe HTTP response as success / soft-success / hard-fail
/// (`classifyOAuthProbeResult` in `src/app/api/providers/[id]/test/testUtils.js`).
pub(crate) fn classify_oauth_probe_result(
    provider: &str,
    status: u16,
    body_text: &str,
) -> OAuthProbeClassification {
    let is_ok = (200..300).contains(&status);
    let (accept_statuses, body_matches, soft_msg): (&[u16], bool, Option<&'static str>) =
        match provider {
            "codex" => (&[400], true, None),
            "google-ai-plan" => {
                let lower = body_text.to_ascii_lowercase();
                let matches = lower.contains("not supported for per-user quota")
                    || lower.contains("aren't supported for this request")
                    || lower.contains("isn't supported for this request");
                (&[400], matches, None)
            }
            "grok-cli" => (
                &[402],
                true,
                if status == 402 {
                    Some("Connected, but Grok Build credits are exhausted (spending limit). Add credits or upgrade SuperGrok.")
                } else {
                    None
                },
            ),
            _ => (&[], true, None),
        };

    let accepted = is_ok || (accept_statuses.contains(&status) && body_matches);
    if !accepted {
        if status == 401 {
            return OAuthProbeClassification {
                valid: false,
                error: Some("Token invalid or revoked".to_string()),
                soft: false,
            };
        }
        if status == 403 {
            return OAuthProbeClassification {
                valid: false,
                error: Some("Access denied".to_string()),
                soft: false,
            };
        }
        return OAuthProbeClassification {
            valid: false,
            error: Some(format!("API returned {status}")),
            soft: false,
        };
    }

    if !is_ok && accept_statuses.contains(&status) {
        if let Some(msg) = soft_msg {
            return OAuthProbeClassification {
                valid: true,
                error: Some(msg.to_string()),
                soft: true,
            };
        }
        return OAuthProbeClassification {
            valid: true,
            error: None,
            soft: false,
        };
    }

    OAuthProbeClassification {
        valid: true,
        error: None,
        soft: false,
    }
}

/// Check if an OAuth connection's token is expired or within its refresh lead window
/// (`shouldRefreshCredentials` in `open-sse/services/oauthCredentialManager.js`).
pub(crate) fn is_oauth_token_expired(provider: &str, creds: &Credentials, now_ms: i64) -> bool {
    let lead_ms = registry::oauth_config(provider)
        .and_then(|o| o.get("refreshLeadMs"))
        .and_then(Value::as_i64)
        .unwrap_or(5 * 60 * 1000);
    if let Some(exp_ms) = creds
        .expires_at
        .as_deref()
        .and_then(crate::util::parse_iso_ms)
    {
        return now_ms + lead_ms >= exp_ms;
    }
    creds.access_token.is_none() && creds.refresh_token.is_some()
}

/// Build the Kimi API-key probe request (`createKimiApiKeyProbe` in `open-sse/services/kimi.js`).
pub(crate) fn build_kimi_api_key_probe(
    api_key: &str,
) -> (
    String,
    &'static str,
    IndexMap<String, String>,
    Option<Value>,
) {
    if !api_key.is_empty() && !api_key.starts_with("sk-kimi-") {
        let mut h = IndexMap::new();
        h.insert("Authorization".into(), format!("Bearer {api_key}"));
        return (KIMI_PLATFORM_MODELS_URL.to_string(), "GET", h, None);
    }
    let url = registry::transport("kimi")
        .and_then(|t| t.base_url.clone())
        .unwrap_or_else(|| "https://api.kimi.com/coding/v1/messages".to_string());
    let mut h = IndexMap::new();
    h.insert("x-api-key".into(), api_key.to_string());
    h.insert("anthropic-version".into(), "2023-06-01".into());
    h.insert("content-type".into(), "application/json".into());
    let body = json!({
        "model": KIMI_VALIDATION_MODEL,
        "max_tokens": 1,
        "messages": [{ "role": "user", "content": "test" }],
    });
    (url, "POST", h, Some(body))
}

fn is_nous_api_key_accepted(status: u16) -> bool {
    (200..300).contains(&status)
}

fn nous_api_key_validation_error(status: u16) -> String {
    if status == 401 || status == 403 {
        "Invalid or inactive API key".to_string()
    } else {
        format!("Unable to verify API key (Nous returned {status})")
    }
}

/// Resolve the simple GET probe URL for registry-backed API key providers.
pub(crate) fn resolve_validate_url_for_provider(
    provider: &str,
    psd: &Map<String, Value>,
) -> Option<String> {
    if provider == "ollama-local" {
        return Some(format!("{}/api/tags", resolve_ollama_local_host(psd)));
    }
    if provider == "xiaomi-tokenplan" {
        return Some(format!("{}/models", resolve_xiaomi_tokenplan_base_url(psd)));
    }
    if let Some(url) = registry::transport(provider)
        .and_then(|t| t.extra.get("validateUrl"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(url.to_string());
    }
    match provider {
        "openai" => Some("https://api.openai.com/v1/models".into()),
        "vercel-ai-gateway" => Some("https://ai-gateway.vercel.sh/v1/models".into()),
        "deepseek" => Some("https://api.deepseek.com/models".into()),
        "groq" => Some("https://api.groq.com/openai/v1/models".into()),
        "mistral" => Some("https://api.mistral.ai/v1/models".into()),
        "xai" => Some("https://api.x.ai/v1/models".into()),
        "nvidia" => Some("https://integrate.api.nvidia.com/v1/models".into()),
        "perplexity" => Some("https://api.perplexity.ai/v1/models".into()),
        "together" => Some("https://api.together.xyz/v1/models".into()),
        "fireworks" => Some("https://api.fireworks.ai/inference/v1/models".into()),
        "cerebras" => Some("https://api.cerebras.ai/v1/models".into()),
        "cohere" => Some("https://api.cohere.ai/v1/models".into()),
        "nebius" => Some("https://api.studio.nebius.ai/v1/models".into()),
        "siliconflow" => Some("https://api.siliconflow.com/v1/models".into()),
        "hyperbolic" => Some("https://api.hyperbolic.xyz/v1/models".into()),
        "ollama" => Some("https://ollama.com/api/tags".into()),
        "assemblyai" => Some("https://api.assemblyai.com/v1/account".into()),
        "nanobanana" => Some("https://api.nanobananaapi.ai/v1/models".into()),
        "chutes" => Some("https://llm.chutes.ai/v1/models".into()),
        "xiaomi-mimo" => Some("https://api.xiaomimimo.com/v1/models".into()),
        _ => None,
    }
}

/// Send an HTTP probe request honoring both connection proxy pools (`client_for`) and
/// Vercel relay rewriting (`apply_relay_url`).
#[allow(clippy::too_many_arguments)] // Shared low-level probe helper carrying client, credentials, HTTP fields, timeout, and redirect policy
async fn send_probe_http(
    state: &AppState,
    creds: Option<&Credentials>,
    method: &str,
    url: &str,
    mut headers: IndexMap<String, String>,
    body: Option<String>,
    timeout: Duration,
    follow_redirects: bool,
) -> Result<(u16, String), String> {
    let target = if let Some(c) = creds {
        apply_relay_url(url, &mut headers, c)
    } else {
        url.to_string()
    };
    let client = if follow_redirects {
        state.http.client_for(&target, creds)?
    } else {
        state.http.no_redirect_client_for(&target, creds)?
    };
    let mut builder = match method {
        "POST" => client.post(&target),
        "PUT" => client.put(&target),
        "HEAD" => client.head(&target),
        _ => client.get(&target),
    };
    builder = builder.headers(index_to_header_map(&headers));
    if let Some(b) = body {
        builder = builder.body(b);
    }
    let resp = tokio::time::timeout(timeout, builder.send())
        .await
        .map_err(|_| "Connection test timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    Ok((status, text))
}

struct ProbeOutcome {
    valid: bool,
    error: Option<String>,
    warning: Option<String>,
    refreshed: bool,
    new_tokens: Option<RefreshedCredentials>,
}

impl ProbeOutcome {
    fn ok() -> Self {
        Self {
            valid: true,
            error: None,
            warning: None,
            refreshed: false,
            new_tokens: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            valid: false,
            error: Some(msg.into()),
            warning: None,
            refreshed: false,
            new_tokens: None,
        }
    }
}

async fn probe_desearch_api_key(
    state: &AppState,
    api_key: &str,
    creds: Option<&Credentials>,
) -> ProbeOutcome {
    let validate_url = registry::entry("desearch")
        .and_then(|e| e.extra.get("searchConfig"))
        .and_then(|c| c.get("validateUrl"))
        .and_then(Value::as_str)
        .unwrap_or("https://api.desearch.ai/desearch/balance");
    let method = registry::entry("desearch")
        .and_then(|e| e.extra.get("searchConfig"))
        .and_then(|c| c.get("method"))
        .and_then(Value::as_str)
        .unwrap_or("GET");
    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), api_key.to_string());
    match send_probe_http(
        state,
        creds,
        method,
        validate_url,
        headers,
        None,
        Duration::from_secs(8),
        false,
    )
    .await
    {
        Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
        Ok((401 | 403, _)) => ProbeOutcome::err("Invalid API key"),
        Ok((st, _)) => {
            ProbeOutcome::err(format!("Unable to verify API key (Desearch returned {st})"))
        }
        Err(_) => ProbeOutcome::err("Unable to reach Desearch to verify API key"),
    }
}

fn cookie_jar_get(raw: &str, name: &str) -> Option<String> {
    for part in raw.split(';') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn decode_jwt_payload_value(token: &str) -> Option<Value> {
    let stripped = token.strip_prefix("base64-").unwrap_or(token);
    let b64 = stripped.split('.').nth(1)?;
    let trimmed = b64.trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn has_web_identity_probe(provider: &str) -> bool {
    matches!(
        provider,
        "deepseek-web" | "chatgpt-web" | "grok-web" | "gemini-web" | "muse-web" | "uc-web"
    )
}

enum WebIdentityStatus {
    Valid,
    Invalid(String),
    Unknown(String),
}

async fn fetch_web_identity(
    state: &AppState,
    provider: &str,
    credential: &str,
    creds: Option<&Credentials>,
) -> WebIdentityStatus {
    let timeout = Duration::from_secs(15);
    match provider {
        "deepseek-web" => {
            let mut token = credential.trim().to_string();
            if let Ok(parsed) = serde_json::from_str::<Value>(&token) {
                if let Some(v) = parsed.get("value").and_then(Value::as_str) {
                    token = v.to_string();
                }
            }
            if token.is_empty() {
                return WebIdentityStatus::Invalid("Missing userToken".into());
            }
            let mut hdrs = IndexMap::new();
            hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
            hdrs.insert("Authorization".into(), format!("Bearer {token}"));
            hdrs.insert("Accept".into(), "*/*".into());
            hdrs.insert("Origin".into(), "https://chat.deepseek.com".into());
            hdrs.insert("Referer".into(), "https://chat.deepseek.com/".into());
            hdrs.insert("X-Client-Bundle-Id".into(), "com.deepseek.chat".into());
            hdrs.insert("X-Client-Platform".into(), "web".into());
            hdrs.insert("X-Client-Version".into(), "2.0.0".into());
            match send_probe_http(
                state,
                creds,
                "GET",
                "https://chat.deepseek.com/api/v0/users/current",
                hdrs,
                None,
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => {
                    WebIdentityStatus::Invalid("userToken is invalid or expired".into())
                }
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("DeepSeek returned HTTP {st}"))
                }
                Ok((_, text)) => match serde_json::from_str::<Value>(&text) {
                    Err(_) => WebIdentityStatus::Unknown("DeepSeek returned invalid JSON".into()),
                    Ok(v) => {
                        if v.get("code").and_then(Value::as_i64) == Some(40003) {
                            WebIdentityStatus::Invalid("userToken is invalid or expired".into())
                        } else if v
                            .pointer("/data/biz_data/token")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            WebIdentityStatus::Valid
                        } else {
                            WebIdentityStatus::Invalid("DeepSeek rejected the userToken".into())
                        }
                    }
                },
            }
        }
        "chatgpt-web" => {
            let trimmed = credential.trim();
            if trimmed.is_empty() {
                return WebIdentityStatus::Invalid("Missing session cookie".into());
            }
            let cookie = if trimmed.contains('=') {
                trimmed.to_string()
            } else {
                format!("__Secure-next-auth.session-token={trimmed}")
            };
            let mut hdrs = IndexMap::new();
            hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
            hdrs.insert("Cookie".into(), cookie);
            hdrs.insert("Accept".into(), "application/json".into());
            match send_probe_http(
                state,
                creds,
                "GET",
                "https://chatgpt.com/api/auth/session",
                hdrs,
                None,
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => {
                    WebIdentityStatus::Invalid("Session cookie is invalid or expired".into())
                }
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("ChatGPT returned HTTP {st}"))
                }
                Ok((_, text)) => match serde_json::from_str::<Value>(&text) {
                    Err(_) => WebIdentityStatus::Unknown("ChatGPT returned invalid JSON".into()),
                    Ok(v) => {
                        if v.pointer("/user/email")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            WebIdentityStatus::Valid
                        } else {
                            WebIdentityStatus::Invalid("ChatGPT session is not signed in".into())
                        }
                    }
                },
            }
        }
        "grok-web" => {
            let has_sso = cookie_jar_get(credential, "sso").is_some()
                || (!credential.trim().is_empty() && !credential.contains('='));
            if !has_sso {
                return WebIdentityStatus::Invalid("Missing sso cookie".into());
            }
            let cookie_hdr = if credential.contains('=') {
                credential.trim().to_string()
            } else {
                format!("sso={}", credential.trim())
            };
            let mut hdrs = IndexMap::new();
            hdrs.insert("Cookie".into(), cookie_hdr);
            hdrs.insert("User-Agent".into(), CHROME_136_UA.into());
            hdrs.insert("Accept".into(), "application/json".into());
            hdrs.insert("Origin".into(), "https://grok.com".into());
            hdrs.insert("Referer".into(), "https://grok.com/".into());
            match send_probe_http(
                state,
                creds,
                "GET",
                "https://grok.com/api/auth/session",
                hdrs,
                None,
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => {
                    WebIdentityStatus::Invalid("sso cookie is invalid or expired".into())
                }
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("Grok returned HTTP {st}"))
                }
                Ok((_, text)) => match serde_json::from_str::<Value>(&text) {
                    Err(_) => WebIdentityStatus::Unknown("Grok returned invalid JSON".into()),
                    Ok(v) => {
                        if v.get("status").and_then(Value::as_str) == Some("authenticated") {
                            WebIdentityStatus::Valid
                        } else {
                            WebIdentityStatus::Invalid("Grok session is not signed in".into())
                        }
                    }
                },
            }
        }
        "gemini-web" => {
            let trimmed = credential.trim();
            if trimmed.is_empty() {
                return WebIdentityStatus::Invalid("Missing __Secure-1PSID cookie".into());
            }
            let cookie = if trimmed.contains('=') {
                trimmed.to_string()
            } else {
                format!("__Secure-1PSID={trimmed}")
            };
            let mut hdrs = IndexMap::new();
            hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
            hdrs.insert("Cookie".into(), cookie);
            hdrs.insert("Accept".into(), "text/html,application/xhtml+xml".into());
            match send_probe_http(
                state,
                creds,
                "GET",
                "https://gemini.google.com/app",
                hdrs,
                None,
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => {
                    WebIdentityStatus::Invalid("__Secure-1PSID cookie is invalid or expired".into())
                }
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("Gemini returned HTTP {st}"))
                }
                Ok((_, text)) => {
                    if text.contains("\"SNlM0e\"") {
                        WebIdentityStatus::Valid
                    } else {
                        WebIdentityStatus::Invalid("Gemini session is not signed in".into())
                    }
                }
            }
        }
        "muse-web" => {
            let trimmed = credential.trim();
            if cookie_jar_get(trimmed, "hatch_sess").is_none() {
                return WebIdentityStatus::Invalid("Missing hatch_sess cookie".into());
            }
            let mut hdrs = IndexMap::new();
            hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
            hdrs.insert("Cookie".into(), trimmed.to_string());
            hdrs.insert("Accept".into(), "application/json".into());
            hdrs.insert("Origin".into(), "https://muse.ai".into());
            hdrs.insert("Referer".into(), "https://muse.ai/thread/new".into());
            match send_probe_http(
                state,
                creds,
                "GET",
                "https://muse.ai/api/session",
                hdrs,
                None,
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => WebIdentityStatus::Invalid(
                    "muse.ai session cookie is invalid or expired".into(),
                ),
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("muse.ai returned HTTP {st}"))
                }
                Ok(_) => WebIdentityStatus::Valid,
            }
        }
        "uc-web" => {
            let Some(client_cookie) = cookie_jar_get(credential, "__client") else {
                return WebIdentityStatus::Invalid("Missing __client cookie".into());
            };
            let clerk_origin = "https://uncensored.com";
            let mut sid = decode_jwt_payload_value(&client_cookie)
                .and_then(|v| v.get("sid").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            if sid.is_empty() {
                let mut hdrs = IndexMap::new();
                hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
                hdrs.insert("Cookie".into(), format!("__client={client_cookie}"));
                hdrs.insert("Accept".into(), "application/json".into());
                hdrs.insert("Origin".into(), clerk_origin.into());
                hdrs.insert("Referer".into(), format!("{clerk_origin}/"));
                match send_probe_http(
                    state,
                    creds,
                    "GET",
                    "https://clerk.uncensored.com/v1/client?_clerk_js_version=5.127.1",
                    hdrs,
                    None,
                    timeout,
                    true,
                )
                .await
                {
                    Err(e) => return WebIdentityStatus::Unknown(e),
                    Ok((401 | 403, _)) => {
                        return WebIdentityStatus::Invalid(
                            "Clerk session is invalid or expired".into(),
                        );
                    }
                    Ok((st, _)) if !(200..300).contains(&st) => {
                        return WebIdentityStatus::Unknown(format!("Clerk returned HTTP {st}"));
                    }
                    Ok((_, text)) => {
                        let Ok(body) = serde_json::from_str::<Value>(&text) else {
                            return WebIdentityStatus::Unknown(
                                "Clerk returned invalid JSON".into(),
                            );
                        };
                        let payload = body
                            .get("response")
                            .or_else(|| body.get("client"))
                            .unwrap_or(&body);
                        let sessions = payload
                            .get("sessions")
                            .and_then(Value::as_array)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let active = sessions
                            .iter()
                            .find(|s| s.get("status").and_then(Value::as_str) == Some("active"))
                            .or_else(|| sessions.first());
                        sid = active
                            .and_then(|s| s.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if sid.is_empty() {
                            return WebIdentityStatus::Invalid(
                                "Not signed in to uncensored.com — use Login via Browser".into(),
                            );
                        }
                    }
                }
            }
            let mut hdrs = IndexMap::new();
            hdrs.insert("User-Agent".into(), WEB_IDENTITY_UA.into());
            hdrs.insert("Cookie".into(), format!("__client={client_cookie}"));
            hdrs.insert(
                "Content-Type".into(),
                "application/x-www-form-urlencoded".into(),
            );
            hdrs.insert("Origin".into(), clerk_origin.into());
            let token_url = format!(
                "https://clerk.uncensored.com/v1/client/sessions/{}/tokens?_clerk_js_version=5.127.1",
                url_encode_query_val(&sid)
            );
            match send_probe_http(
                state,
                creds,
                "POST",
                &token_url,
                hdrs,
                Some(String::new()),
                timeout,
                true,
            )
            .await
            {
                Err(e) => WebIdentityStatus::Unknown(e),
                Ok((401 | 403, _)) => {
                    WebIdentityStatus::Invalid("Clerk session is invalid or expired".into())
                }
                Ok((st, _)) if !(200..300).contains(&st) => {
                    WebIdentityStatus::Unknown(format!("Clerk returned HTTP {st}"))
                }
                Ok((_, text)) => match serde_json::from_str::<Value>(&text) {
                    Err(_) => WebIdentityStatus::Unknown("Clerk returned invalid JSON".into()),
                    Ok(v) => {
                        if v.get("jwt")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        {
                            WebIdentityStatus::Valid
                        } else {
                            WebIdentityStatus::Invalid("Clerk did not mint a session token".into())
                        }
                    }
                },
            }
        }
        _ => WebIdentityStatus::Unknown("No identity probe for this provider".into()),
    }
}

async fn probe_cloud_code_assist_access(
    state: &AppState,
    provider: &str,
    access_token: &str,
    creds: &Credentials,
) -> (bool, Option<String>, Option<u16>) {
    let ua = if provider == "antigravity" {
        ANTIGRAVITY_IDE_USER_AGENT
    } else {
        "google-api-nodejs-client/9.15.1 gemini-cli/0.34.0"
    };
    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("User-Agent".into(), ua.into());
    let body = json!({
        "metadata": {
            "ideType": "IDE_UNSPECIFIED",
            "platform": "PLATFORM_UNSPECIFIED",
            "pluginType": "GEMINI",
        }
    })
    .to_string();
    match send_probe_http(
        state,
        Some(creds),
        "POST",
        CLOUD_CODE_ASSIST_TEST_URL,
        headers,
        Some(body),
        Duration::from_secs(15),
        true,
    )
    .await
    {
        Ok((st, _)) if (200..300).contains(&st) => (true, None, Some(st)),
        Ok((st, text)) => (
            false,
            Some(parse_provider_error_message(
                &text,
                &format!("API returned {st}"),
            )),
            Some(st),
        ),
        Err(e) => (false, Some(e), None),
    }
}

async fn refresh_oauth_for_test(
    state: &AppState,
    provider: &str,
    creds: &mut Credentials,
) -> Option<RefreshedCredentials> {
    creds.refresh_token.as_ref()?;
    let exec = DefaultExecutor::new(provider);
    let refreshed = exec.refresh_credentials(&state.http, creds).await?;
    if refreshed.unrecoverable || !refreshed.has_credential_update() {
        return None;
    }
    apply_refreshed_to_creds(creds, &refreshed);
    Some(refreshed)
}

fn oauth_provider_is_refreshable(provider: &str) -> bool {
    matches!(
        provider,
        "claude"
            | "codex"
            | "gemini-cli"
            | "antigravity"
            | "google-ai-plan"
            | "kiro"
            | "kimi"
            | "kimi-coding"
            | "cline"
            | "clinepass"
            | "grok-cli"
            | "xai"
            | "nous"
            | "opencode-go"
            | "opencode-zen"
            | "minimax-code"
            | "minimax-code-global"
    )
}

type OAuthProbeRequest = (
    String,
    &'static str,
    IndexMap<String, String>,
    Option<String>,
);

fn build_oauth_probe_request(
    provider: &str,
    access_token: &str,
    creds: &Credentials,
) -> Option<OAuthProbeRequest> {
    let mut headers = IndexMap::new();
    match provider {
        "codex" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Content-Type".into(), "application/json".into());
            headers.insert("originator".into(), "codex_cli_rs".into());
            headers.insert(
                "User-Agent".into(),
                format!("codex_cli_rs/{}", codex_cli_version()),
            );
            let body = json!({
                "model": "gpt-5.3-codex",
                "input": [],
                "stream": false,
                "store": false,
            })
            .to_string();
            Some((
                "https://chatgpt.com/backend-api/codex/responses".into(),
                "POST",
                headers,
                Some(body),
            ))
        }
        "google-ai-plan" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Accept".into(), "application/json".into());
            headers.insert("User-Agent".into(), GOOGLE_AI_PLAN_USER_AGENT.into());
            Some((
                "https://generativelanguage.googleapis.com/v1alpha/models/gemini-4-hydrogen:getUsagePerUserQuota".into(),
                "GET",
                headers,
                None,
            ))
        }
        "github" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("User-Agent".into(), "9Router".into());
            headers.insert("Accept".into(), "application/vnd.github+json".into());
            Some(("https://api.github.com/user".into(), "GET", headers, None))
        }
        "iflow" => Some((
            format!(
                "https://iflow.cn/api/oauth/getUserInfo?accessToken={}",
                url_encode_query_val(access_token)
            ),
            "GET",
            headers,
            None,
        )),
        "qoder" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            Some((
                "https://openapi.qoder.sh/api/v1/userinfo".into(),
                "GET",
                headers,
                None,
            ))
        }
        "qoder-cn" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            Some((
                "https://openapi.qoder.com.cn/api/v1/userinfo".into(),
                "GET",
                headers,
                None,
            ))
        }
        "zed" => {
            let auth = build_zed_user_auth_header(creds).ok()?;
            headers.insert("Authorization".into(), auth);
            headers.insert("Accept".into(), "application/json".into());
            if let Some(sys_id) = creds.psd_str("systemId").filter(|s| !s.is_empty()) {
                headers.insert(ZED_HEADER_SYSTEM_ID.into(), sys_id.to_string());
            }
            Some((
                format!("{ZED_CLOUD_BASE_URL}/client/users/me"),
                "GET",
                headers,
                None,
            ))
        }
        "kilocode" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            Some((
                "https://api.kilo.ai/api/profile".into(),
                "GET",
                headers,
                None,
            ))
        }
        "gitlab" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            Some((
                "https://gitlab.com/api/v4/user".into(),
                "GET",
                headers,
                None,
            ))
        }
        "kimchi" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Accept".into(), "application/json".into());
            headers.insert("User-Agent".into(), "kimchi/0.1.40".into());
            Some((
                "https://api.cast.ai/v1/llm/openai/supported-providers".into(),
                "GET",
                headers,
                None,
            ))
        }
        "grok-cli" => {
            let url = registry::transport("grok-cli")
                .and_then(|t| t.extra.get("userUrl"))
                .and_then(Value::as_str)
                .unwrap_or("https://cli-chat-proxy.grok.com/v1/user")
                .to_string();
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Accept".into(), "application/json".into());
            if let Some(t) = registry::transport("grok-cli") {
                for (k, v) in &t.headers {
                    headers.insert(k.clone(), v.clone());
                }
            }
            headers
                .entry("User-Agent".into())
                .or_insert_with(|| GROK_CLI_PAGER_USER_AGENT.into());
            headers
                .entry("x-xai-token-auth".into())
                .or_insert_with(|| "xai-grok-cli".into());
            headers
                .entry("x-grok-client-identifier".into())
                .or_insert_with(|| "grok-pager".into());
            headers
                .entry("x-grok-client-version".into())
                .or_insert_with(|| GROK_CLI_VERSION.into());
            Some((url, "GET", headers, None))
        }
        "muse" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("x-api-version".into(), "1.0.0".into());
            Some(("https://api.meta.ai/v1/models".into(), "GET", headers, None))
        }
        "nous" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Content-Type".into(), "application/json".into());
            let body = json!({
                "model": NOUS_VALIDATION_MODEL,
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 1,
                "stream": false,
            })
            .to_string();
            Some((
                NOUS_CHAT_COMPLETIONS_URL.into(),
                "POST",
                headers,
                Some(body),
            ))
        }
        "opencode-go" | "opencode-zen" => {
            headers.insert("Authorization".into(), format!("Bearer {access_token}"));
            headers.insert("Accept".into(), "application/json".into());
            headers.insert("User-Agent".into(), "opencode/1.18.31".into());
            Some((
                "https://opencode.ai/console/api/user".into(),
                "GET",
                headers,
                None,
            ))
        }
        _ => None,
    }
}

async fn test_oauth_connection(
    state: &AppState,
    conn: &Connection,
    creds: &mut Credentials,
) -> ProbeOutcome {
    let provider = conn.provider.as_str();
    let use_api_key = provider == "nous";
    let has_token = if use_api_key {
        creds
            .api_key_str()
            .or_else(|| creds.access_token_str())
            .is_some()
    } else {
        creds.access_token_str().is_some()
    };
    if !has_token && creds.refresh_token.is_none() {
        return ProbeOutcome::err("No access token");
    }

    // Token-existence providers (protobuf/session APIs without lightweight test endpoints)
    if matches!(
        provider,
        "cursor"
            | "codebuddy-cn"
            | "codebuddy-intl"
            | "minimax-code"
            | "minimax-code-global"
            | "trae"
            | "windsurf"
            | "qwen"
            | "qwencloud"
    ) {
        return ProbeOutcome::ok();
    }

    // Xiaomi MiMo account OAuth/SSO token vs API key
    if provider == "xiaomi-mimo" {
        let tok = creds.token().unwrap_or("");
        if tok.starts_with("sk-") {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {tok}"));
            return match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.xiaomimimo.com/v1/models",
                h,
                None,
                Duration::from_secs(15),
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok((st, _)) => ProbeOutcome::err(format!("API returned {st}")),
                Err(e) => ProbeOutcome::err(e),
            };
        }
        return match get_mimo_account_cookie(&state.http, creds).await {
            Some(_) => ProbeOutcome::ok(),
            None => ProbeOutcome::err("Xiaomi MiMo session authentication failed"),
        };
    }

    // Zed requires userId + accessToken for `Authorization: {userId} {token}`
    if provider == "zed" && build_zed_user_auth_header(creds).is_err() {
        return ProbeOutcome::err("Missing Zed userId or access token");
    }

    let refreshable = oauth_provider_is_refreshable(provider);
    let token_expired =
        is_oauth_token_expired(provider, creds, chrono::Utc::now().timestamp_millis());
    let mut refreshed = false;
    let mut new_tokens: Option<RefreshedCredentials> = None;

    if refreshable && token_expired && creds.refresh_token.is_some() {
        if let Some(tokens) = refresh_oauth_for_test(state, provider, creds).await {
            refreshed = true;
            new_tokens = Some(tokens);
        } else {
            return ProbeOutcome::err("Token expired and refresh failed");
        }
    }

    // Expiry-checked providers (claude, kiro, kimi, kimi-coding)
    if matches!(provider, "claude" | "kiro" | "kimi" | "kimi-coding") {
        if refreshed {
            return ProbeOutcome {
                valid: true,
                error: None,
                warning: None,
                refreshed: true,
                new_tokens,
            };
        }
        if token_expired {
            return ProbeOutcome::err("Token expired");
        }
        return ProbeOutcome::ok();
    }

    let mut active_token = if use_api_key {
        creds
            .api_key_str()
            .or_else(|| creds.access_token_str())
            .unwrap_or("")
            .to_string()
    } else {
        creds.access_token_str().unwrap_or("").to_string()
    };

    // Gemini CLI & Antigravity: Cloud Code Assist loadCodeAssist probe
    if matches!(provider, "gemini-cli" | "antigravity") {
        let (ok, err, st) =
            probe_cloud_code_assist_access(state, provider, &active_token, creds).await;
        if ok {
            return ProbeOutcome {
                valid: true,
                error: None,
                warning: None,
                refreshed,
                new_tokens,
            };
        }
        if st == Some(401) && !refreshed && creds.refresh_token.is_some() {
            if let Some(tokens) = refresh_oauth_for_test(state, provider, creds).await {
                if let Some(tok) = creds.access_token_str().map(str::to_string) {
                    let (ok2, err2, _) =
                        probe_cloud_code_assist_access(state, provider, &tok, creds).await;
                    return ProbeOutcome {
                        valid: ok2,
                        error: err2,
                        warning: None,
                        refreshed: true,
                        new_tokens: Some(tokens),
                    };
                }
            }
            return ProbeOutcome::err("Token invalid or revoked");
        }
        return ProbeOutcome {
            valid: false,
            error: err,
            warning: None,
            refreshed,
            new_tokens,
        };
    }

    // Cline & ClinePass: WorkOS token prefix + Cline headers against /api/v1/users/me
    if matches!(provider, "cline" | "clinepass") {
        async fn probe_cline(
            state: &AppState,
            tok: &str,
            c: &Credentials,
        ) -> Result<(u16, String), String> {
            let hdrs = build_cline_headers(tok, &[("Accept", "application/json")]);
            send_probe_http(
                state,
                Some(c),
                "GET",
                "https://api.cline.bot/api/v1/users/me",
                hdrs,
                None,
                Duration::from_secs(15),
                true,
            )
            .await
        }
        let initial = probe_cline(state, &active_token, creds).await;
        match initial {
            Ok((st, _)) if (200..300).contains(&st) => {
                return ProbeOutcome {
                    valid: true,
                    error: None,
                    warning: None,
                    refreshed,
                    new_tokens,
                };
            }
            Ok((401, _)) if !refreshed && creds.refresh_token.is_some() => {
                if let Some(tokens) = refresh_oauth_for_test(state, provider, creds).await {
                    active_token = creds.access_token_str().unwrap_or("").to_string();
                    return match probe_cline(state, &active_token, creds).await {
                        Ok((st2, _)) if (200..300).contains(&st2) => ProbeOutcome {
                            valid: true,
                            error: None,
                            warning: None,
                            refreshed: true,
                            new_tokens: Some(tokens),
                        },
                        Ok((401, _)) => ProbeOutcome {
                            valid: false,
                            error: Some("Token invalid or revoked".into()),
                            warning: None,
                            refreshed: true,
                            new_tokens: Some(tokens),
                        },
                        Ok((403, _)) => ProbeOutcome {
                            valid: false,
                            error: Some("Access denied".into()),
                            warning: None,
                            refreshed: true,
                            new_tokens: Some(tokens),
                        },
                        Ok((st2, _)) => ProbeOutcome {
                            valid: false,
                            error: Some(format!("API returned {st2}")),
                            warning: None,
                            refreshed: true,
                            new_tokens: Some(tokens),
                        },
                        Err(e) => ProbeOutcome {
                            valid: false,
                            error: Some(e),
                            warning: None,
                            refreshed: true,
                            new_tokens: Some(tokens),
                        },
                    };
                }
                return ProbeOutcome::err("Token invalid or revoked");
            }
            Ok((401, _)) => return ProbeOutcome::err("Token invalid or revoked"),
            Ok((403, _)) => return ProbeOutcome::err("Access denied"),
            Ok((st, _)) => return ProbeOutcome::err(format!("API returned {st}")),
            Err(e) => return ProbeOutcome::err(e),
        }
    }

    // Standard configured OAuth probes (codex, google-ai-plan, github, iflow, qoder, qoder-cn, zed, kilocode, gitlab, kimchi, grok-cli, muse, nous, opencode-go, opencode-zen)
    let Some((url, method, headers, body)) =
        build_oauth_probe_request(provider, &active_token, creds)
    else {
        return ProbeOutcome::err("Provider test not supported");
    };

    let (status, body_text) = match send_probe_http(
        state,
        Some(creds),
        method,
        &url,
        headers,
        body,
        Duration::from_secs(15),
        true,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            return ProbeOutcome {
                valid: false,
                error: Some(e),
                warning: None,
                refreshed,
                new_tokens,
            };
        }
    };

    let classified = classify_oauth_probe_result(provider, status, &body_text);
    if classified.valid {
        return ProbeOutcome {
            valid: true,
            error: if classified.soft {
                classified.error.clone()
            } else {
                None
            },
            warning: if classified.soft {
                classified.error
            } else {
                None
            },
            refreshed,
            new_tokens,
        };
    }

    if status == 401 && refreshable && !refreshed && creds.refresh_token.is_some() {
        if let Some(tokens) = refresh_oauth_for_test(state, provider, creds).await {
            let retry_tok = if use_api_key {
                creds
                    .api_key_str()
                    .or_else(|| creds.access_token_str())
                    .unwrap_or("")
                    .to_string()
            } else {
                creds.access_token_str().unwrap_or("").to_string()
            };
            if let Some((r_url, r_method, r_headers, r_body)) =
                build_oauth_probe_request(provider, &retry_tok, creds)
            {
                if let Ok((r_st, r_body_txt)) = send_probe_http(
                    state,
                    Some(creds),
                    r_method,
                    &r_url,
                    r_headers,
                    r_body,
                    Duration::from_secs(15),
                    true,
                )
                .await
                {
                    let r_cls = classify_oauth_probe_result(provider, r_st, &r_body_txt);
                    if r_cls.valid {
                        return ProbeOutcome {
                            valid: true,
                            error: if r_cls.soft {
                                r_cls.error.clone()
                            } else {
                                None
                            },
                            warning: if r_cls.soft { r_cls.error } else { None },
                            refreshed: true,
                            new_tokens: Some(tokens),
                        };
                    }
                }
            }
        }
        return ProbeOutcome::err("Token invalid or revoked");
    }

    ProbeOutcome {
        valid: false,
        error: classified.error,
        warning: None,
        refreshed,
        new_tokens,
    }
}

async fn test_api_key_connection(
    state: &AppState,
    conn: &Connection,
    creds: &Credentials,
) -> ProbeOutcome {
    let provider = conn.provider.as_str();
    let api_key = conn
        .api_key()
        .or_else(|| conn.access_token())
        .unwrap_or("")
        .trim();
    let psd = &creds.provider_specific_data;
    let timeout = Duration::from_secs(15);

    if provider == "desearch" {
        return probe_desearch_api_key(state, api_key, Some(creds)).await;
    }

    if registry::is_openai_compatible(provider) {
        let Some(base) = psd
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ProbeOutcome::err("Missing base URL");
        };
        let mut h = IndexMap::new();
        if !api_key.is_empty() {
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
        }
        let url = format!("{}/models", base.trim_end_matches('/'));
        return match send_probe_http(state, Some(creds), "GET", &url, h, None, timeout, true).await
        {
            Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
            Ok(_) => ProbeOutcome::err("Invalid API key or base URL"),
            Err(e) => ProbeOutcome::err(e),
        };
    }

    if registry::is_anthropic_compatible(provider) {
        let Some(raw_base) = psd
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return ProbeOutcome::err("Missing base URL");
        };
        let mut base = raw_base.trim_end_matches('/');
        if let Some(stripped) = base.strip_suffix("/messages") {
            base = stripped;
        }
        let messages_url = if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };
        let model = conn
            .str_field("defaultModel")
            .filter(|s| !s.is_empty())
            .unwrap_or("claude-3-haiku-20240307");
        let mut h = IndexMap::new();
        h.insert("x-api-key".into(), api_key.to_string());
        h.insert("anthropic-version".into(), "2023-06-01".into());
        h.insert("content-type".into(), "application/json".into());
        h.insert("Authorization".into(), format!("Bearer {api_key}"));
        let body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{ "role": "user", "content": "test" }],
        })
        .to_string();
        return match send_probe_http(
            state,
            Some(creds),
            "POST",
            &messages_url,
            h,
            Some(body),
            timeout,
            true,
        )
        .await
        {
            Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
            Ok(_) => ProbeOutcome::err("Invalid API key or base URL"),
            Err(e) => ProbeOutcome::err(e),
        };
    }

    if crate::executor::bedrock::is_bedrock_provider(provider) {
        let (valid, err) =
            crate::executor::bedrock::probe_bedrock_credentials(&state.http, creds).await;
        return ProbeOutcome {
            valid,
            error: err,
            warning: None,
            refreshed: false,
            new_tokens: None,
        };
    }

    if has_web_identity_probe(provider) {
        return match fetch_web_identity(state, provider, api_key, Some(creds)).await {
            WebIdentityStatus::Valid => ProbeOutcome::ok(),
            WebIdentityStatus::Invalid(e) => ProbeOutcome::err(e),
            WebIdentityStatus::Unknown(e) => ProbeOutcome {
                valid: true,
                error: Some(format!("Could not verify the session: {e}")),
                warning: Some(format!("Could not verify the session: {e}")),
                refreshed: false,
                new_tokens: None,
            },
        };
    }

    match provider {
        "commandcode" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Accept".into(), "application/json".into());
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.commandcode.ai/alpha/whoami?limits=1",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok((401 | 403, _)) => ProbeOutcome::err("Invalid API key"),
                Ok((st, _)) => ProbeOutcome::err(format!("Command Code API error ({st})")),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "cloudflare-ai" => {
            let Some(account_id) = psd
                .get("accountId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return ProbeOutcome::err("Missing Account ID");
            };
            let url = format!(
                "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1/chat/completions"
            );
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Content-Type".into(), "application/json".into());
            let body = json!({
                "model": default_model_for_provider("cloudflare-ai").unwrap_or_else(|| "@cf/meta/llama-3.1-8b-instruct".into()),
                "messages": [{ "role": "user", "content": "test" }],
                "max_tokens": 1,
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                &url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 && st != 404 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API token or Account ID"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "azure" => {
            let endpoint = psd
                .get("azureEndpoint")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim_end_matches('/');
            let deployment = psd
                .get("deployment")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("gpt-4");
            let api_version = psd
                .get("apiVersion")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("2024-10-01-preview");
            let url = format!(
                "{endpoint}/openai/deployments/{deployment}/chat/completions?api-version={api_version}"
            );
            let mut h = IndexMap::new();
            h.insert("api-key".into(), api_key.to_string());
            h.insert("Content-Type".into(), "application/json".into());
            if let Some(org) = psd
                .get("organization")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                h.insert("OpenAI-Organization".into(), org.to_string());
            }
            let body = json!({
                "messages": [{ "role": "user", "content": "test" }],
                "max_completion_tokens": 1,
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                &url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key or Azure configuration"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "anthropic" => {
            let mut h = IndexMap::new();
            h.insert("x-api-key".into(), api_key.to_string());
            h.insert("anthropic-version".into(), "2023-06-01".into());
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": "claude-3-haiku-20240307",
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                "https://api.anthropic.com/v1/messages",
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "gemini" => {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1/models?key={}",
                url_encode_query_val(api_key)
            );
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                &url,
                IndexMap::new(),
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "openrouter" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://openrouter.ai/api/v1/auth/key",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "nous" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Content-Type".into(), "application/json".into());
            let body = json!({
                "model": NOUS_VALIDATION_MODEL,
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 1,
                "stream": false,
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                NOUS_CHAT_COMPLETIONS_URL,
                h,
                Some(body),
                Duration::from_secs(8),
                true,
            )
            .await
            {
                Ok((st, _)) if is_nous_api_key_accepted(st) => ProbeOutcome::ok(),
                Ok((st, _)) => ProbeOutcome::err(nous_api_key_validation_error(st)),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "glm" => {
            let mut h = IndexMap::new();
            h.insert("x-api-key".into(), api_key.to_string());
            h.insert("anthropic-version".into(), "2023-06-01".into());
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": "glm-4.7",
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                "https://api.z.ai/api/anthropic/v1/messages",
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "glm-cn" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": "glm-4.7",
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                "https://open.bigmodel.cn/api/coding/paas/v4/chat/completions",
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "minimax" | "minimax-cn" => {
            let url = if provider == "minimax-cn" {
                "https://api.minimaxi.com/anthropic/v1/messages"
            } else {
                "https://api.minimax.io/anthropic/v1/messages"
            };
            let mut h = IndexMap::new();
            h.insert("x-api-key".into(), api_key.to_string());
            h.insert("anthropic-version".into(), "2023-06-01".into());
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": "minimax-m2",
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "kimi" => {
            let (url, method, h, body_val) = build_kimi_api_key_probe(api_key);
            let body = body_val.map(|v| v.to_string());
            match send_probe_http(state, Some(creds), method, &url, h, body, timeout, true).await {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "alicode" | "alicode-intl" | "alims-intl" => {
            let url = match provider {
                "alicode-intl" => "https://coding-intl.dashscope.aliyuncs.com/v1/chat/completions",
                "alims-intl" => {
                    "https://dashscope-intl.aliyuncs.com/compatible-mode/v1/chat/completions"
                }
                _ => "https://coding.dashscope.aliyuncs.com/v1/chat/completions",
            };
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": default_model_for_provider(provider).unwrap_or_else(|| "qwen3-coder-plus".into()),
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "volcengine-ark" | "byteplus" => {
            let Some(url) = registry::transport(provider).and_then(|t| t.base_url.clone()) else {
                return ProbeOutcome::err("Provider test not supported");
            };
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("content-type".into(), "application/json".into());
            let body = json!({
                "model": default_model_for_provider(provider).unwrap_or_else(|| "test".into()),
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                &url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "ollama-local" => {
            let host = resolve_ollama_local_host(psd);
            let url = format!("{host}/api/tags");
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                &url,
                IndexMap::new(),
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err(format!("Ollama not reachable at {host}")),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "deepgram" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Token {api_key}"));
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.deepgram.com/v1/projects",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "fal-ai" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Key {api_key}"));
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.fal.ai/v1/models?limit=1",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "perplexity-web" => {
            let token = api_key
                .strip_prefix("__Secure-next-auth.session-token=")
                .unwrap_or(api_key);
            let mut h = IndexMap::new();
            h.insert("User-Agent".into(), CHROME_136_UA.into());
            h.insert(
                "Cookie".into(),
                format!("__Secure-next-auth.session-token={token}"),
            );
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://www.perplexity.ai/api/auth/session",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, text)) if (200..300).contains(&st) => {
                    let has_user = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| v.get("user").cloned())
                        .is_some_and(|u| !u.is_null());
                    if has_user {
                        ProbeOutcome::ok()
                    } else {
                        ProbeOutcome::err("Session expired — re-paste cookie")
                    }
                }
                Ok(_) => ProbeOutcome::err("Invalid session cookie"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "opencode" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), "Bearer public".into());
            h.insert("User-Agent".into(), "opencode/1.18.31".into());
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://opencode.ai/zen/v1/models",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("OpenCode free tier unavailable"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "opencode-go" => {
            let mut h = IndexMap::new();
            h.insert("Content-Type".into(), "application/json".into());
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            let body = json!({
                "model": default_model_for_provider("opencode-go").unwrap_or_else(|| "glm-5".into()),
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 1,
                "stream": false,
            })
            .to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                "https://opencode.ai/inference/go/openai/v1/chat/completions",
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "xiaomi-tokenplan" => {
            let url = format!("{}/models", resolve_xiaomi_tokenplan_base_url(psd));
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(state, Some(creds), "GET", &url, h, None, timeout, true).await {
                Ok((st, _)) if st != 401 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "blackbox" => {
            let base = registry::transport("blackbox")
                .and_then(|t| t.base_url.clone())
                .map(|u| u.trim_end_matches("/chat/completions").to_string())
                .unwrap_or_else(|| "https://api.blackbox.ai/v1".into());
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                &format!("{base}/models"),
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "qoder" | "qoder-cn" => {
            let exchange_url = if provider == "qoder-cn" {
                "https://openapi.qoder.com.cn/api/v1/jobToken/exchange"
            } else {
                "https://openapi.qoder.sh/api/v1/jobToken/exchange"
            };
            let pat = if api_key.starts_with("pt-") {
                api_key.to_string()
            } else {
                format!("pt-{api_key}")
            };
            let mut h = IndexMap::new();
            h.insert("Content-Type".into(), "application/json".into());
            h.insert("Accept".into(), "application/json".into());
            h.insert("Cosy-Version".into(), "1.0.1".into());
            h.insert("Cosy-ClientType".into(), "5".into());
            let body = json!({ "personal_token": pat }).to_string();
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                exchange_url,
                h,
                Some(body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid Personal Access Token"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "llm7" => {
            let base = psd
                .get("baseUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.llm7.io/v1");
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                &format!("{}/models", base.trim_end_matches('/')),
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key or base URL"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "sensenova" | "sensenova-intl" => {
            let Some(url) = resolve_validate_url_for_provider(provider, psd) else {
                return ProbeOutcome::err("Provider test not supported");
            };
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Accept".into(), "application/json".into());
            match send_probe_http(state, Some(creds), "GET", &url, h, None, timeout, true).await {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok((401 | 403, _)) => ProbeOutcome::err("Invalid API key"),
                Ok((st, _)) => ProbeOutcome::err(format!("SenseNova API error ({st})")),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "kimchi" => {
            let mut h = IndexMap::new();
            h.insert("Accept".into(), "application/json".into());
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("User-Agent".into(), "kimchi/0.1.40".into());
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.cast.ai/v1/llm/openai/supported-providers",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "clinepass" | "cline" => {
            let h = build_cline_headers(api_key, &[("Accept", "application/json")]);
            match send_probe_http(
                state,
                Some(creds),
                "GET",
                "https://api.cline.bot/api/v1/users/me",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        "vertex" | "vertex-partner" => {
            if let Ok(parsed) = serde_json::from_str::<Value>(api_key) {
                if parsed.get("type").and_then(Value::as_str) == Some("service_account") {
                    let ok = parsed
                        .get("client_email")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        && parsed
                            .get("private_key")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        && parsed
                            .get("project_id")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                    return if ok {
                        ProbeOutcome::ok()
                    } else {
                        ProbeOutcome::err("Invalid Vertex service account JSON")
                    };
                }
            }
            let url = format!(
                "https://aiplatform.googleapis.com/v1/publishers/google/models/__probe__:generateContent?key={}",
                url_encode_query_val(api_key)
            );
            let mut h = IndexMap::new();
            h.insert("Content-Type".into(), "application/json".into());
            match send_probe_http(
                state,
                Some(creds),
                "POST",
                &url,
                h,
                Some("{}".into()),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) if st != 401 && st != 403 => ProbeOutcome::ok(),
                Ok(_) => ProbeOutcome::err("Invalid API key"),
                Err(e) => ProbeOutcome::err(e),
            }
        }
        _ => {
            if let Some(url) = resolve_validate_url_for_provider(provider, psd) {
                let mut h = IndexMap::new();
                if !api_key.is_empty() {
                    h.insert("Authorization".into(), format!("Bearer {api_key}"));
                }
                return match send_probe_http(
                    state,
                    Some(creds),
                    "GET",
                    &url,
                    h,
                    None,
                    timeout,
                    true,
                )
                .await
                {
                    Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                    Ok(_) => ProbeOutcome::err("Invalid API key"),
                    Err(e) => ProbeOutcome::err(e),
                };
            }
            if let Some(cfg) = registry::transport(provider) {
                if cfg.no_auth {
                    return ProbeOutcome::ok();
                }
                if let Some(base) = cfg.base_url.as_deref() {
                    let models_url = base
                        .trim_end_matches("/chat/completions")
                        .trim_end_matches("/chatbot");
                    let url = format!("{}/models", models_url.trim_end_matches('/'));
                    let mut h = cfg.headers.clone();
                    if !api_key.is_empty() {
                        if cfg.extra.get("authHeader").and_then(Value::as_str) == Some("x-api-key")
                        {
                            h.insert("X-API-Key".into(), api_key.to_string());
                        } else {
                            h.insert("Authorization".into(), format!("Bearer {api_key}"));
                        }
                    }
                    return match send_probe_http(
                        state,
                        Some(creds),
                        "GET",
                        &url,
                        h,
                        None,
                        timeout,
                        true,
                    )
                    .await
                    {
                        Ok((st, _)) if (200..300).contains(&st) => ProbeOutcome::ok(),
                        Ok((401 | 403, _)) => ProbeOutcome::err("Invalid API key"),
                        Ok((404 | 405, _)) => ProbeOutcome::ok(),
                        Ok((st, _)) => ProbeOutcome::err(format!("API returned {st}")),
                        Err(e) => ProbeOutcome::err(e),
                    };
                }
            }
            ProbeOutcome::err("Provider test not supported")
        }
    }
}

struct SingleTestSummary {
    valid: bool,
    error: Option<String>,
    refreshed: bool,
    latency_ms: u64,
    tested_at: String,
}

async fn test_single_connection_inner(state: &AppState, conn: &Connection) -> SingleTestSummary {
    let mut creds = Credentials::from_connection(conn);
    hydrate_creds_proxy(&state.db, &mut creds, false).await;

    // Pre-flight proxy check matching `testUtils.js::testSingleConnection`
    let proxy_enabled = creds
        .provider_specific_data
        .get("connectionProxyEnabled")
        .and_then(Value::as_bool)
        == Some(true);
    let proxy_url = creds
        .psd_str("connectionProxyUrl")
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let has_relay = creds
        .psd_str("vercelRelayUrl")
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    if proxy_enabled && !proxy_url.is_empty() && !has_relay {
        if let Err(proxy_err) = state
            .http
            .test_proxy(&proxy_url, "https://example.com", Duration::from_secs(10))
            .await
        {
            let now = now_iso();
            let mut patch = Map::new();
            patch.insert("testStatus".into(), json!("error"));
            patch.insert("lastTested".into(), json!(now));
            patch.insert("lastError".into(), json!(proxy_err));
            patch.insert("lastErrorAt".into(), json!(now));
            let _ = state.db.update_provider_connection(&conn.id, patch).await;
            return SingleTestSummary {
                valid: false,
                error: Some(proxy_err),
                refreshed: false,
                latency_ms: 0,
                tested_at: now,
            };
        }
    }

    let started = std::time::Instant::now();
    let result = if matches!(conn.auth_type.as_str(), "apikey" | "api_key" | "cookie") {
        test_api_key_connection(state, conn, &creds).await
    } else {
        test_oauth_connection(state, conn, &mut creds).await
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    let tested_at = now_iso();

    if result.refreshed {
        if let Some(ref new_tokens) = result.new_tokens {
            let _ = persist_refreshed_credentials_to_db(&state.db, &conn.id, new_tokens).await;
        }
    }

    let soft_warning = if result.valid {
        result
            .warning
            .as_deref()
            .or(result.error.as_deref())
            .map(str::to_string)
    } else {
        None
    };

    let mut patch = Map::new();
    patch.insert(
        "testStatus".into(),
        json!(if result.valid { "active" } else { "error" }),
    );
    patch.insert("lastTested".into(), json!(tested_at));
    patch.insert(
        "lastError".into(),
        if result.valid {
            soft_warning
                .as_deref()
                .map(|m| json!(m))
                .unwrap_or(Value::Null)
        } else {
            result
                .error
                .as_deref()
                .map(|m| json!(m))
                .unwrap_or(Value::Null)
        },
    );
    patch.insert(
        "lastErrorAt".into(),
        if result.valid && soft_warning.is_none() {
            Value::Null
        } else {
            json!(tested_at)
        },
    );
    let _ = state.db.update_provider_connection(&conn.id, patch).await;

    SingleTestSummary {
        valid: result.valid,
        error: result.error,
        refreshed: result.refreshed,
        latency_ms,
        tested_at,
    }
}

/// `POST /api/providers/{id}/test` — probe an existing connection (with OAuth token
/// refresh + proxy-pool support) and persist updated tokens and status in SQLite
/// (reference: `src/app/api/providers/[id]/test/route.js` & `testUtils.js`).
pub async fn test_provider(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch connection" }), &[])
        }
    };

    let summary = test_single_connection_inner(&state, &conn).await;
    json_response(
        200,
        &json!({
            "valid": summary.valid,
            "error": summary.error,
            "refreshed": summary.refreshed,
        }),
        &[],
    )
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

async fn probe_web_provider(
    state: &AppState,
    provider: &str,
    api_key: &str,
    creds: &Credentials,
) -> Option<bool> {
    let entry = registry::entry(provider)?;
    let kinds: Vec<&str> = entry
        .extra
        .get("serviceKinds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_else(|| vec!["llm"]);
    if kinds.is_empty() || !kinds.iter().all(|k| *k == "webSearch" || *k == "webFetch") {
        return None;
    }
    let cfg = entry
        .extra
        .get("searchConfig")
        .or_else(|| entry.extra.get("fetchConfig"))?
        .as_object()?;
    if cfg.get("authType").and_then(Value::as_str) == Some("none") {
        return Some(true);
    }
    let mut url = cfg
        .get("validateUrl")
        .or_else(|| cfg.get("baseUrl"))
        .and_then(Value::as_str)?
        .to_string();
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".into(), "application/json".into());
    match cfg.get("authHeader").and_then(Value::as_str) {
        Some("bearer") => {
            headers.insert("Authorization".into(), format!("Bearer {api_key}"));
        }
        Some("x-api-key") => {
            headers.insert("x-api-key".into(), api_key.to_string());
        }
        Some("x-subscription-token") => {
            headers.insert("x-subscription-token".into(), api_key.to_string());
        }
        Some("key") => {
            url.push_str(&format!(
                "?key={}&q=ping&cx=test",
                url_encode_query_val(api_key)
            ));
        }
        Some("api_key") => {
            url.push_str(&format!(
                "?api_key={}&q=ping&engine=google",
                url_encode_query_val(api_key)
            ));
        }
        _ => {}
    }
    let method = cfg.get("method").and_then(Value::as_str).unwrap_or("GET");
    let body = if method == "POST" {
        Some(
            json!({
                "query": "ping",
                "q": "ping",
                "url": "https://example.com",
            })
            .to_string(),
        )
    } else {
        None
    };
    match send_probe_http(
        state,
        Some(creds),
        method,
        &url,
        headers,
        body,
        Duration::from_secs(8),
        true,
    )
    .await
    {
        Ok((st, _)) => Some(st != 401 && st != 403),
        Err(_) => Some(false),
    }
}

async fn probe_media_provider(
    state: &AppState,
    provider: &str,
    api_key: &str,
    creds: &Credentials,
) -> Option<bool> {
    let entry = registry::entry(provider)?;
    let kinds: Vec<&str> = entry
        .extra
        .get("serviceKinds")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_else(|| vec!["llm"]);
    let is_media_only = !kinds.is_empty()
        && kinds.iter().all(|k| {
            matches!(
                *k,
                "tts" | "embedding" | "stt" | "image" | "video" | "music" | "imageToText"
            )
        });
    if !is_media_only {
        return None;
    }
    let Some(cfg) = entry
        .extra
        .get("ttsConfig")
        .or_else(|| entry.extra.get("sttConfig"))
        .or_else(|| entry.extra.get("embeddingConfig"))
        .or_else(|| entry.extra.get("imageConfig"))
        .or_else(|| entry.extra.get("videoConfig"))
        .or_else(|| entry.extra.get("musicConfig"))
        .and_then(Value::as_object)
    else {
        return Some(true);
    };
    if entry.no_auth || cfg.get("authType").and_then(Value::as_str) == Some("none") {
        return Some(true);
    }
    let auth_header = cfg.get("authHeader").and_then(Value::as_str).unwrap_or("");
    if auth_header == "playht" || auth_header == "aws-sigv4" {
        return Some(true);
    }
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".into(), "application/json".into());
    if let Some(extra) = cfg.get("extraHeaders").and_then(Value::as_object) {
        for (k, v) in extra {
            if let Some(s) = v.as_str() {
                headers.insert(k.clone(), s.to_string());
            }
        }
    }
    match auth_header {
        "bearer" => {
            headers.insert("Authorization".into(), format!("Bearer {api_key}"));
        }
        "key" => {
            headers.insert("Authorization".into(), format!("Key {api_key}"));
        }
        "x-api-key" => {
            headers.insert("x-api-key".into(), api_key.to_string());
        }
        "x-key" => {
            headers.insert("x-key".into(), api_key.to_string());
        }
        "xi-api-key" => {
            headers.insert("xi-api-key".into(), api_key.to_string());
        }
        "token" => {
            headers.insert("Authorization".into(), format!("Token {api_key}"));
        }
        "basic" => {
            headers.insert("Authorization".into(), format!("Basic {api_key}"));
        }
        _ => return None,
    }
    let base_url = cfg.get("baseUrl").and_then(Value::as_str)?;
    let method = cfg.get("method").and_then(Value::as_str).unwrap_or("POST");
    let body = if method == "GET" {
        None
    } else {
        Some(
            json!({
                "input": "ping",
                "text": "ping",
                "prompt": "ping",
                "model": default_model_for_provider(provider).unwrap_or_else(|| "test".into()),
            })
            .to_string(),
        )
    };
    match send_probe_http(
        state,
        Some(creds),
        method,
        base_url,
        headers,
        body,
        Duration::from_secs(8),
        true,
    )
    .await
    {
        Ok((st, _)) => Some(st != 401 && st != 403),
        Err(_) => Some(false),
    }
}

/// Normalize an Anthropic-compatible base URL into its `/v1/messages` probe URL.
pub(crate) fn normalize_anthropic_messages_url(raw_base: &str) -> String {
    let mut base = raw_base.trim().trim_end_matches('/');
    if let Some(stripped) = base.strip_suffix("/messages") {
        base = stripped;
    }
    if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

/// `POST /api/providers/validate` — validate an API key, custom provider node,
/// web/media provider, cookie, or AWS Bedrock credentials before saving
/// (reference: `src/app/api/providers/validate/route.js`).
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

    let reg_entry = registry::entry(&provider);
    let is_no_auth = registry::is_no_auth_provider(&provider) || provider == "ollama-local";
    let is_bedrock = crate::executor::bedrock::is_bedrock_provider(&provider);
    let api_key_substitute = reg_entry
        .and_then(|e| e.extra.get("apiKeyOptionalWith"))
        .and_then(Value::as_str);
    let has_api_key_substitute = api_key_substitute.is_some_and(|field| {
        psd.get(field)
            .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    });

    if !is_no_auth && !is_bedrock && !has_api_key_substitute && api_key.is_empty() {
        return json_response(
            400,
            &json!({ "error": "Provider and API key required" }),
            &[],
        );
    }

    let mut creds = Credentials {
        api_key: (!api_key.is_empty()).then(|| Secret::new(api_key.to_string())),
        provider_specific_data: psd.clone(),
        ..Default::default()
    };
    hydrate_creds_proxy(&state.db, &mut creds, false).await;

    let timeout = Duration::from_secs(12);

    // 1. Custom OpenAI-compatible node lookup (`getProviderNodeById`)
    if registry::is_openai_compatible(&provider) {
        let Some(node) = state
            .db
            .get_provider_node_by_id(&provider)
            .await
            .ok()
            .flatten()
        else {
            return json_response(
                404,
                &json!({ "error": "OpenAI Compatible node not found" }),
                &[],
            );
        };
        let base = node
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        let mut h = IndexMap::new();
        if !api_key.is_empty() {
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
        }
        let res = send_probe_http(
            &state,
            Some(&creds),
            "GET",
            &format!("{base}/models"),
            h,
            None,
            timeout,
            true,
        )
        .await;
        let valid = matches!(res, Ok((st, _)) if (200..300).contains(&st));
        let err = match res {
            Ok(_) if valid => Value::Null,
            Ok(_) => json!("Invalid API key"),
            Err(e) => json!(e),
        };
        return json_response(200, &json!({ "valid": valid, "error": err }), &[]);
    }

    // 2. Custom Embedding node lookup (`/models` then `/embeddings` fallback)
    if registry::is_custom_embedding(&provider) {
        let Some(node) = state
            .db
            .get_provider_node_by_id(&provider)
            .await
            .ok()
            .flatten()
        else {
            return json_response(
                404,
                &json!({ "error": "Custom Embedding node not found" }),
                &[],
            );
        };
        let base = node
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        let mut h = IndexMap::new();
        if !api_key.is_empty() {
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
        }
        match send_probe_http(
            &state,
            Some(&creds),
            "GET",
            &format!("{base}/models"),
            h.clone(),
            None,
            timeout,
            true,
        )
        .await
        {
            Ok((st, _)) if (200..300).contains(&st) => {
                return json_response(200, &json!({ "valid": true }), &[]);
            }
            Ok((401 | 403, _)) => {
                return json_response(
                    200,
                    &json!({ "valid": false, "error": "Invalid API key" }),
                    &[],
                );
            }
            _ => {}
        }
        h.insert("Content-Type".into(), "application/json".into());
        let embed_body = json!({ "model": "test", "input": "ping" }).to_string();
        let res = send_probe_http(
            &state,
            Some(&creds),
            "POST",
            &format!("{base}/embeddings"),
            h,
            Some(embed_body),
            timeout,
            true,
        )
        .await;
        let valid = matches!(res, Ok((st, _)) if st != 401 && st != 403);
        let err = match res {
            Ok(_) if valid => Value::Null,
            Ok(_) => json!("Invalid API key"),
            Err(e) => json!(e),
        };
        return json_response(200, &json!({ "valid": valid, "error": err }), &[]);
    }

    // 3. Custom Anthropic-compatible node lookup
    if registry::is_anthropic_compatible(&provider) {
        let Some(node) = state
            .db
            .get_provider_node_by_id(&provider)
            .await
            .ok()
            .flatten()
        else {
            return json_response(
                404,
                &json!({ "error": "Anthropic Compatible node not found" }),
                &[],
            );
        };
        let raw_base = node.get("baseUrl").and_then(Value::as_str).unwrap_or("");
        let messages_url = normalize_anthropic_messages_url(raw_base);
        let model = node
            .get("defaultModel")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("claude-3-haiku-20240307");
        let mut h = IndexMap::new();
        h.insert("x-api-key".into(), api_key.to_string());
        h.insert("anthropic-version".into(), "2023-06-01".into());
        h.insert("content-type".into(), "application/json".into());
        h.insert("Authorization".into(), format!("Bearer {api_key}"));
        let req_body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{ "role": "user", "content": "test" }],
        })
        .to_string();
        let res = send_probe_http(
            &state,
            Some(&creds),
            "POST",
            &messages_url,
            h,
            Some(req_body),
            timeout,
            true,
        )
        .await;
        let valid = matches!(res, Ok((st, _)) if st != 401 && st != 403);
        let err = match res {
            Ok(_) if valid => Value::Null,
            Ok(_) => json!("Invalid API key"),
            Err(e) => json!(e),
        };
        return json_response(200, &json!({ "valid": valid, "error": err }), &[]);
    }

    // 4. Cloudflare AI, Azure, AWS Bedrock, Desearch
    if provider == "cloudflare-ai" {
        let Some(account_id) = psd
            .get("accountId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                200,
                &json!({ "valid": false, "error": "Missing Account ID" }),
                &[],
            );
        };
        let url = format!(
            "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1/chat/completions"
        );
        let mut h = IndexMap::new();
        h.insert("Authorization".into(), format!("Bearer {api_key}"));
        h.insert("Content-Type".into(), "application/json".into());
        let req_body = json!({
            "model": default_model_for_provider("cloudflare-ai").unwrap_or_else(|| "@cf/meta/llama-3.1-8b-instruct".into()),
            "messages": [{ "role": "user", "content": "test" }],
            "max_tokens": 1,
        })
        .to_string();
        let res = send_probe_http(
            &state,
            Some(&creds),
            "POST",
            &url,
            h,
            Some(req_body),
            timeout,
            true,
        )
        .await;
        let valid = matches!(res, Ok((st, _)) if st != 401 && st != 403 && st != 404);
        return json_response(
            200,
            &json!({
                "valid": valid,
                "error": if valid { Value::Null } else { json!("Invalid API token or Account ID") },
            }),
            &[],
        );
    }

    if provider == "azure" {
        let endpoint = psd
            .get("azureEndpoint")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim_end_matches('/');
        let deployment = psd
            .get("deployment")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("gpt-4");
        let api_version = psd
            .get("apiVersion")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("2024-10-01-preview");
        let url = format!(
            "{endpoint}/openai/deployments/{deployment}/chat/completions?api-version={api_version}"
        );
        let mut h = IndexMap::new();
        h.insert("api-key".into(), api_key.to_string());
        h.insert("Content-Type".into(), "application/json".into());
        if let Some(org) = psd
            .get("organization")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            h.insert("OpenAI-Organization".into(), org.to_string());
        }
        let req_body = json!({
            "messages": [{ "role": "user", "content": "test" }],
            "max_tokens": 1,
        })
        .to_string();
        let res = send_probe_http(
            &state,
            Some(&creds),
            "POST",
            &url,
            h,
            Some(req_body),
            timeout,
            true,
        )
        .await;
        let valid = matches!(res, Ok((st, _)) if st != 401 && st != 403);
        return json_response(
            200,
            &json!({
                "valid": valid,
                "error": if valid { Value::Null } else { json!("Invalid API key or Azure configuration") },
            }),
            &[],
        );
    }

    if is_bedrock {
        let (valid, err) =
            crate::executor::bedrock::probe_bedrock_credentials(&state.http, &creds).await;
        return json_response(
            200,
            &json!({
                "valid": valid,
                "error": if valid { Value::Null } else { json!(err.unwrap_or_else(|| "Invalid AWS credentials".into())) },
            }),
            &[],
        );
    }

    if provider == "desearch" {
        let out = probe_desearch_api_key(&state, api_key, Some(&creds)).await;
        return json_response(
            200,
            &json!({
                "valid": out.valid,
                "error": if out.valid { Value::Null } else { json!(out.error.unwrap_or_else(|| "Invalid API key".into())) },
            }),
            &[],
        );
    }

    // 5. Generic webSearch/webFetch & media-only probes
    if let Some(valid) = probe_web_provider(&state, &provider, api_key, &creds).await {
        return json_response(
            200,
            &json!({
                "valid": valid,
                "error": if valid { Value::Null } else { json!("Invalid API key") },
            }),
            &[],
        );
    }
    if let Some(valid) = probe_media_provider(&state, &provider, api_key, &creds).await {
        return json_response(
            200,
            &json!({
                "valid": valid,
                "error": if valid { Value::Null } else { json!("Invalid API key") },
            }),
            &[],
        );
    }

    // 6. Provider-specific validation switch matching `validate/route.js`
    let mut is_valid = false;
    let mut err_msg: Option<String> = None;

    match provider.as_str() {
        "fal-ai" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Key {api_key}"));
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                "https://api.fal.ai/v1/models?limit=1",
                h,
                None,
                Duration::from_secs(8),
                true,
            )
            .await
            {
                Ok((st, _)) if (200..300).contains(&st) => is_valid = true,
                Ok((401 | 403, _)) => err_msg = Some("Invalid API key".into()),
                Ok((st, _)) => {
                    err_msg = Some(format!("Unable to verify API key (Fal returned {st})"));
                }
                Err(e) => err_msg = Some(e),
            }
        }
        "openai" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                "https://api.openai.com/v1/models",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = (200..300).contains(&st),
                Err(e) => err_msg = Some(e),
            }
        }
        "vercel-ai-gateway" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                "https://ai-gateway.vercel.sh/v1/models",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = (200..300).contains(&st),
                Err(e) => err_msg = Some(e),
            }
        }
        "anthropic" => {
            let mut h = IndexMap::new();
            h.insert("x-api-key".into(), api_key.to_string());
            h.insert("anthropic-version".into(), "2023-06-01".into());
            h.insert("content-type".into(), "application/json".into());
            let req_body = json!({
                "model": "claude-3-haiku-20240307",
                "max_tokens": 1,
                "messages": [{ "role": "user", "content": "test" }],
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                "https://api.anthropic.com/v1/messages",
                h,
                Some(req_body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = st != 401,
                Err(e) => err_msg = Some(e),
            }
        }
        "gemini" => {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1/models?key={}",
                url_encode_query_val(api_key)
            );
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                &url,
                IndexMap::new(),
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = (200..300).contains(&st),
                Err(e) => err_msg = Some(e),
            }
        }
        "openrouter" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                "https://openrouter.ai/api/v1/models",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = (200..300).contains(&st),
                Err(e) => err_msg = Some(e),
            }
        }
        "nous" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Content-Type".into(), "application/json".into());
            let req_body = json!({
                "model": NOUS_VALIDATION_MODEL,
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 1,
                "stream": false,
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                NOUS_CHAT_COMPLETIONS_URL,
                h,
                Some(req_body),
                Duration::from_secs(8),
                true,
            )
            .await
            {
                Ok((st, _)) => {
                    is_valid = is_nous_api_key_accepted(st);
                    if !is_valid {
                        err_msg = Some(nous_api_key_validation_error(st));
                    }
                }
                Err(e) => err_msg = Some(e),
            }
        }
        "glm" | "glm-cn" | "minimax" | "minimax-cn" | "alicode-intl" | "alims-intl" | "alicode"
        | "agentrouter" => {
            if let Some(cfg) = registry::transport(&provider) {
                let is_openai_fmt = matches!(
                    provider.as_str(),
                    "glm-cn" | "alicode" | "alicode-intl" | "alims-intl"
                );
                let base_url = cfg.base_url.as_deref().unwrap_or("");
                let mut h = IndexMap::new();
                let test_model = if is_openai_fmt {
                    h.insert("Authorization".into(), format!("Bearer {api_key}"));
                    h.insert("content-type".into(), "application/json".into());
                    default_model_for_provider(&provider).unwrap_or_else(|| "glm-4.7".into())
                } else {
                    h.insert("x-api-key".into(), api_key.to_string());
                    h.insert("anthropic-version".into(), "2023-06-01".into());
                    h.insert("content-type".into(), "application/json".into());
                    for (k, v) in &cfg.headers {
                        h.insert(k.clone(), v.clone());
                    }
                    default_model_for_provider(&provider)
                        .unwrap_or_else(|| "claude-sonnet-4-20250514".into())
                };
                let req_body = json!({
                    "model": test_model,
                    "max_tokens": 1,
                    "messages": [{ "role": "user", "content": "test" }],
                })
                .to_string();
                match send_probe_http(
                    &state,
                    Some(&creds),
                    "POST",
                    base_url,
                    h,
                    Some(req_body),
                    timeout,
                    true,
                )
                .await
                {
                    Ok((st, _)) => is_valid = st != 401 && st != 403,
                    Err(e) => err_msg = Some(e),
                }
            }
        }
        "kimi" => {
            let (url, method, h, body_val) = build_kimi_api_key_probe(api_key);
            let req_body = body_val.map(|v| v.to_string());
            match send_probe_http(
                &state,
                Some(&creds),
                method,
                &url,
                h,
                req_body,
                Duration::from_secs(8),
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = st != 401 && st != 403,
                Err(e) => err_msg = Some(e),
            }
        }
        "volcengine-ark" | "byteplus" => {
            if let Some(url) = registry::transport(&provider).and_then(|t| t.base_url.clone()) {
                let mut h = IndexMap::new();
                h.insert("Authorization".into(), format!("Bearer {api_key}"));
                h.insert("content-type".into(), "application/json".into());
                let req_body = json!({
                    "model": default_model_for_provider(&provider).unwrap_or_else(|| "test".into()),
                    "max_tokens": 1,
                    "messages": [{ "role": "user", "content": "test" }],
                })
                .to_string();
                match send_probe_http(
                    &state,
                    Some(&creds),
                    "POST",
                    &url,
                    h,
                    Some(req_body),
                    timeout,
                    true,
                )
                .await
                {
                    Ok((st, _)) => is_valid = st != 401 && st != 403,
                    Err(e) => err_msg = Some(e),
                }
            }
        }
        "deepseek" | "groq" | "xai" | "mistral" | "perplexity" | "together" | "fireworks"
        | "cerebras" | "cohere" | "nebius" | "siliconflow" | "hyperbolic" | "ollama"
        | "ollama-local" | "assemblyai" | "nanobanana" | "chutes" | "runcrate" | "synthetic"
        | "xiaomi-mimo" | "xiaomi-tokenplan" | "nvidia" => {
            if let Some(url) = resolve_validate_url_for_provider(&provider, &psd) {
                let mut h = IndexMap::new();
                if !api_key.is_empty() {
                    h.insert("Authorization".into(), format!("Bearer {api_key}"));
                }
                match send_probe_http(
                    &state,
                    Some(&creds),
                    "GET",
                    &url,
                    h,
                    None,
                    Duration::from_secs(8),
                    true,
                )
                .await
                {
                    Ok((st, _)) => {
                        is_valid = if provider == "xai" {
                            st == 200 || st == 403
                        } else if provider == "xiaomi-tokenplan" {
                            st != 401
                        } else {
                            (200..300).contains(&st)
                        };
                    }
                    Err(e) => err_msg = Some(e),
                }
            }
        }
        "opencode-go" => {
            let hash = hex::encode(Sha256::digest(api_key.as_bytes()));
            let session_id = format!("validate-{}", hash.get(..16).unwrap_or(&hash));
            let mut h = IndexMap::new();
            h.insert("Content-Type".into(), "application/json".into());
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("x-opencode-session".into(), session_id);
            let req_body = json!({
                "model": default_model_for_provider("opencode-go").unwrap_or_else(|| "glm-5".into()),
                "messages": [{ "role": "user", "content": "ping" }],
                "max_tokens": 1,
                "stream": false,
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                "https://opencode.ai/inference/go/openai/v1/chat/completions",
                h,
                Some(req_body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = st != 401 && st != 403,
                Err(e) => err_msg = Some(e),
            }
        }
        "commandcode" => {
            let base_url = registry::transport("commandcode")
                .and_then(|t| t.base_url.clone())
                .unwrap_or_else(|| "https://api.commandcode.ai/alpha/generate".into());
            let model = default_model_for_provider("commandcode")
                .unwrap_or_else(|| "claude-sonnet-4-5".into());
            let mut ctx = RequestCtx::new(Some("commandcode"));
            let payload = openai_to_commandcode_request(
                &model,
                json!({
                    "messages": [{ "role": "user", "content": "ping" }],
                    "max_tokens": 1,
                    "stream": false,
                }),
                false,
                &mut ctx,
            )
            .unwrap_or_else(|_| json!({}));
            let thread_id = payload.get("threadId").and_then(Value::as_str);
            let h = build_commandcode_headers(Some(api_key), thread_id, None);
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                &base_url,
                h,
                Some(payload.to_string()),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = st != 401 && st != 403,
                Err(e) => err_msg = Some(e),
            }
        }
        "deepgram" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Token {api_key}"));
            match send_probe_http(
                &state,
                Some(&creds),
                "GET",
                "https://api.deepgram.com/v1/projects",
                h,
                None,
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = (200..300).contains(&st),
                Err(e) => err_msg = Some(e),
            }
        }
        "blackbox" => {
            let mut h = IndexMap::new();
            h.insert("Authorization".into(), format!("Bearer {api_key}"));
            h.insert("Content-Type".into(), "application/json".into());
            let req_body = json!({
                "model": "gpt-4o",
                "messages": [{ "role": "user", "content": "test" }],
                "max_tokens": 10,
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                "https://api.blackbox.ai/chat/completions",
                h,
                Some(req_body),
                timeout,
                true,
            )
            .await
            {
                Ok((st, _)) => is_valid = st == 200 || st == 400,
                Err(e) => err_msg = Some(e),
            }
        }
        "vertex" | "vertex-partner" => {
            if let Ok(parsed) = serde_json::from_str::<Value>(api_key) {
                if parsed.get("type").and_then(Value::as_str) == Some("service_account") {
                    is_valid = parsed
                        .get("client_email")
                        .and_then(Value::as_str)
                        .is_some_and(|s| !s.is_empty())
                        && parsed
                            .get("private_key")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty())
                        && parsed
                            .get("project_id")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                } else {
                    is_valid = false;
                }
            } else {
                let url = format!(
                    "https://aiplatform.googleapis.com/v1/publishers/google/models/__probe__:generateContent?key={}",
                    url_encode_query_val(api_key)
                );
                let mut h = IndexMap::new();
                h.insert("Content-Type".into(), "application/json".into());
                match send_probe_http(
                    &state,
                    Some(&creds),
                    "POST",
                    &url,
                    h,
                    Some("{}".into()),
                    timeout,
                    true,
                )
                .await
                {
                    Ok((st, _)) => is_valid = st != 401 && st != 403,
                    Err(e) => err_msg = Some(e),
                }
            }
        }
        "grok-web" => {
            let token = api_key.strip_prefix("sso=").unwrap_or(api_key);
            let statsig_id = base64::engine::general_purpose::STANDARD
                .encode("e:TypeError: Cannot read properties of null (reading 'children')");
            let trace_id = format!("{}{}", uuid::Uuid::new_v4().simple(), "");
            let span_full = uuid::Uuid::new_v4().simple().to_string();
            let span_id = span_full.get(..16).unwrap_or(&span_full);
            let mut h = IndexMap::new();
            h.insert("Accept".into(), "*/*".into());
            h.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
            h.insert("Cache-Control".into(), "no-cache".into());
            h.insert("Content-Type".into(), "application/json".into());
            h.insert("Cookie".into(), format!("sso={token}"));
            h.insert("Origin".into(), "https://grok.com".into());
            h.insert("Pragma".into(), "no-cache".into());
            h.insert("Referer".into(), "https://grok.com/".into());
            h.insert("User-Agent".into(), CHROME_136_UA.into());
            h.insert("x-statsig-id".into(), statsig_id);
            h.insert("x-xai-request-id".into(), uuid::Uuid::new_v4().to_string());
            h.insert("traceparent".into(), format!("00-{trace_id}-{span_id}-00"));
            let req_body = json!({
                "temporary": true,
                "modelName": "grok-4",
                "modelMode": "MODEL_MODE_GROK_4",
                "message": "ping",
                "fileAttachments": [],
                "imageAttachments": [],
                "disableSearch": false,
                "enableImageGeneration": false,
                "returnImageBytes": false,
                "returnRawGrokInXaiRequest": false,
                "enableImageStreaming": false,
                "imageGenerationCount": 0,
                "forceConcise": false,
                "toolOverrides": {},
                "enableSideBySide": true,
                "sendFinalMetadata": true,
                "isReasoning": false,
                "disableTextFollowUps": true,
                "disableMemory": true,
                "forceSideBySide": false,
                "isAsyncChat": false,
                "disableSelfHarmShortCircuit": false,
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                "https://grok.com/rest/app-chat/conversations/new",
                h,
                Some(req_body),
                timeout,
                true,
            )
            .await
            {
                Ok((401 | 403, _)) => {
                    is_valid = false;
                    err_msg = Some(
                        "Invalid SSO cookie — re-paste from grok.com DevTools → Cookies → sso"
                            .into(),
                    );
                }
                Ok(_) => is_valid = true,
                Err(e) => err_msg = Some(e),
            }
        }
        "perplexity-web" => {
            let token = api_key
                .strip_prefix("__Secure-next-auth.session-token=")
                .unwrap_or(api_key);
            let mut h = IndexMap::new();
            h.insert("Content-Type".into(), "application/json".into());
            h.insert("Accept".into(), "text/event-stream".into());
            h.insert("Origin".into(), "https://www.perplexity.ai".into());
            h.insert("Referer".into(), "https://www.perplexity.ai/".into());
            h.insert("User-Agent".into(), CHROME_136_UA.into());
            h.insert("X-App-ApiClient".into(), "default".into());
            h.insert("X-App-ApiVersion".into(), "2.18".into());
            h.insert(
                "Cookie".into(),
                format!("__Secure-next-auth.session-token={token}"),
            );
            let req_body = json!({
                "query_str": "ping",
                "params": {
                    "query_str": "ping",
                    "search_focus": "internet",
                    "mode": "concise",
                    "model_preference": "pplx_pro",
                    "sources": ["web"],
                    "attachments": [],
                    "frontend_uuid": uuid::Uuid::new_v4().to_string(),
                    "frontend_context_uuid": uuid::Uuid::new_v4().to_string(),
                    "version": "2.18",
                    "language": "en-US",
                    "timezone": "UTC",
                    "search_recency_filter": Value::Null,
                    "is_incognito": true,
                    "use_schematized_api": true,
                    "last_backend_uuid": Value::Null,
                }
            })
            .to_string();
            match send_probe_http(
                &state,
                Some(&creds),
                "POST",
                "https://www.perplexity.ai/rest/sse/perplexity_ask",
                h,
                Some(req_body),
                timeout,
                true,
            )
            .await
            {
                Ok((401 | 403, _)) => {
                    is_valid = false;
                    err_msg = Some(
                        "Invalid session cookie — re-paste __Secure-next-auth.session-token from perplexity.ai".into(),
                    );
                }
                Ok(_) => is_valid = true,
                Err(e) => err_msg = Some(e),
            }
        }
        "qoder" | "qoder-cn" => {
            match resolve_qoder_credentials(&state.http, &provider, &creds).await {
                Ok(resolved) => {
                    is_valid = resolve_qoder_models(&state.http, &provider, &resolved, true)
                        .await
                        .is_some_and(|m| !m.is_empty());
                }
                Err(e) => {
                    is_valid = false;
                    err_msg = Some(e);
                }
            }
        }
        _ => {
            let Some(cfg) = registry::transport(&provider) else {
                return json_response(
                    400,
                    &json!({ "error": "Provider validation not supported" }),
                    &[],
                );
            };
            let is_openai_fmt = cfg.format.as_deref().unwrap_or("openai") == "openai";
            let Some(base_url) = cfg.base_url.as_deref().filter(|s| !s.is_empty()) else {
                return json_response(
                    400,
                    &json!({ "error": "Provider validation not supported" }),
                    &[],
                );
            };
            if !is_openai_fmt {
                return json_response(
                    400,
                    &json!({ "error": "Provider validation not supported" }),
                    &[],
                );
            }
            if cfg.no_auth {
                is_valid = true;
            } else {
                let mut h = cfg.headers.clone();
                h.insert("Content-Type".into(), "application/json".into());
                if cfg.extra.get("authHeader").and_then(Value::as_str) == Some("x-api-key") {
                    h.insert("X-API-Key".into(), api_key.to_string());
                } else {
                    h.insert("Authorization".into(), format!("Bearer {api_key}"));
                }
                let models_base = base_url
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/chatbot");
                let models_url = format!("{}/models", models_base.trim_end_matches('/'));
                let mut probe_decided: Option<bool> = None;
                if let Ok((st, _)) = send_probe_http(
                    &state,
                    Some(&creds),
                    "GET",
                    &models_url,
                    h.clone(),
                    None,
                    Duration::from_secs(8),
                    true,
                )
                .await
                {
                    if st == 401 || st == 403 {
                        probe_decided = Some(false);
                    } else if (200..300).contains(&st) {
                        probe_decided = Some(true);
                    }
                }
                if let Some(decided) = probe_decided {
                    is_valid = decided;
                } else {
                    let model =
                        default_model_for_provider(&provider).unwrap_or_else(|| "test".to_string());
                    let chat_body = json!({
                        "model": model,
                        "messages": [{ "role": "user", "content": "ping" }],
                        "max_tokens": 1,
                    })
                    .to_string();
                    match send_probe_http(
                        &state,
                        Some(&creds),
                        "POST",
                        base_url,
                        h,
                        Some(chat_body),
                        Duration::from_secs(10),
                        true,
                    )
                    .await
                    {
                        Ok((st, _)) => is_valid = st != 401 && st != 403,
                        Err(e) => err_msg = Some(e),
                    }
                }
            }
        }
    }

    json_response(
        200,
        &json!({
            "valid": is_valid,
            "error": if is_valid { Value::Null } else { json!(err_msg.unwrap_or_else(|| "Invalid API key".into())) },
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
        let summary = test_single_connection_inner(&state, conn).await;
        if summary.valid {
            passed += 1;
        }
        results.push(json!({
            "provider": conn.provider,
            "connectionId": conn.id,
            "connectionName": conn.display_name(),
            "authType": conn.auth_type,
            "valid": summary.valid,
            "refreshed": summary.refreshed,
            "latencyMs": summary.latency_ms,
            "error": summary.error,
            "testedAt": summary.tested_at,
        }));
    }

    let total = results.len();
    json_response(
        200,
        &json!({
            "mode": mode,
            "providerId": provider_id,
            "results": results,
            "testedAt": now_iso(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RuntimeConfig;
    use crate::db::Db;
    use crate::executor::HttpClients;

    #[test]
    fn classify_oauth_probe_handles_codex_grok_and_google_ai_plan() {
        // Codex 400 is silent success (no warning)
        let codex = classify_oauth_probe_result("codex", 400, r#"{"error":"empty input"}"#);
        assert!(codex.valid);
        assert!(!codex.soft);
        assert!(codex.error.is_none());

        // Grok CLI 402 is soft success with spending-limit warning
        let grok = classify_oauth_probe_result("grok-cli", 402, "spending limit");
        assert!(grok.valid);
        assert!(grok.soft);
        assert!(grok
            .error
            .as_deref()
            .unwrap_or("")
            .contains("credits are exhausted"));

        // Google AI Plan 400 only passes when body explains model isn't supported for per-user quota
        let gap_ok = classify_oauth_probe_result(
            "google-ai-plan",
            400,
            "Model is not supported for per-user quota",
        );
        assert!(gap_ok.valid);
        assert!(!gap_ok.soft);

        let gap_bad = classify_oauth_probe_result("google-ai-plan", 400, "invalid argument");
        assert!(!gap_bad.valid);
        assert_eq!(gap_bad.error.as_deref(), Some("API returned 400"));

        // Universal 401/403
        assert_eq!(
            classify_oauth_probe_result("github", 401, "")
                .error
                .as_deref(),
            Some("Token invalid or revoked")
        );
        assert_eq!(
            classify_oauth_probe_result("github", 403, "")
                .error
                .as_deref(),
            Some("Access denied")
        );
    }

    #[test]
    fn probe_url_and_kimi_dual_key_resolution() {
        // Kimi coding key (`sk-kimi-...`) -> Anthropic messages POST probe
        let (url_code, method_code, hdrs_code, body_code) =
            build_kimi_api_key_probe("sk-kimi-abc123");
        assert_eq!(method_code, "POST");
        assert!(url_code.contains("kimi"));
        assert_eq!(
            hdrs_code.get("x-api-key").map(String::as_str),
            Some("sk-kimi-abc123")
        );
        assert!(body_code.is_some());

        // Kimi platform key (`sk-...`) -> Moonshot GET /v1/models
        let (url_plat, method_plat, hdrs_plat, body_plat) =
            build_kimi_api_key_probe("sk-moonshot-xyz");
        assert_eq!(method_plat, "GET");
        assert_eq!(url_plat, KIMI_PLATFORM_MODELS_URL);
        assert_eq!(
            hdrs_plat.get("Authorization").map(String::as_str),
            Some("Bearer sk-moonshot-xyz")
        );
        assert!(body_plat.is_none());

        // Xiaomi TokenPlan regional URL & Ollama local host
        let mut psd = Map::new();
        psd.insert("region".into(), json!("cn"));
        assert_eq!(
            resolve_validate_url_for_provider("xiaomi-tokenplan", &psd).as_deref(),
            Some("https://token-plan-cn.xiaomimimo.com/v1/models")
        );
        psd.insert("ollamaHost".into(), json!("http://192.168.1.5:11434/"));
        assert_eq!(
            resolve_validate_url_for_provider("ollama-local", &psd).as_deref(),
            Some("http://192.168.1.5:11434/api/tags")
        );

        // Anthropic-compatible base URL normalization
        assert_eq!(
            normalize_anthropic_messages_url("https://proxy.example.com/"),
            "https://proxy.example.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_messages_url("https://proxy.example.com/v1/messages"),
            "https://proxy.example.com/v1/messages"
        );

        // Zed OAuth probe uses `{userId} {token}` (NOT Bearer)
        let mut zed_psd = Map::new();
        zed_psd.insert("userId".into(), json!("4242"));
        zed_psd.insert("systemId".into(), json!("sys-1"));
        let zed_creds = Credentials {
            access_token: Some(Secret::new("zed-secret")),
            provider_specific_data: zed_psd,
            ..Default::default()
        };
        let (z_url, z_method, z_hdrs, _) =
            build_oauth_probe_request("zed", "zed-secret", &zed_creds).unwrap();
        assert_eq!(z_url, format!("{ZED_CLOUD_BASE_URL}/client/users/me"));
        assert_eq!(z_method, "GET");
        assert_eq!(
            z_hdrs.get("Authorization").map(String::as_str),
            Some("4242 zed-secret")
        );
        assert_eq!(
            z_hdrs.get(ZED_HEADER_SYSTEM_ID).map(String::as_str),
            Some("sys-1")
        );
    }

    #[tokio::test]
    async fn hydrate_creds_proxy_resolves_proxy_pool_and_vercel_relay() {
        let tmp = std::env::temp_dir().join(format!(
            "ninerouter_proxy_pool_test_{}.db",
            uuid::Uuid::new_v4()
        ));
        let db = Db::open(&tmp).expect("open temp db");

        // Create HTTP proxy pool
        let mut pool_in = Map::new();
        pool_in.insert("name".into(), json!("Corp Proxy"));
        pool_in.insert("type".into(), json!("http"));
        pool_in.insert("proxyUrl".into(), json!("http://127.0.0.1:8888"));
        pool_in.insert("noProxy".into(), json!("localhost,127.0.0.1"));
        pool_in.insert("strictProxy".into(), json!(true));
        pool_in.insert("isActive".into(), json!(true));
        let pool = db.create_proxy_pool(pool_in).await.expect("create pool");
        let pool_id = pool["id"].as_str().expect("pool id").to_string();

        let mut creds = Credentials::default();
        creds
            .provider_specific_data
            .insert("proxyPoolId".into(), json!(pool_id));
        hydrate_creds_proxy(&db, &mut creds, false).await;
        assert_eq!(
            creds
                .provider_specific_data
                .get("connectionProxyEnabled")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            creds.psd_str("connectionProxyUrl"),
            Some("http://127.0.0.1:8888")
        );
        assert_eq!(
            creds
                .provider_specific_data
                .get("strictProxy")
                .and_then(Value::as_bool),
            Some(true)
        );

        // HttpClients::client_for honors hydrated proxy pool without error
        let cfg = RuntimeConfig::for_test(std::env::temp_dir());
        let http = HttpClients::from_config(&cfg).expect("http clients");
        assert!(http
            .client_for("https://api.openai.com/v1/models", Some(&creds))
            .is_ok());

        // Create Vercel relay pool and verify apply_relay_url rewrites target + headers
        let mut relay_in = Map::new();
        relay_in.insert("name".into(), json!("Edge Relay"));
        relay_in.insert("type".into(), json!("vercel"));
        relay_in.insert(
            "proxyUrl".into(),
            json!("https://relay.example.vercel.app/api/relay"),
        );
        relay_in.insert("isActive".into(), json!(true));
        let relay = db.create_proxy_pool(relay_in).await.expect("create relay");
        let relay_id = relay["id"].as_str().expect("relay id").to_string();

        let mut r_creds = Credentials::default();
        r_creds
            .provider_specific_data
            .insert("proxyPoolId".into(), json!(relay_id));
        hydrate_creds_proxy(&db, &mut r_creds, false).await;
        assert_eq!(
            r_creds.psd_str("vercelRelayUrl"),
            Some("https://relay.example.vercel.app/api/relay")
        );
        let mut hdrs = IndexMap::new();
        let target = apply_relay_url(
            "https://api.anthropic.com/api/oauth/usage?cedar_ember=1",
            &mut hdrs,
            &r_creds,
        );
        assert_eq!(target, "https://relay.example.vercel.app/api/relay");
        assert_eq!(
            hdrs.get("x-relay-target").map(String::as_str),
            Some("https://api.anthropic.com")
        );
        assert_eq!(
            hdrs.get("x-relay-path").map(String::as_str),
            Some("/api/oauth/usage?cedar_ember=1")
        );

        let _ = std::fs::remove_file(&tmp);
    }
}

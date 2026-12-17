//! Extended provider & model management endpoints:
//! - `GET /api/providers/{id}/models`
//! - `POST /api/providers/{id}/test-models`
//! - `GET /api/providers/client`
//! - `GET /api/providers/kilo/free-models`
//! - `GET /api/providers/suggested-models`
//! - Kind-dispatched `POST /api/models/test` (`llm`, `embedding`, `image`, `stt`, `systemone`)
//!
//! Reference: `src/app/api/providers/{[id]/models,[id]/test-models,client,kilo/free-models,suggested-models}/route.js`,
//! `src/app/api/models/test/route.js`.

use crate::db::{Connection, ConnectionFilter};
use crate::error::json_response;
use crate::registry;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

type KiloFreeCache = Mutex<Option<(Instant, Vec<Value>)>>;

static KILO_FREE_CACHE: LazyLock<KiloFreeCache> = LazyLock::new(|| Mutex::new(None));

/// `GET /api/providers/{id}/models` — live upstream model listing for a connection or compatible node.
pub async fn provider_models_live(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let creds = Credentials::from_connection(&conn);
    let provider = conn.provider.clone();
    let alias = registry::provider_alias(&provider);

    // Build upstream `/models` URL
    let models_url = if registry::is_openai_compatible(&provider)
        || registry::is_anthropic_compatible(&provider)
    {
        creds.psd_str("baseUrl").map(|b| {
            format!(
                "{}/models",
                b.trim_end_matches('/')
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/messages")
                    .trim_end_matches("/responses")
            )
        })
    } else if provider == "ollama-local" {
        let base = creds
            .psd_str("baseUrl")
            .unwrap_or("http://localhost:11434")
            .trim_end_matches('/');
        Some(format!("{base}/api/tags"))
    } else {
        registry::transport(&provider)
            .and_then(|t| t.base_url.as_deref())
            .map(|b| {
                format!(
                    "{}/models",
                    b.trim_end_matches('/')
                        .trim_end_matches("/chat/completions")
                        .trim_end_matches("/messages")
                        .trim_end_matches("/responses")
                )
            })
    };

    let mut live_models: Vec<Value> = Vec::new();
    if let Some(url) = models_url {
        if let Ok(client) = state.http.client_for(&url, Some(&creds)) {
            let mut req = client.get(&url).header("Accept", "application/json");
            if let Some(tok) = creds.token() {
                if provider == "anthropic" || registry::is_anthropic_compatible(&provider) {
                    req = req
                        .header("x-api-key", tok)
                        .header("anthropic-version", "2023-06-01");
                } else {
                    req = req.header("Authorization", format!("Bearer {tok}"));
                }
            }
            if let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(12), req.send()).await {
                if resp.status().is_success() {
                    if let Ok(v) = resp.json::<Value>().await {
                        if let Some(arr) = v
                            .get("data")
                            .or_else(|| v.get("models"))
                            .and_then(Value::as_array)
                        {
                            for item in arr {
                                let mid = item
                                    .get("id")
                                    .or_else(|| item.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                if mid.is_empty() {
                                    continue;
                                }
                                let caps = registry::capabilities::get_capabilities_for_model(
                                    &provider, mid,
                                );
                                live_models.push(json!({
                                    "id": mid,
                                    "name": item.get("display_name").or_else(|| item.get("name")).and_then(Value::as_str).unwrap_or(mid),
                                    "provider": provider,
                                    "capabilities": {
                                        "vision": caps.vision,
                                        "tools": caps.tools,
                                        "reasoning": caps.reasoning,
                                        "pdf": caps.pdf,
                                    }
                                }));
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback to static registry catalog if live endpoint unavailable
    if live_models.is_empty() {
        for m in registry::models::models_for_provider(&alias) {
            let caps = registry::capabilities::get_capabilities_for_model(&provider, &m.id);
            live_models.push(json!({
                "id": m.id,
                "name": m.name.as_deref().unwrap_or(&m.id),
                "provider": provider,
                "capabilities": {
                    "vision": caps.vision,
                    "tools": caps.tools,
                    "reasoning": caps.reasoning,
                    "pdf": caps.pdf,
                }
            }));
        }
    }

    json_response(
        200,
        &json!({ "provider": provider, "connectionId": conn.id, "models": live_models }),
        &[],
    )
}

/// `POST /api/providers/{id}/test-models` — sequential warmup + parallel multi-model ping.
pub async fn test_provider_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let alias = registry::provider_alias(&conn.provider);
    let mut models: Vec<String> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if models.is_empty() {
        models = registry::models::models_for_provider(&alias)
            .iter()
            .take(6)
            .map(|m| m.id.clone())
            .collect();
    }

    let ping_one = |st: AppState, prov: String, model_id: String, model_name: String| async move {
        let started = Instant::now();
        let req_body = json!({
            "model": format!("{prov}/{model_id}"),
            "messages": [{ "role": "user", "content": "hi" }],
            "max_tokens": 5,
            "stream": false
        });
        let resp = crate::handlers::chat::handle_chat_body(
            &st,
            &axum::http::HeaderMap::new(),
            "/v1/chat/completions",
            None,
            req_body,
        )
        .await;
        let status = resp.status().as_u16();
        let ok = resp.status().is_success();
        json!({
            "modelId": model_id,
            "name": model_name,
            "ok": ok,
            "status": status,
            "latencyMs": started.elapsed().as_millis() as u64,
        })
    };

    let mut results = Vec::with_capacity(models.len());
    let mut iter = models.into_iter().map(|mid| {
        let name = registry::find_model(&alias, &mid)
            .and_then(|m| m.name.clone())
            .unwrap_or_else(|| mid.clone());
        (mid, name)
    });
    // First model runs sequentially as warmup (refreshes token if expired)
    if let Some((first_id, first_name)) = iter.next() {
        results.push(ping_one(state.clone(), conn.provider.clone(), first_id, first_name).await);
    }
    // Remaining models execute concurrently
    let futs: Vec<_> = iter
        .map(|(mid, mname)| ping_one(state.clone(), conn.provider.clone(), mid, mname))
        .collect();
    results.extend(join_all(futs).await);

    json_response(
        200,
        &json!({
            "provider": conn.provider,
            "connectionId": conn.id,
            "results": results,
        }),
        &[],
    )
}

const CLIENT_SAFE_FIELDS: &[&str] = &[
    "id",
    "provider",
    "authType",
    "name",
    "email",
    "displayName",
    "priority",
    "globalPriority",
    "isActive",
    "defaultModel",
    "testStatus",
    "lastError",
    "lastErrorAt",
    "errorCode",
    "expiresAt",
    "lastUsedAt",
    "consecutiveUseCount",
    "createdAt",
    "updatedAt",
];

const CLIENT_SAFE_PSD_FIELDS: &[&str] = &[
    "baseUrl",
    "azureEndpoint",
    "deployment",
    "apiVersion",
    "accountId",
    "region",
    "projectId",
    "resourceUrl",
    "proxyPoolId",
    "connectionProxyEnabled",
    "connectionProxyUrl",
    "connectionNoProxy",
    "githubLogin",
    "githubName",
    "githubEmail",
    "githubUserId",
    "username",
    "firstName",
    "lastName",
    "authMethod",
    "authKind",
    "profileArn",
];

fn mask_client_name(name: &str) -> String {
    if name.chars().count() <= 16 {
        return name.to_string();
    }
    let mut run = 0usize;
    let mut has_long_token = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            run += 1;
            if run >= 32 {
                has_long_token = true;
                break;
            }
        } else {
            run = 0;
        }
    }
    if has_long_token {
        let prefix: String = name.chars().take(8).collect();
        format!("{prefix}***")
    } else {
        name.to_string()
    }
}

fn sanitize_client_connection(conn: &Connection) -> Value {
    let raw = conn.to_value();
    let mut safe = Map::new();
    if let Some(obj) = raw.as_object() {
        for &f in CLIENT_SAFE_FIELDS {
            if let Some(v) = obj.get(f) {
                safe.insert(f.to_string(), v.clone());
            }
        }
        if let Some(name_str) = safe.get("name").and_then(Value::as_str).map(str::to_string) {
            safe.insert("name".into(), json!(mask_client_name(&name_str)));
        }
        if let Some(psd_obj) = obj.get("providerSpecificData").and_then(Value::as_object) {
            let mut psd = Map::new();
            for &f in CLIENT_SAFE_PSD_FIELDS {
                if let Some(v) = psd_obj.get(f) {
                    psd.insert(f.to_string(), v.clone());
                }
            }
            safe.insert("providerSpecificData".into(), Value::Object(psd));
        }
    }
    Value::Object(safe)
}

fn usage_supported_provider_order() -> Vec<String> {
    registry::registry()
        .entries
        .iter()
        .filter(|e| {
            e.extra
                .get("features")
                .and_then(|f| f.get("usage"))
                .and_then(Value::as_bool)
                == Some(true)
        })
        .map(|e| e.id.clone())
        .collect()
}

fn is_usage_eligible_connection(conn: &Connection) -> bool {
    let Some(entry) = registry::entry(&conn.provider) else {
        return false;
    };
    let features = entry.extra.get("features");
    let usage_supported = features
        .and_then(|f| f.get("usage"))
        .and_then(Value::as_bool)
        == Some(true);
    if !usage_supported {
        return false;
    }
    let usage_apikey = features
        .and_then(|f| f.get("usageApikey"))
        .and_then(Value::as_bool)
        == Some(true);
    let is_lease = matches!(
        conn.provider.as_str(),
        "minimax-code" | "minimax-code-global"
    ) && conn
        .provider_specific_data()
        .get("leaseMode")
        .and_then(Value::as_bool)
        == Some(true);
    conn.auth_type == "oauth" || is_lease || usage_apikey
}

#[derive(Deserialize)]
pub struct ClientProvidersQuery {
    pub page: Option<String>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<String>,
    pub provider: Option<String>,
    #[serde(rename = "accountStatus")]
    pub account_status: Option<String>,
    pub sort: Option<String>,
}

/// `GET /api/providers/client` — matches `src/app/api/providers/client/route.js`.
pub async fn list_client_providers(
    State(state): State<AppState>,
    Query(q): Query<ClientProvidersQuery>,
) -> Response {
    let provider_filter = q
        .provider
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    let account_status = q
        .account_status
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    let sort = q
        .sort
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("priority");
    let parse_pos = |s: Option<&str>, fallback: usize| -> usize {
        s.and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(fallback)
    };
    let page = parse_pos(q.page.as_deref(), 1);
    let page_size = parse_pos(q.page_size.as_deref(), 20).min(500);

    let all_connections = match state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        Ok(c) => c,
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch providers" }), &[]);
        }
    };

    let eligible: Vec<Connection> = all_connections
        .into_iter()
        .filter(is_usage_eligible_connection)
        .collect();
    let provider_options: Vec<String> = eligible
        .iter()
        .map(|c| c.provider.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let provider_filtered: Vec<Connection> = eligible
        .iter()
        .filter(|c| provider_filter == "all" || c.provider == provider_filter)
        .cloned()
        .collect();
    let provider_filtered_len = provider_filtered.len();

    let mut account_filtered: Vec<Connection> = provider_filtered
        .into_iter()
        .filter(|c| match account_status {
            "active" => c.is_active,
            "inactive" => !c.is_active,
            _ => true,
        })
        .collect();

    if sort == "provider" {
        let order = usage_supported_provider_order();
        let idx = |p: &str| order.iter().position(|x| x == p).unwrap_or(usize::MAX);
        account_filtered.sort_by(|a, b| {
            idx(&a.provider)
                .cmp(&idx(&b.provider))
                .then_with(|| a.provider.cmp(&b.provider))
        });
    } else {
        account_filtered.sort_by(|a, b| {
            let pa = a
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            let pb = b
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            pa.cmp(&pb).then_with(|| a.provider.cmp(&b.provider))
        });
    }

    let total = account_filtered.len();
    let total_pages = (total.div_ceil(page_size)).max(1);
    let current_page = page.min(total_pages);
    let offset = (current_page - 1) * page_size;
    let page_connections: Vec<Value> = account_filtered
        .iter()
        .skip(offset)
        .take(page_size)
        .map(sanitize_client_connection)
        .collect();

    json_response(
        200,
        &json!({
            "connections": page_connections,
            "providerOptions": provider_options,
            "pagination": {
                "page": current_page,
                "pageSize": page_size,
                "total": total,
                "totalPages": total_pages,
            },
            "totals": {
                "eligibleConnections": eligible.len(),
                "providerFilteredConnections": provider_filtered_len,
            },
        }),
        &[],
    )
}

/// `GET /api/providers/kilo/free-models` — matches `src/app/api/providers/kilo/free-models/route.js`.
pub async fn kilo_free_models(State(state): State<AppState>) -> Response {
    let stale_cache: Option<Vec<Value>> = KILO_FREE_CACHE.lock().ok().and_then(|guard| {
        guard.as_ref().map(|(at, models)| {
            if at.elapsed() < Duration::from_secs(3600) {
                // Handled below
                models.clone()
            } else {
                models.clone()
            }
        })
    });
    if let Ok(guard) = KILO_FREE_CACHE.lock() {
        if let Some((at, models)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(3600) {
                return json_response(200, &json!({ "models": models, "cached": true }), &[]);
            }
        }
    }

    let url = "https://api.kilo.ai/api/gateway/models";
    let fetch_res: Result<Vec<Value>, String> = async {
        let client = state.http.client_for(url, None)?;
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            client.get(url).header("Accept", "application/json").send(),
        )
        .await
        .map_err(|_| "Request timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Kilo API returned {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        let all = v
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let free: Vec<Value> = all
            .into_iter()
            .filter(|m| m.get("isFree") == Some(&Value::Bool(true)))
            .map(|m| {
                json!({
                    "id": m.get("id").cloned().unwrap_or(Value::Null),
                    "name": m.get("name").cloned().unwrap_or(Value::Null),
                    "isFree": true,
                    "context_length": m.get("context_length").and_then(Value::as_i64).unwrap_or(0),
                })
            })
            .collect();
        Ok(free)
    }
    .await;

    match fetch_res {
        Ok(free_models) => {
            if let Ok(mut guard) = KILO_FREE_CACHE.lock() {
                *guard = Some((Instant::now(), free_models.clone()));
            }
            json_response(200, &json!({ "models": free_models, "cached": false }), &[])
        }
        Err(err) => {
            if let Some(cached) = stale_cache {
                return json_response(
                    200,
                    &json!({ "models": cached, "cached": true, "warning": err }),
                    &[],
                );
            }
            json_response(
                502,
                &json!({ "models": [], "error": format!("Failed to fetch Kilo models: {err}") }),
                &[],
            )
        }
    }
}

fn filter_suggested_models(filter_type: &str, raw: &[Value]) -> Option<Vec<Value>> {
    match filter_type {
        "openrouter-free" => {
            let mut items: Vec<(i64, Value)> = raw
                .iter()
                .filter_map(|m| {
                    let prompt = m.pointer("/pricing/prompt").and_then(Value::as_str);
                    let comp = m.pointer("/pricing/completion").and_then(Value::as_str);
                    let ctx = m.get("context_length").and_then(Value::as_i64).unwrap_or(0);
                    if prompt == Some("0") && comp == Some("0") && ctx >= 200_000 {
                        Some((
                            ctx,
                            json!({
                                "id": m.get("id").cloned().unwrap_or(Value::Null),
                                "name": m.get("name").cloned().unwrap_or(Value::Null),
                                "contextLength": ctx,
                            }),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            items.sort_by(|a, b| b.0.cmp(&a.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "opencode-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    if id == "deepseek-v4-flash-free" {
                        return None;
                    }
                    if id.ends_with("-free") || id == "big-pickle" {
                        Some(json!({ "id": id, "name": id }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        "opencode-go" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    Some(json!({ "id": id, "name": id }))
                })
                .collect();
            Some(out)
        }
        "mimo-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
                    if id.starts_with("mimo") || name.to_ascii_lowercase().contains("mimo") {
                        Some(json!({ "id": id, "name": name }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        "minimax-code" => {
            let env = raw.first()?;
            let providers = env.get("providers").and_then(Value::as_array)?;
            let mm = providers
                .iter()
                .find(|p| p.get("providerId").and_then(Value::as_str) == Some("minimax"))?;
            let ms = mm.pointer("/config/models").and_then(Value::as_object)?;
            let mut items: Vec<(i64, Value)> = ms
                .iter()
                .filter(|(id, m)| !id.trim().is_empty() && m.is_object())
                .map(|(id, m)| {
                    let ctx = m.pointer("/limit/context").and_then(Value::as_i64);
                    let mut o = Map::new();
                    o.insert("id".into(), json!(id));
                    o.insert(
                        "name".into(),
                        json!(m.get("name").and_then(Value::as_str).unwrap_or(id)),
                    );
                    if let Some(c) = ctx.filter(|&n| n > 0) {
                        o.insert("contextLength".into(), json!(c));
                    }
                    (ctx.unwrap_or(0), Value::Object(o))
                })
                .collect();
            items.sort_by(|a, b| b.0.cmp(&a.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "airforce-free" => {
            let mut items: Vec<(String, Value)> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    let is_free = m.get("tier").and_then(Value::as_str) == Some("free")
                        || id.ends_with(":free");
                    let supports_chat = m.get("supports_chat") == Some(&Value::Bool(true));
                    let media_ok = matches!(
                        m.get("media_type").and_then(Value::as_str),
                        None | Some("chat") | Some("text")
                    );
                    if is_free && supports_chat && media_ok {
                        Some((
                            id.to_string(),
                            json!({
                                "id": id,
                                "name": m.get("name").and_then(Value::as_str).unwrap_or(id),
                                "contextLength": m.get("context_length").cloned().unwrap_or(Value::Null),
                            }),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "nous-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    let is_free = id.ends_with(":free")
                        || (m.pointer("/pricing/prompt").and_then(Value::as_str) == Some("0")
                            && m.pointer("/pricing/completion").and_then(Value::as_str)
                                == Some("0"));
                    if is_free {
                        Some(json!({
                            "id": id,
                            "name": m.get("name").and_then(Value::as_str).unwrap_or(id),
                            "contextLength": m.get("context_length").cloned().unwrap_or(Value::Null),
                        }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        _ => None,
    }
}

/// `GET /api/providers/suggested-models?url=...&type=...` — matches `suggested-models/route.js`.
pub async fn suggested_models(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let url = q.get("url").map(|s| s.trim()).filter(|s| !s.is_empty());
    let filter_type = q.get("type").map(|s| s.trim()).filter(|s| !s.is_empty());
    let (Some(url), Some(filter_type)) = (url, filter_type) else {
        return json_response(400, &json!({ "error": "Missing url or type" }), &[]);
    };
    if !matches!(
        filter_type,
        "openrouter-free"
            | "opencode-free"
            | "opencode-go"
            | "mimo-free"
            | "minimax-code"
            | "airforce-free"
            | "nous-free"
    ) {
        return json_response(400, &json!({ "error": "Unknown filter type" }), &[]);
    }

    // Only allow public HTTP(S) URLs
    let parsed_ok = url::Url::parse(url).ok().is_some_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str()
                .is_some_and(|h| !crate::util::is_loopback_hostname(h))
    });
    if !parsed_ok {
        return json_response(200, &json!({ "data": [] }), &[]);
    }

    let Ok(client) = state.http.client_for(url, None) else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(10), client.get(url).send()).await
    else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    if !resp.status().is_success() {
        return json_response(200, &json!({ "data": [] }), &[]);
    }
    let Ok(v) = resp.json::<Value>().await else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    let raw_val = v.get("data").or_else(|| v.get("models")).unwrap_or(&v);
    let arr: Vec<Value> = match raw_val {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![raw_val.clone()],
        _ => Vec::new(),
    };
    let data = filter_suggested_models(filter_type, &arr).unwrap_or_default();
    json_response(200, &json!({ "data": data }), &[])
}

/// Kind-dispatched `POST /api/models/test` (`llm`, `embedding`, `image`, `stt`, `systemone`).
pub async fn test_model_by_kind(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "model is required" }), &[]);
    };
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("llm")
        .to_ascii_lowercase();
    let started = Instant::now();
    let headers = axum::http::HeaderMap::new();

    let resp = match kind.as_str() {
        "embedding" => {
            let payload =
                serde_json::to_vec(&json!({ "model": model, "input": "ping" })).unwrap_or_default();
            crate::handlers::embeddings::handle_embeddings(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static("/v1/embeddings")),
                Bytes::from(payload),
            )
            .await
        }
        "image" => {
            let payload = serde_json::to_vec(
                &json!({ "model": model, "prompt": "a simple red dot", "n": 1 }),
            )
            .unwrap_or_default();
            crate::handlers::media::handle_images_generations(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static("/v1/images/generations")),
                Bytes::from(payload),
            )
            .await
        }
        "systemone" => {
            let payload = serde_json::to_vec(&json!({
                "model": model,
                "state": "ping",
                "questions": { "ok": { "type": "boolean" } }
            }))
            .unwrap_or_default();
            crate::handlers::systemone::handle_systemone(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static("/v1/systemone")),
                Bytes::from(payload),
            )
            .await
        }
        "stt" => {
            // Minimal valid 44-byte silent WAV probe
            let wav = crate::handlers::media_adapters::pcm_to_wav(&[0u8; 320], 16_000, 1, 16);
            let mut form = Vec::new();
            form.extend_from_slice(
                b"--9rtest\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
            );
            form.extend_from_slice(model.as_bytes());
            form.extend_from_slice(b"\r\n--9rtest\r\nContent-Disposition: form-data; name=\"file\"; filename=\"ping.wav\"\r\nContent-Type: audio/wav\r\n\r\n");
            form.extend_from_slice(&wav);
            form.extend_from_slice(b"\r\n--9rtest--\r\n");
            let mut h = axum::http::HeaderMap::new();
            if let Ok(hv) =
                axum::http::HeaderValue::from_str("multipart/form-data; boundary=9rtest")
            {
                h.insert(axum::http::header::CONTENT_TYPE, hv);
            }
            crate::handlers::media::handle_audio_transcriptions(
                State(state.clone()),
                h,
                axum::extract::OriginalUri(axum::http::Uri::from_static(
                    "/v1/audio/transcriptions",
                )),
                Bytes::from(form),
            )
            .await
        }
        _ => {
            let req_body = json!({
                "model": model,
                "messages": [{ "role": "user", "content": "Reply with OK" }],
                "max_tokens": 16,
                "stream": false
            });
            crate::handlers::chat::handle_chat_body(
                &state,
                &headers,
                "/v1/chat/completions",
                None,
                req_body,
            )
            .await
        }
    };

    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let latency_ms = started.elapsed().as_millis() as u64;
    let body_bytes = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .map(|c| c.to_bytes())
        .unwrap_or_default();
    let parsed: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| {
        json!({ "raw": String::from_utf8_lossy(&body_bytes).chars().take(200).collect::<String>() })
    });
    let mut out = Map::new();
    out.insert("ok".into(), json!(ok));
    out.insert("valid".into(), json!(ok));
    out.insert("kind".into(), json!(kind));
    out.insert("model".into(), json!(model));
    out.insert("status".into(), json!(status));
    out.insert("latencyMs".into(), json!(latency_ms));
    if ok {
        out.insert("response".into(), parsed);
    } else {
        let msg = parsed
            .pointer("/error/message")
            .or_else(|| parsed.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Model test returned HTTP {status}"));
        out.insert("error".into(), json!(msg));
    }
    json_response(200, &Value::Object(out), &[])
}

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

use crate::db::ConnectionFilter;
use crate::error::json_response;
use crate::registry;
use crate::server::api::providers::to_provider_connection_response;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static KILO_FREE_CACHE: LazyLock<Mutex<Option<(Instant, Value)>>> =
    LazyLock::new(|| Mutex::new(None));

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

    let ping_one = |st: AppState, prov: String, model_id: String| async move {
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
            "model": model_id,
            "ok": ok,
            "status": status,
            "latencyMs": started.elapsed().as_millis() as u64,
        })
    };

    let mut results = Vec::with_capacity(models.len());
    let mut iter = models.into_iter();
    // First model runs sequentially as warmup (refreshes token if expired)
    if let Some(first) = iter.next() {
        results.push(ping_one(state.clone(), conn.provider.clone(), first).await);
    }
    // Remaining models execute concurrently
    let futs: Vec<_> = iter
        .map(|m| ping_one(state.clone(), conn.provider.clone(), m))
        .collect();
    results.extend(join_all(futs).await);

    let passed = results
        .iter()
        .filter(|r| r.get("ok") == Some(&Value::Bool(true)))
        .count();
    json_response(
        200,
        &json!({
            "connectionId": conn.id,
            "provider": conn.provider,
            "results": results,
            "summary": { "total": results.len(), "passed": passed, "failed": results.len().saturating_sub(passed) },
        }),
        &[],
    )
}

#[derive(Deserialize)]
pub struct ClientProvidersQuery {
    pub page: Option<usize>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<usize>,
    pub provider: Option<String>,
}

/// `GET /api/providers/client` — paginated, sanitized, usage-eligible provider connections.
pub async fn list_client_providers(
    State(state): State<AppState>,
    Query(q): Query<ClientProvidersQuery>,
) -> Response {
    let page = q.page.unwrap_or(1).max(1);
    let page_size = q.page_size.unwrap_or(50).clamp(1, 200);
    let conns = match state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: q.provider.filter(|s| !s.is_empty()),
            is_active: Some(true),
        })
        .await
    {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let total = conns.len();
    let start = (page - 1) * page_size;
    let items: Vec<Value> = conns
        .iter()
        .skip(start)
        .take(page_size)
        .map(to_provider_connection_response)
        .collect();
    json_response(
        200,
        &json!({
            "connections": items,
            "page": page,
            "pageSize": page_size,
            "total": total,
        }),
        &[],
    )
}

/// `GET /api/providers/kilo/free-models` — cached Kilo Gateway free models list.
pub async fn kilo_free_models(State(state): State<AppState>) -> Response {
    if let Ok(guard) = KILO_FREE_CACHE.lock() {
        if let Some((at, val)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(600) {
                return json_response(200, val, &[]);
            }
        }
    }
    let url = "https://api.kilo.ai/api/gateway/models";
    let mut models: Vec<Value> = Vec::new();
    if let Ok(client) = state.http.client_for(url, None) {
        if let Ok(Ok(resp)) =
            tokio::time::timeout(Duration::from_secs(10), client.get(url).send()).await
        {
            if resp.status().is_success() {
                if let Ok(v) = resp.json::<Value>().await {
                    if let Some(arr) = v.get("data").and_then(Value::as_array) {
                        for m in arr {
                            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                            if id.ends_with(":free")
                                || m.pointer("/pricing/prompt").and_then(Value::as_str) == Some("0")
                            {
                                models.push(m.clone());
                            }
                        }
                    }
                }
            }
        }
    }
    if models.is_empty() {
        for m in registry::models::models_for_provider(&registry::provider_alias("kilocode")) {
            models.push(json!({ "id": m.id, "name": m.name.as_deref().unwrap_or(&m.id) }));
        }
    }
    let payload = json!({ "models": models, "cachedAt": crate::db::now_iso() });
    if let Ok(mut guard) = KILO_FREE_CACHE.lock() {
        *guard = Some((Instant::now(), payload.clone()));
    }
    json_response(200, &payload, &[])
}

const SUGGESTED_ALLOWLIST: &[&str] = &[
    "openrouter-free",
    "opencode-free",
    "opencode-go",
    "mimo-free",
    "minimax-code",
    "airforce-free",
    "nous-free",
];

/// `GET /api/providers/suggested-models?catalog=...` — SSRF-safe allowlisted suggested model catalog.
pub async fn suggested_models(Query(q): Query<HashMap<String, String>>) -> Response {
    let catalog = q
        .get("catalog")
        .or_else(|| q.get("provider"))
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "openrouter-free".to_string());
    if !SUGGESTED_ALLOWLIST.contains(&catalog.as_str()) {
        return json_response(
            400,
            &json!({
                "error": format!("Unsupported catalog '{catalog}'"),
                "allowed": SUGGESTED_ALLOWLIST,
            }),
            &[],
        );
    }
    let prov = match catalog.as_str() {
        "openrouter-free" => "openrouter",
        "opencode-free" => "opencode",
        "nous-free" => "nous",
        "airforce-free" => "airforce",
        other => other,
    };
    let alias = registry::provider_alias(prov);
    let models: Vec<Value> = registry::models::models_for_provider(&alias)
        .iter()
        .filter(|m| {
            if catalog.ends_with("-free") {
                m.id.contains("free") || m.id.ends_with(":free") || prov == "mimo-free"
            } else {
                true
            }
        })
        .map(
            |m| json!({ "id": m.id, "name": m.name.as_deref().unwrap_or(&m.id), "provider": prov }),
        )
        .collect();
    json_response(200, &json!({ "catalog": catalog, "models": models }), &[])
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

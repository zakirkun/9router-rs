//! Media & auxiliary LLM endpoints:
//! `POST /v1/images/generations`, `POST /v1/audio/speech`, `POST /v1/audio/transcriptions`,
//! `POST /v1/responses/compact`, `GET /api/tags` (Ollama model list).

use crate::auth::api_key::extract_client_api_key;
use crate::error::error_response;
use crate::handlers::models::build_models_list;
use crate::registry;
use crate::routing::credentials::CredentialLookup;
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Resolve upstream base URL for OpenAI-compatible media subpaths (`/images/generations`,
/// `/audio/speech`, `/responses/compact`).
fn media_upstream_url(
    provider: &str,
    subpath: &str,
    creds: &crate::types::Credentials,
) -> Option<String> {
    if registry::is_openai_compatible(provider) {
        let base = creds
            .psd_str("baseUrl")
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/');
        return Some(format!("{base}{subpath}"));
    }
    let transport = registry::transport(provider)?;
    let raw = transport
        .base_url
        .as_deref()
        .or_else(|| transport.base_urls.first().map(String::as_str))?;
    let trimmed = raw
        .trim_end_matches('/')
        .trim_end_matches("/chat/completions")
        .trim_end_matches("/responses");
    Some(format!("{trimmed}{subpath}"))
}

async fn forward_json_media(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
    subpath: &str,
) -> Response {
    let Ok(mut body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.require_api_key() {
        let Some(key) = extract_client_api_key(headers, query) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let model_str = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if model_str.is_empty() {
        return error_response(400, "Missing model", &[]);
    }

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
        if let Ok(Some(denied)) = ctx.enforce(&state.db, &model_str).await {
            return denied;
        }
    }

    let info = match get_model_info(&state.db, &model_str).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(model));
    }

    let excluded = HashSet::new();
    let creds = match state
        .credentials
        .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
        .await
    {
        Ok(CredentialLookup::Found(c)) => *c,
        Ok(CredentialLookup::AllRateLimited {
            retry_after_human, ..
        }) => {
            return error_response(
                503,
                &format!("All accounts unavailable ({retry_after_human})"),
                &[],
            );
        }
        Ok(CredentialLookup::None) => {
            return error_response(
                404,
                &format!("No active credentials for provider: {provider}"),
                &[],
            );
        }
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };

    let Some(url) = media_upstream_url(&provider, subpath, &creds) else {
        return error_response(
            400,
            &format!("Provider {provider} does not support {subpath}"),
            &[],
        );
    };
    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body).unwrap_or_default());
    if let Some(tok) = creds.token() {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }

    match tokio::time::timeout(state.config.fetch_connect_timeout, req.send()).await {
        Ok(Ok(upstream)) => {
            let status =
                StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = status;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            resp
        }
        Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
        Err(_) => error_response(504, "Upstream request timed out", &[]),
    }
}

/// `POST /v1/images/generations`.
pub async fn handle_images_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    forward_json_media(
        &state,
        &headers,
        uri.query(),
        body_bytes,
        "/images/generations",
    )
    .await
}

/// `POST /v1/audio/speech`.
pub async fn handle_audio_speech(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    forward_json_media(&state, &headers, uri.query(), body_bytes, "/audio/speech").await
}

/// `POST /v1/responses/compact`.
pub async fn handle_responses_compact(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    forward_json_media(
        &state,
        &headers,
        uri.query(),
        body_bytes,
        "/responses/compact",
    )
    .await
}

/// `GET /api/tags` — Ollama-compatible local model listing derived from active `/v1/models`.
pub async fn handle_ollama_tags(State(state): State<AppState>) -> Response {
    let items = build_models_list(&state, &["llm"]).await;
    let now = crate::db::now_iso();
    let models: Vec<Value> = items
        .into_iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            Some(json!({
                "name": id,
                "model": id,
                "modified_at": now,
                "size": 0,
                "digest": "",
                "details": {
                    "format": "gguf",
                    "family": m.get("owned_by").and_then(Value::as_str).unwrap_or("9router"),
                    "parameter_size": "",
                    "quantization_level": ""
                }
            }))
        })
        .collect();
    crate::error::json_response(
        200,
        &json!({ "models": models }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

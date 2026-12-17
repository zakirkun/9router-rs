//! Video Generation API proxy (`POST /v1/videos/{generations,edits,extensions}`,
//! `GET /v1/videos/{id}` and `/api/v1/videos/*`)
//! (reference: `src/sse/handlers/videoGeneration.js`, `open-sse/handlers/videoCore.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, unavailable_response};
use crate::executor::{refresh_with_retry, DefaultExecutor};
use crate::registry;
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

const DEFAULT_VIDEO_PROVIDER: &str = "xai";

fn video_base_url(provider: &str) -> Option<String> {
    if let Some(entry) = registry::entry(provider) {
        if let Some(u) = entry
            .extra
            .get("media")
            .and_then(|m| m.get("videoConfig"))
            .or_else(|| entry.extra.get("videoConfig"))
            .and_then(|c| c.get("baseUrl"))
            .and_then(Value::as_str)
        {
            return Some(u.trim_end_matches('/').to_string());
        }
    }
    match provider {
        "xai" => Some("https://api.x.ai/v1/videos".to_string()),
        "openrouter" => Some("https://openrouter.ai/api/v1/videos".to_string()),
        "vertex" => Some("https://aiplatform.googleapis.com/v1/videos".to_string()),
        _ => None,
    }
}

/// Redact bearer tokens and raw secrets from upstream error strings before returning to clients.
pub fn sanitize_secrets(text: &str, creds: Option<&Credentials>) -> String {
    let mut out = text.to_string();
    if let Some(c) = creds {
        for sec in [c.access_token_str(), c.api_key_str()]
            .into_iter()
            .flatten()
        {
            if sec.len() >= 8 {
                out = out.replace(sec, "[redacted]");
            }
        }
        if let Some(rt) = c.refresh_token.as_ref().map(|s| s.expose()) {
            if rt.len() >= 8 {
                out = out.replace(rt, "[redacted]");
            }
        }
    }
    out
}

async fn check_api_key(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Option<Response> {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(key) = extract_client_api_key(headers, query) else {
            return Some(error_response(401, "Missing API key", &[]));
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return Some(error_response(401, "Invalid API key", &[]));
        }
    }
    None
}

async fn handle_video_create_action(
    state: AppState,
    headers: HeaderMap,
    uri: axum::http::Uri,
    body_bytes: Bytes,
    action: &'static str,
) -> Response {
    if let Some(err) = check_api_key(&state, &headers, uri.query()).await {
        return err;
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let parsed_json = if content_type.contains("application/json") {
        match serde_json::from_slice::<Value>(&body_bytes) {
            Ok(v) => Some(v),
            Err(_) => return error_response(400, "Invalid JSON body", &[]),
        }
    } else {
        None
    };

    let (provider, model_opt) = if let Some(ref v) = parsed_json {
        if let Some(m) = v
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let info = match get_model_info(&state.db, m).await {
                Ok(i) => i,
                Err(e) => return error_response(500, &e.to_string(), &[]),
            };
            let Some(p) = info.provider else {
                return error_response(400, "Combos are not supported for video generation", &[]);
            };
            if video_base_url(&p).is_none() {
                if !m.contains('/') {
                    (DEFAULT_VIDEO_PROVIDER.to_string(), Some(m.to_string()))
                } else {
                    return error_response(
                        400,
                        &format!("Provider '{p}' does not support video generation"),
                        &[],
                    );
                }
            } else {
                (p, Some(info.model))
            }
        } else {
            (DEFAULT_VIDEO_PROVIDER.to_string(), None)
        }
    } else {
        (DEFAULT_VIDEO_PROVIDER.to_string(), None)
    };

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, &headers, uri.query()).await {
        if let Ok(Some(denied)) = ctx.enforce_provider(&state.db, &provider).await {
            return denied;
        }
    }

    // Strip provider prefix in JSON body if present; leave multipart bytes untouched.
    let forward_bytes: Vec<u8> =
        if let (Some(mut v), Some(ref stripped)) = (parsed_json, &model_opt) {
            if v.get("model").and_then(Value::as_str) != Some(stripped.as_str()) {
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("model".into(), json!(stripped));
                }
                serde_json::to_vec(&v).unwrap_or_else(|_| body_bytes.to_vec())
            } else {
                body_bytes.to_vec()
            }
        } else {
            body_bytes.to_vec()
        };

    let Some(base_url) = video_base_url(&provider) else {
        return error_response(
            400,
            &format!("Provider '{provider}' does not support video generation"),
            &[],
        );
    };
    let target_url = format!("{base_url}/{action}");
    let idempotency_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let preferred_conn = headers
        .get("x-connection-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    let mut excluded = HashSet::new();
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;

    loop {
        let mut creds = if let Some(ref cid) = preferred_conn {
            if !excluded.contains(cid) {
                if let Ok(Some(row)) = state.db.get_provider_connection_by_id(cid).await {
                    Credentials::from_connection(&row)
                } else {
                    return error_response(404, "Pinned video connection not found", &[]);
                }
            } else {
                return error_response(
                    last_status.unwrap_or(503),
                    last_error
                        .as_deref()
                        .unwrap_or("Pinned connection unavailable"),
                    &[],
                );
            }
        } else {
            match state
                .credentials
                .get_provider_credentials(&state.db, &provider, &excluded, model_opt.as_deref())
                .await
            {
                Ok(CredentialLookup::Found(c)) => *c,
                Ok(CredentialLookup::AllRateLimited {
                    retry_after_ms,
                    retry_after_human,
                    last_error: db_err,
                    ..
                }) => {
                    let msg = last_error
                        .or(db_err)
                        .unwrap_or_else(|| "Unavailable".into());
                    return unavailable_response(
                        503,
                        &format!("[{provider}/video] {msg}"),
                        retry_after_ms,
                        &retry_after_human,
                        &[],
                    );
                }
                Ok(CredentialLookup::None) => {
                    if excluded.is_empty() {
                        return error_response(
                            400,
                            &format!("No credentials for provider: {provider}"),
                            &[],
                        );
                    }
                    return error_response(
                        last_status.unwrap_or(503),
                        last_error.as_deref().unwrap_or("All accounts unavailable"),
                        &[],
                    );
                }
                Err(e) => return error_response(500, &e.to_string(), &[]),
            }
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        let client = match state.http.client_for(&target_url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };

        let send_once = |tok: Option<String>| {
            let mut req = client
                .post(&target_url)
                .header("Accept", "application/json")
                .header("Content-Type", content_type.as_str())
                .body(forward_bytes.clone());
            if let Some(t) = tok {
                req = req.header("Authorization", format!("Bearer {t}"));
            }
            if let Some(ref ik) = idempotency_key {
                req = req.header("Idempotency-Key", ik.as_str());
            }
            req.send()
        };

        let mut upstream = match tokio::time::timeout(
            Duration::from_secs(120),
            send_once(creds.token().map(str::to_string)),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let clean = sanitize_secrets(&e.to_string(), Some(&creds));
                return error_response(502, &clean, &[]);
            }
            Err(_) => return error_response(504, "Video upstream request timed out", &[]),
        };

        // Single 401/403 OAuth refresh retry (safe because upstream rejected before creating job)
        let init_status = upstream.status().as_u16();
        if (init_status == 401 || init_status == 403) && creds.refresh_token.is_some() {
            let exec = DefaultExecutor::new(&provider);
            if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await {
                if let Some(at) = refreshed.access_token {
                    creds.access_token = Some(at);
                    if let Ok(Ok(retry)) = tokio::time::timeout(
                        Duration::from_secs(120),
                        send_once(creds.token().map(str::to_string)),
                    )
                    .await
                    {
                        upstream = retry;
                    }
                }
            }
        }

        let status = upstream.status().as_u16();
        if (200..300).contains(&status) {
            if !conn_id.is_empty() && conn_id != "noauth" {
                let _ = clear_account_error(&state.db, &creds, model_opt.as_deref()).await;
            }
            let ct = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            if !conn_id.is_empty() {
                if let Ok(hv) = HeaderValue::from_str(&conn_id) {
                    resp.headers_mut().insert("x-9router-connection-id", hv);
                }
            }
            return resp;
        }

        let err_text = sanitize_secrets(&upstream.text().await.unwrap_or_default(), Some(&creds));

        // Billable POST jobs rotate accounts ONLY on 401/403/429 (never on 5xx!)
        if matches!(status, 401 | 403 | 429) && preferred_conn.is_none() && !conn_id.is_empty() {
            let _ = mark_account_unavailable(
                &state.db,
                &conn_id,
                status,
                &err_text,
                Some(&provider),
                model_opt.as_deref(),
                None,
            )
            .await;
            excluded.insert(conn_id);
            last_status = Some(status);
            last_error = Some(err_text);
            continue;
        }
        return error_response(status, &err_text, &[]);
    }
}

/// `POST /v1/videos/generations`
pub async fn handle_video_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    handle_video_create_action(state, headers, uri, body_bytes, "generations").await
}

/// `POST /v1/videos/edits`
pub async fn handle_video_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    handle_video_create_action(state, headers, uri, body_bytes, "edits").await
}

/// `POST /v1/videos/extensions`
pub async fn handle_video_extensions(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    handle_video_create_action(state, headers, uri, body_bytes, "extensions").await
}

/// `GET /v1/videos/{id}` — poll async video job status using pinned `x-connection-id` or `?provider=`.
pub async fn handle_video_get(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    if let Some(err) = check_api_key(&state, &headers, uri.query()).await {
        return err;
    }

    let pinned_conn_id = headers
        .get("x-connection-id")
        .or_else(|| headers.get("x-9router-connection-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut provider = DEFAULT_VIDEO_PROVIDER.to_string();
    let mut explicit_creds: Option<Credentials> = None;

    if let Some(ref cid) = pinned_conn_id {
        if let Ok(Some(row)) = state.db.get_provider_connection_by_id(cid).await {
            if video_base_url(&row.provider).is_some() {
                provider = row.provider.clone();
            }
            explicit_creds = Some(Credentials::from_connection(&row));
        }
    } else if let Some(q) = uri.query() {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            if k == "provider" && video_base_url(&v).is_some() {
                provider = v.into_owned();
                break;
            }
        }
    }

    let creds = match explicit_creds {
        Some(c) => c,
        None => match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &HashSet::new(), None)
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            _ => {
                return error_response(
                    404,
                    &format!("No active credentials for video provider: {provider}"),
                    &[],
                );
            }
        },
    };

    let Some(base_url) = video_base_url(&provider) else {
        return error_response(
            400,
            &format!("Provider '{provider}' does not support video generation"),
            &[],
        );
    };
    let encoded_id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    let target_url = format!("{base_url}/{encoded_id}");
    let client = match state.http.client_for(&target_url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };
    let mut req = client.get(&target_url).header("Accept", "application/json");
    if let Some(tok) = creds.token() {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }

    match tokio::time::timeout(Duration::from_secs(60), req.send()).await {
        Ok(Ok(upstream)) => {
            let status = upstream.status().as_u16();
            let ct = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            resp
        }
        Ok(Err(e)) => error_response(502, &sanitize_secrets(&e.to_string(), Some(&creds)), &[]),
        Err(_) => error_response(504, "Video poll timed out", &[]),
    }
}

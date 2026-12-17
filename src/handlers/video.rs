//! Video Generation API proxy (`POST /v1/videos/{generations,edits,extensions}`,
//! `GET /v1/videos/{id}` and `/api/v1/videos/*`)
//! (reference: `src/sse/handlers/videoGeneration.js`, `open-sse/handlers/videoCore.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, unavailable_response};
use crate::executor::providers::{mint_vertex_sa_token, parse_vertex_sa_json};
use crate::executor::{
    check_and_refresh_token, persist_refreshed_credentials_to_db, refresh_with_retry,
    DefaultExecutor,
};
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
use base64::Engine;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

const DEFAULT_VIDEO_PROVIDER: &str = "xai";
const VERTEX_VIDEO_DEFAULT_LOCATION: &str = "us-central1";

static BEARER_REDACT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)Bearer\s+[A-Za-z0-9._~+/=-]{8,}").ok());
static VERTEX_MODEL_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]+$").ok());
static VERTEX_JOB_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]+$").ok());
static VERTEX_OPERATION_NAME_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^projects/[^/]+/locations/[^/]+/publishers/[^/]+/models/[^/]+/operations/[^/]+$")
        .ok()
});
static DATA_URL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)^data:([^;]+);base64,(.*)$").ok());

fn video_config(provider: &str) -> Option<Value> {
    let entry = registry::entry(provider)?;
    entry
        .extra
        .get("media")
        .and_then(|m| m.get("videoConfig"))
        .or_else(|| entry.extra.get("videoConfig"))
        .cloned()
}

fn video_base_url(provider: &str) -> Option<String> {
    if let Some(u) = video_config(provider)
        .as_ref()
        .and_then(|c| c.get("baseUrl"))
        .and_then(Value::as_str)
    {
        return Some(u.trim_end_matches('/').to_string());
    }
    match provider {
        "xai" => Some("https://api.x.ai/v1/videos".to_string()),
        "openrouter" => Some("https://openrouter.ai/api/v1/videos".to_string()),
        "vertex" => Some("https://aiplatform.googleapis.com".to_string()),
        _ => None,
    }
}

fn video_registry_headers(provider: &str) -> IndexMap<String, String> {
    let mut out = IndexMap::new();
    if let Some(hdrs) = video_config(provider)
        .as_ref()
        .and_then(|c| c.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in hdrs {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    } else if provider == "openrouter" {
        if let Some(t) = registry::transport("openrouter") {
            for (k, v) in &t.headers {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

/// Decode and validate a base64url Vertex Veo operation name (`vertex.js` L26-34).
pub fn decode_vertex_job_id(id: &str) -> Option<String> {
    if id.is_empty()
        || id.len() > 1024
        || !VERTEX_JOB_ID_RE.as_ref().is_some_and(|re| re.is_match(id))
    {
        return None;
    }
    let decoded_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(id)
        .ok()?;
    let decoded = String::from_utf8(decoded_bytes).ok()?;
    if base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(decoded.as_bytes()) != id {
        return None;
    }
    if VERTEX_OPERATION_NAME_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&decoded))
    {
        Some(decoded)
    } else {
        None
    }
}

/// Convert OpenAI-ish video request body to Vertex AI Veo `predictLongRunning` body (`vertex.js` L60-87).
pub fn to_vertex_video_body(body: &Value) -> Value {
    let mut instance = Map::new();
    if let Some(prompt) = body.get("prompt") {
        instance.insert("prompt".into(), prompt.clone());
    }
    let image = body.get("image").or_else(|| body.get("image_url"));
    match image {
        Some(v) if v.is_object() => {
            instance.insert("image".into(), v.clone());
        }
        Some(Value::String(s)) => {
            if let Some(caps) = DATA_URL_RE.as_ref().and_then(|re| re.captures(s)) {
                let mime = caps.get(1).map(|m| m.as_str()).unwrap_or("image/png");
                let b64 = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                instance.insert(
                    "image".into(),
                    json!({ "bytesBase64Encoded": b64, "mimeType": mime }),
                );
            } else {
                instance.insert("image".into(), json!({ "gcsUri": s }));
            }
        }
        _ => {}
    }
    if let Some(video) = body.get("video").filter(|v| v.is_object()) {
        instance.insert("video".into(), video.clone());
    }

    let mut parameters = Map::new();
    if let Some(n) = body.get("n").filter(|v| !v.is_null()) {
        if let Some(num) = n
            .as_i64()
            .or_else(|| n.as_str().and_then(|s| s.parse().ok()))
        {
            parameters.insert("sampleCount".into(), json!(num));
        }
    }
    if let Some(d) = body.get("duration").filter(|v| !v.is_null()) {
        if let Some(num) = d
            .as_f64()
            .or_else(|| d.as_str().and_then(|s| s.parse().ok()))
        {
            parameters.insert("durationSeconds".into(), json!(num));
        }
    }
    if let Some(ar) = body
        .get("aspect_ratio")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parameters.insert("aspectRatio".into(), json!(ar));
    }
    if let Some(res) = body
        .get("resolution")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parameters.insert("resolution".into(), json!(res));
    }
    if let Some(seed) = body.get("seed").filter(|v| !v.is_null()) {
        parameters.insert("seed".into(), seed.clone());
    }
    if let Some(np) = body
        .get("negative_prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parameters.insert("negativePrompt".into(), json!(np));
    }
    if let Some(su) = body
        .get("storage_uri")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parameters.insert("storageUri".into(), json!(su));
    }
    if let Some(ga) = body.get("generate_audio").filter(|v| !v.is_null()) {
        let enabled = ga.as_bool().unwrap_or(false);
        parameters.insert("generateAudio".into(), Value::Bool(enabled));
    }

    let mut out = Map::new();
    out.insert(
        "instances".into(),
        Value::Array(vec![Value::Object(instance)]),
    );
    if !parameters.is_empty() {
        out.insert("parameters".into(), Value::Object(parameters));
    }
    Value::Object(out)
}

/// Convert Vertex Veo operation response into the async-job shape (`vertex.js` L90-109).
pub fn from_vertex_operation(json_val: Value) -> Value {
    let Some(name) = json_val.get("name").and_then(Value::as_str) else {
        return json_val;
    };
    let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(name.as_bytes());
    if let Some(err) = json_val.get("error").filter(|v| !v.is_null()) {
        return json!({
            "id": id,
            "request_id": id,
            "status": "failed",
            "error": err,
        });
    }
    if json_val.get("done").and_then(Value::as_bool) != Some(true) {
        return json!({
            "id": id,
            "request_id": id,
            "status": "pending",
        });
    }
    let samples = json_val
        .pointer("/response/videos")
        .or_else(|| json_val.pointer("/response/generateVideoResponse/generatedSamples"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let videos: Vec<Value> = samples
        .into_iter()
        .map(|s| {
            let url = s
                .get("gcsUri")
                .or_else(|| s.pointer("/video/uri"))
                .or_else(|| s.get("uri"))
                .cloned()
                .unwrap_or(Value::Null);
            let b64_json = s
                .get("bytesBase64Encoded")
                .or_else(|| s.pointer("/video/bytesBase64Encoded"))
                .cloned()
                .unwrap_or(Value::Null);
            let mime_type = s
                .get("mimeType")
                .or_else(|| s.pointer("/video/mimeType"))
                .and_then(Value::as_str)
                .unwrap_or("video/mp4");
            json!({
                "url": url,
                "b64_json": b64_json,
                "mime_type": mime_type,
            })
        })
        .collect();
    let first = videos.first().cloned().unwrap_or(Value::Null);
    json!({
        "id": id,
        "request_id": id,
        "status": "completed",
        "video": first,
        "videos": videos,
    })
}

async fn resolve_vertex_video_auth(
    state: &AppState,
    creds: &Credentials,
) -> Result<(String, String, String), String> {
    let sa = parse_vertex_sa_json(creds.api_key_str());
    let project_id = sa
        .as_ref()
        .map(|s| s.project_id.clone())
        .or_else(|| creds.project_id.clone().filter(|s| !s.is_empty()))
        .or_else(|| creds.psd_str("projectId").filter(|s| !s.is_empty()).map(str::to_string))
        .ok_or_else(|| {
            "Vertex video requires a project_id — use Service Account JSON or set providerSpecificData.projectId".to_string()
        })?;
    let location = creds
        .psd_str("location")
        .filter(|s| !s.is_empty())
        .unwrap_or(VERTEX_VIDEO_DEFAULT_LOCATION)
        .to_string();
    let token = if let Some(ref sa_json) = sa {
        mint_vertex_sa_token(&state.http, sa_json)
            .await
            .and_then(|r| r.access_token)
            .map(|s| s.expose().to_string())
            .ok_or_else(|| {
                "Vertex video: failed to mint access token from service account JSON".to_string()
            })?
    } else if let Some(at) = creds.access_token_str() {
        at.to_string()
    } else {
        return Err(
            "Vertex video requires Service Account JSON or an OAuth access token (raw API keys are not supported)".to_string(),
        );
    };
    Ok((token, project_id, location))
}

/// Redact bearer tokens and raw secrets from upstream error strings before returning to clients.
pub fn sanitize_secrets(text: &str, creds: Option<&Credentials>) -> String {
    let mut out = text.to_string();
    if let Some(re) = BEARER_REDACT_RE.as_ref() {
        out = re.replace_all(&out, "Bearer [redacted]").into_owned();
    }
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

    let (provider, model_opt, raw_model_str) = if let Some(ref v) = parsed_json {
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
                    (
                        DEFAULT_VIDEO_PROVIDER.to_string(),
                        Some(m.to_string()),
                        Some(m.to_string()),
                    )
                } else {
                    return error_response(
                        400,
                        &format!("Provider '{p}' does not support video generation"),
                        &[],
                    );
                }
            } else {
                (p, Some(info.model), Some(m.to_string()))
            }
        } else {
            (DEFAULT_VIDEO_PROVIDER.to_string(), None, None)
        }
    } else {
        (DEFAULT_VIDEO_PROVIDER.to_string(), None, None)
    };

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, &headers, uri.query()).await {
        let check = if let (Some(raw_m), Some(m)) = (raw_model_str.as_deref(), model_opt.as_deref())
        {
            ctx.enforce_resolved(&state.db, raw_m, &provider, m).await
        } else {
            ctx.enforce_provider(&state.db, &provider).await
        };
        if let Ok(Some(denied)) = check {
            return denied;
        }
    }

    // Provider-specific upfront validation (`openrouter.js`, `vertex.js`)
    if provider == "openrouter" {
        if action != "generations" {
            return error_response(
                400,
                &format!("OpenRouter video supports 'generations' only (got '{action}')"),
                &[],
            );
        }
        if !content_type.contains("application/json") {
            return error_response(
                400,
                "OpenRouter video requires an application/json body",
                &[],
            );
        }
    } else if provider == "vertex" {
        if action != "generations" {
            return error_response(
                400,
                &format!("Vertex video supports 'generations' only (got '{action}')"),
                &[],
            );
        }
        if !content_type.contains("application/json") {
            return error_response(400, "Vertex video requires an application/json body", &[]);
        }
        let Some(ref v) = parsed_json else {
            return error_response(400, "Invalid JSON body", &[]);
        };
        let Some(ref vm) = model_opt else {
            return error_response(
                400,
                "Vertex video requires a model (e.g. vertex/veo-3.1-generate-preview)",
                &[],
            );
        };
        if !VERTEX_MODEL_ID_RE
            .as_ref()
            .is_some_and(|re| re.is_match(vm))
        {
            return error_response(400, "Invalid Vertex video model id", &[]);
        }
        if v.get("prompt").is_none() && v.get("image").is_none() && v.get("image_url").is_none() {
            return error_response(400, "Vertex video requires a prompt or an image", &[]);
        }
    }

    // Strip provider prefix in JSON body if present; leave multipart bytes untouched.
    let forward_bytes: Vec<u8> = if provider == "vertex" {
        let v = parsed_json.as_ref().cloned().unwrap_or_else(|| json!({}));
        serde_json::to_vec(&to_vertex_video_body(&v)).unwrap_or_else(|_| body_bytes.to_vec())
    } else if let (Some(mut v), Some(ref stripped)) = (parsed_json, &model_opt) {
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
    let registry_headers = video_registry_headers(&provider);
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
                    last_error_code,
                }) => {
                    let msg = last_error
                        .or(db_err)
                        .unwrap_or_else(|| "Unavailable".into());
                    let status = last_status.or(last_error_code).unwrap_or(503);
                    let label = model_opt.as_deref().unwrap_or("video");
                    return unavailable_response(
                        status,
                        &format!("[{provider}/{label}] {msg}"),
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
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;

        let (target_url, auth_token) = if provider == "vertex" {
            let (tok, project_id, location) = match resolve_vertex_video_auth(&state, &creds).await
            {
                Ok(v) => v,
                Err(msg) => return error_response(400, &msg, &[]),
            };
            let vm = model_opt.as_deref().unwrap_or("");
            (
                format!(
                    "{base_url}/v1/projects/{project_id}/locations/{location}/publishers/google/models/{vm}:predictLongRunning"
                ),
                Some(tok),
            )
        } else if provider == "openrouter" {
            // OpenRouter video creation POSTs to collection root (no `/generations` suffix)
            (base_url.clone(), creds.token().map(str::to_string))
        } else {
            (
                format!("{base_url}/{action}"),
                creds.token().map(str::to_string),
            )
        };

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
            for (k, v) in &registry_headers {
                req = req.header(k.as_str(), v.as_str());
            }
            if let Some(t) = tok {
                req = req.header("Authorization", format!("Bearer {t}"));
            }
            if let Some(ref ik) = idempotency_key {
                req = req.header("Idempotency-Key", ik.as_str());
            }
            req.send()
        };

        let mut upstream =
            match tokio::time::timeout(Duration::from_secs(120), send_once(auth_token)).await {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => {
                    let clean = sanitize_secrets(&e.to_string(), Some(&creds));
                    return error_response(502, &clean, &[]);
                }
                Err(_) => return error_response(504, "Video upstream request timed out", &[]),
            };

        // Single 401/403 OAuth refresh retry (safe because upstream rejected before creating job)
        let init_status = upstream.status().as_u16();
        if (init_status == 401 || init_status == 403)
            && (creds.refresh_token.is_some() || provider == "vertex")
        {
            let exec = DefaultExecutor::new(&provider);
            if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await {
                if refreshed.has_credential_update() {
                    if let Some(ref at) = refreshed.access_token {
                        creds.access_token = Some(at.clone());
                    }
                    if !conn_id.is_empty() {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn_id, &refreshed)
                                .await;
                    }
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
            let raw_bytes = upstream.bytes().await.unwrap_or_default();
            let out_bytes = if provider == "vertex" {
                serde_json::from_slice::<Value>(&raw_bytes)
                    .map(from_vertex_operation)
                    .and_then(|v| serde_json::to_vec(&v))
                    .map(Bytes::from)
                    .unwrap_or(raw_bytes)
            } else {
                raw_bytes
            };
            let mut resp = Response::new(Body::from(out_bytes));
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

        // Billable POST jobs rotate accounts ONLY when mark_account_unavailable signals fallback AND status is 401/403/429
        if matches!(status, 401 | 403 | 429) && preferred_conn.is_none() && !conn_id.is_empty() {
            let should_fb = mark_account_unavailable(
                &state.db,
                &conn_id,
                status,
                &err_text,
                Some(&provider),
                model_opt.as_deref(),
                None,
            )
            .await
            .map(|(fb, _)| fb)
            .unwrap_or(false);
            if should_fb {
                excluded.insert(conn_id);
                last_status = Some(status);
                last_error = Some(err_text);
                continue;
            }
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

    let mut creds = match explicit_creds {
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

    let conn_id = creds.connection_id.clone().unwrap_or_default();
    check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;

    let Some(base_url) = video_base_url(&provider) else {
        return error_response(
            400,
            &format!("Provider '{provider}' does not support video generation"),
            &[],
        );
    };
    let registry_headers = video_registry_headers(&provider);

    let (target_url, poll_body, auth_token): (String, Option<Vec<u8>>, Option<String>) =
        if provider == "vertex" {
            let Some(op_name) = decode_vertex_job_id(&id) else {
                return error_response(400, "Invalid Vertex video job id", &[]);
            };
            let (tok, _, _) = match resolve_vertex_video_auth(&state, &creds).await {
                Ok(v) => v,
                Err(msg) => return error_response(400, &msg, &[]),
            };
            let model_path = op_name
                .split_once("/operations/")
                .map(|(p, _)| p)
                .unwrap_or(&op_name);
            let url = format!("{base_url}/v1/{model_path}:fetchPredictOperation");
            let body = serde_json::to_vec(&json!({ "operationName": op_name })).unwrap_or_default();
            (url, Some(body), Some(tok))
        } else {
            let encoded_id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
            (
                format!("{base_url}/{encoded_id}"),
                None,
                creds.token().map(str::to_string),
            )
        };

    let client = match state.http.client_for(&target_url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };

    let send_poll = |tok: Option<String>| {
        let mut req = if let Some(ref b) = poll_body {
            client
                .post(&target_url)
                .header("Content-Type", "application/json")
                .body(b.clone())
        } else {
            client.get(&target_url)
        };
        req = req.header("Accept", "application/json");
        for (k, v) in &registry_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        if let Some(t) = tok {
            req = req.header("Authorization", format!("Bearer {t}"));
        }
        req.send()
    };

    let mut upstream =
        match tokio::time::timeout(Duration::from_secs(60), send_poll(auth_token)).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                return error_response(502, &sanitize_secrets(&e.to_string(), Some(&creds)), &[]);
            }
            Err(_) => return error_response(504, "Video poll timed out", &[]),
        };

    let init_status = upstream.status().as_u16();
    if (init_status == 401 || init_status == 403)
        && (creds.refresh_token.is_some() || provider == "vertex")
    {
        let exec = DefaultExecutor::new(&provider);
        if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await {
            if refreshed.has_credential_update() {
                if let Some(ref at) = refreshed.access_token {
                    creds.access_token = Some(at.clone());
                }
                if !conn_id.is_empty() {
                    let _ =
                        persist_refreshed_credentials_to_db(&state.db, &conn_id, &refreshed).await;
                }
                if let Ok(Ok(retry)) = tokio::time::timeout(
                    Duration::from_secs(60),
                    send_poll(creds.token().map(str::to_string)),
                )
                .await
                {
                    upstream = retry;
                }
            }
        }
    }

    let status = upstream.status().as_u16();
    let ct = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let raw_bytes = upstream.bytes().await.unwrap_or_default();
    if (200..300).contains(&status) {
        if !conn_id.is_empty() && conn_id != "noauth" {
            let _ = clear_account_error(&state.db, &creds, None).await;
        }
    } else if !conn_id.is_empty() && conn_id != "noauth" {
        let err_text = sanitize_secrets(&String::from_utf8_lossy(&raw_bytes), Some(&creds));
        let _ = mark_account_unavailable(
            &state.db,
            &conn_id,
            status,
            &err_text,
            Some(&provider),
            None,
            None,
        )
        .await;
    }
    let out_bytes = if provider == "vertex" && (200..300).contains(&status) {
        serde_json::from_slice::<Value>(&raw_bytes)
            .map(from_vertex_operation)
            .and_then(|v| serde_json::to_vec(&v))
            .map(Bytes::from)
            .unwrap_or(raw_bytes)
    } else {
        raw_bytes
    };
    let mut resp = Response::new(Body::from(out_bytes));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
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
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_secrets_redacts_bearer_and_creds() {
        let out = sanitize_secrets(
            "Upstream failed: Authorization Bearer sk-secret-12345678",
            None,
        );
        assert_eq!(out, "Upstream failed: Authorization Bearer [redacted]");
    }

    #[test]
    fn vertex_video_job_id_and_response_transform() {
        let op = "projects/my-proj/locations/us-central1/publishers/google/models/veo-3/operations/op-123";
        let pending = from_vertex_operation(json!({ "name": op, "done": false }));
        let id = pending["id"].as_str().unwrap();
        assert_eq!(pending["status"], json!("pending"));
        assert_eq!(decode_vertex_job_id(id).as_deref(), Some(op));
        assert!(decode_vertex_job_id("../../../etc/passwd").is_none());

        let done = from_vertex_operation(json!({
            "name": op,
            "done": true,
            "response": {
                "videos": [{ "gcsUri": "gs://bucket/v.mp4", "mimeType": "video/mp4" }]
            }
        }));
        assert_eq!(done["status"], json!("completed"));
        assert_eq!(done["video"]["url"], json!("gs://bucket/v.mp4"));

        let vbody = to_vertex_video_body(&json!({
            "prompt": "a cat",
            "duration": 5,
            "aspect_ratio": "16:9",
            "image": "data:image/png;base64,AAAA"
        }));
        assert_eq!(vbody["instances"][0]["prompt"], json!("a cat"));
        assert_eq!(
            vbody["instances"][0]["image"]["mimeType"],
            json!("image/png")
        );
        assert_eq!(vbody["parameters"]["durationSeconds"], json!(5.0));
        assert_eq!(vbody["parameters"]["aspectRatio"], json!("16:9"));
    }
}

//! Live 3-step request translation debugger, translator stage file load/save,
//! live console log ring buffer + SSE stream, and live upstream send endpoints
//! (reference: `src/app/api/translator/{translate,load,save,send,console-logs,console-logs/stream}/route.js`).

use crate::error::json_response;
use crate::executor::{get_target_format, DefaultExecutor, ExecuteRequest};
use crate::formats::{detect_format, Format};
use crate::registry;
use crate::routing::credentials::CredentialLookup;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::telemetry::TRANSLATOR_LOG_FILES;
use crate::translator::{translate_request, RequestCtx, TranslateRequestArgs};
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

/// `POST /api/translator/translate` — inspect step 1 (format detection), step 2 (to OpenAI pivot),
/// or step 3 (to target wire format + executor URL & redacted headers using active connection).
pub async fn translate_step(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let step = payload.get("step").and_then(Value::as_u64).unwrap_or(1);
    let Some(raw_body) = payload.get("body").cloned() else {
        return json_response(400, &json!({ "error": "Missing body" }), &[]);
    };
    // Unwrap nested `{ body: { ... } }` envelope if supplied by reference translator UI
    let body = if raw_body.get("messages").is_none()
        && raw_body.get("input").is_none()
        && raw_body.get("contents").is_none()
        && raw_body.get("body").is_some_and(Value::is_object)
    {
        raw_body.get("body").cloned().unwrap_or(raw_body)
    } else {
        raw_body
    };

    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| payload.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    let model_info = get_model_info(&state.db, &raw_model).await.ok();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(registry::resolve_provider_alias)
        .or_else(|| model_info.as_ref().and_then(|i| i.provider.clone()))
        .unwrap_or_else(|| "openai".to_string());
    let model = model_info
        .map(|i| i.model)
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| {
            raw_model
                .split_once('/')
                .map(|(_, m)| m.to_string())
                .unwrap_or(raw_model)
        });

    let source_format = payload
        .get("sourceFormat")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Format>().ok())
        .unwrap_or_else(|| detect_format(&body));
    let target_format = payload
        .get("targetFormat")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Format>().ok())
        .unwrap_or_else(|| get_target_format(&provider, None));
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let alias = registry::provider_alias(&provider);
    let strip_list = registry::models::get_model_strip(&alias, &model);

    state.live_events.push_console_log(
        "info",
        "translator",
        format!(
            "step {step}: {provider}/{model} ({} -> {})",
            source_format.as_str(),
            target_format.as_str()
        ),
        None,
    );

    match step {
        1 => json_response(
            200,
            &json!({
                "success": true,
                "step": 1,
                "provider": provider,
                "model": model,
                "sourceFormat": source_format.as_str(),
                "targetFormat": target_format.as_str(),
                "stream": stream,
                "result": body,
            }),
            &[],
        ),
        2 => {
            let ctx = RequestCtx::new(Some(&provider));
            let res = translate_request(
                body,
                TranslateRequestArgs {
                    source: source_format,
                    target: Format::OpenAi,
                    model: &model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            );
            match res {
                Ok(out) => json_response(
                    200,
                    &json!({
                        "success": true,
                        "step": 2,
                        "provider": provider,
                        "model": model,
                        "sourceFormat": source_format.as_str(),
                        "intermediateFormat": "openai",
                        "result": out.body,
                    }),
                    &[],
                ),
                Err(e) => json_response(
                    400,
                    &json!({ "success": false, "error": e.to_string() }),
                    &[],
                ),
            }
        }
        3 => {
            let active_creds = match state
                .credentials
                .get_provider_credentials(&state.db, &provider, &HashSet::new(), Some(&model))
                .await
            {
                Ok(CredentialLookup::Found(c)) => *c,
                _ => Credentials::default(),
            };
            let ctx = RequestCtx::new(Some(&provider));
            let res = translate_request(
                body,
                TranslateRequestArgs {
                    source: source_format,
                    target: target_format,
                    model: &model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            );
            match res {
                Ok(out) => {
                    let executor = DefaultExecutor::new(&provider);
                    let url = executor
                        .build_url(&model, stream, 0, &active_creds)
                        .unwrap_or_default();
                    let transformed = executor.transform_request(
                        &model,
                        out.body.clone(),
                        stream,
                        &active_creds,
                        &url,
                    );
                    let raw_headers =
                        executor.build_headers(&active_creds, stream, &model, &transformed, None);
                    let mut safe_headers = Map::new();
                    for (k, v) in raw_headers {
                        let lower = k.to_ascii_lowercase();
                        if lower.contains("authorization")
                            || lower.contains("api-key")
                            || lower.contains("token")
                            || lower.contains("cookie")
                        {
                            safe_headers.insert(k, json!("[REDACTED]"));
                        } else {
                            safe_headers.insert(k, json!(v));
                        }
                    }
                    json_response(
                        200,
                        &json!({
                            "success": true,
                            "step": 3,
                            "provider": provider,
                            "model": model,
                            "sourceFormat": source_format.as_str(),
                            "targetFormat": target_format.as_str(),
                            "url": url,
                            "headers": Value::Object(safe_headers),
                            "result": transformed,
                        }),
                        &[],
                    )
                }
                Err(e) => json_response(
                    400,
                    &json!({ "success": false, "error": e.to_string() }),
                    &[],
                ),
            }
        }
        _ => json_response(
            400,
            &json!({ "success": false, "error": "Invalid step; must be 1, 2, or 3" }),
            &[],
        ),
    }
}

/// `GET /api/translator/console-logs`
pub async fn get_console_logs(State(state): State<AppState>) -> Response {
    let logs = state.live_events.console_logs();
    json_response(200, &json!({ "logs": logs }), &[])
}

/// `DELETE /api/translator/console-logs`
pub async fn clear_console_logs(State(state): State<AppState>) -> Response {
    state.live_events.clear_console_logs();
    json_response(200, &json!({ "success": true }), &[])
}

/// `GET /api/translator/console-logs/stream` — live SSE console log stream.
pub async fn stream_console_logs(State(state): State<AppState>) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let hub = state.live_events.clone();
    let mut sub = hub.subscribe_console();

    tokio::spawn(async move {
        for entry in hub.console_logs() {
            if let Ok(line) = serde_json::to_string(&entry) {
                if tx
                    .send(Ok(Bytes::from(format!("data: {line}\n\n"))))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                res = sub.recv() => {
                    match res {
                        Ok(entry) => {
                            if let Ok(line) = serde_json::to_string(&entry) {
                                if tx.send(Ok(Bytes::from(format!("data: {line}\n\n")))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

#[derive(Deserialize)]
pub struct LoadFileQuery {
    pub file: Option<String>,
}

/// `GET /api/translator/load[?file=1_req_client.json]` — load allowlisted stage file(s) from `<dataDir>/logs/translator/`.
pub async fn load_stage_file(
    State(state): State<AppState>,
    Query(q): Query<LoadFileQuery>,
) -> Response {
    let dir = state.config.data_dir.join("logs").join("translator");
    if let Some(filename) = q.file.filter(|s| !s.is_empty()) {
        if !TRANSLATOR_LOG_FILES.contains(&filename.as_str()) {
            return json_response(
                400,
                &json!({ "error": "Disallowed translator log file" }),
                &[],
            );
        }
        let path = dir.join(&filename);
        match tokio::fs::read_to_string(&path).await {
            Ok(content) => json_response(
                200,
                &json!({ "success": true, "file": filename, "content": content }),
                &[],
            ),
            Err(_) => json_response(404, &json!({ "error": "File not found" }), &[]),
        }
    } else {
        let mut files = Map::new();
        for &name in TRANSLATOR_LOG_FILES {
            if let Ok(content) = tokio::fs::read_to_string(dir.join(name)).await {
                files.insert(name.to_string(), json!(content));
            }
        }
        json_response(
            200,
            &json!({ "success": true, "files": Value::Object(files) }),
            &[],
        )
    }
}

/// `POST /api/translator/save` — persist an allowlisted stage file under `<dataDir>/logs/translator/`.
pub async fn save_stage_file(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(file) = body.get("file").and_then(Value::as_str) else {
        return json_response(400, &json!({ "error": "file is required" }), &[]);
    };
    if !TRANSLATOR_LOG_FILES.contains(&file) {
        return json_response(
            400,
            &json!({ "error": "Disallowed translator log file" }),
            &[],
        );
    }
    let content = match body.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(other) => serde_json::to_string_pretty(other).unwrap_or_default(),
        None => String::new(),
    };
    let dir = state.config.data_dir.join("logs").join("translator");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return json_response(500, &json!({ "error": e.to_string() }), &[]);
    }
    match tokio::fs::write(dir.join(file), content).await {
        Ok(()) => json_response(200, &json!({ "success": true, "file": file }), &[]),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/translator/send` — send a translated test payload live to an active provider connection,
/// returning the raw upstream stream or JSON body.
pub async fn send_live(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let raw_provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    if raw_provider.is_empty() {
        return json_response(400, &json!({ "error": "provider is required" }), &[]);
    }
    let provider = registry::resolve_provider_alias(raw_provider);
    let body = payload.get("body").cloned().unwrap_or_else(|| json!({}));
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| body.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(true);

    let creds = match state
        .credentials
        .get_provider_credentials(&state.db, &provider, &HashSet::new(), Some(&model))
        .await
    {
        Ok(CredentialLookup::Found(c)) => *c,
        _ => {
            return json_response(
                404,
                &json!({ "error": format!("No active credentials for provider: {provider}") }),
                &[],
            );
        }
    };

    let executor = DefaultExecutor::new(&provider);
    match executor
        .execute(
            &state.http,
            &state.config,
            ExecuteRequest {
                model: &model,
                body,
                stream,
                credentials: &creds,
                provider_overrides: None,
            },
        )
        .await
    {
        Ok(exec_resp) => {
            let status = StatusCode::from_u16(exec_resp.response.status().as_u16())
                .unwrap_or(StatusCode::OK);
            let ct = exec_resp
                .response
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("text/event-stream"));
            let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
            tokio::spawn(async move {
                let mut s = exec_resp.response.bytes_stream();
                while let Some(Ok(chunk)) = s.next().await {
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
            });
            let mut resp = Response::new(Body::from_stream(ReceiverStream::new(rx)));
            *resp.status_mut() = status;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp
        }
        Err(e) => json_response(502, &json!({ "error": e.to_string() }), &[]),
    }
}

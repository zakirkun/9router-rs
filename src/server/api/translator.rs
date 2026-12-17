//! Live 3-step request translation debugger, translator stage file load/save,
//! live console log ring buffer + SSE stream, and live upstream send endpoints
//! (reference: `src/app/api/translator/{translate,load,save,send,console-logs,console-logs/stream}/route.js`).

use crate::db::{now_iso, Connection, ConnectionFilter};
use crate::error::json_response;
use crate::executor::{get_target_format, refresh_with_retry, DefaultExecutor, ExecuteRequest};
use crate::formats::{detect_format, Format};
use crate::registry;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::telemetry::{ConsoleLogEvent, TRANSLATOR_LOG_FILES};
use crate::translator::{translate_request, RequestCtx, TranslateRequestArgs};
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

async fn first_active_connection(state: &AppState, provider: &str) -> Option<Connection> {
    let conns = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some(provider.to_string()),
            is_active: Some(true),
        })
        .await
        .ok()?;
    conns.into_iter().find(|c| c.is_active)
}

/// `POST /api/translator/translate` — matches `src/app/api/translator/translate/route.js`.
pub async fn translate_step(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "Step and body required" }),
            &[],
        );
    };
    let step = payload.get("step").and_then(Value::as_u64);
    let body = payload.get("body").cloned();
    let (Some(step), Some(body)) = (step, body) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "Step and body required" }),
            &[],
        );
    };

    match step {
        1 => {
            let client_body = body.get("body").cloned().unwrap_or(body);
            let raw_model = client_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let info = match get_model_info(&state.db, raw_model).await {
                Ok(i) => i,
                Err(e) => {
                    return json_response(
                        500,
                        &json!({ "success": false, "error": e.to_string() }),
                        &[],
                    )
                }
            };
            let provider = info.provider.unwrap_or_default();
            let source_format = detect_format(&client_body);
            let target_format = get_target_format(&provider, None);
            json_response(
                200,
                &json!({
                    "success": true,
                    "result": {
                        "provider": provider,
                        "model": info.model,
                        "sourceFormat": source_format.as_str(),
                        "targetFormat": target_format.as_str(),
                    }
                }),
                &[],
            )
        }
        2 => {
            let client_body = body.get("body").cloned().unwrap_or(body);
            let raw_model = client_body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("");
            let info = match get_model_info(&state.db, raw_model).await {
                Ok(i) => i,
                Err(e) => {
                    return json_response(
                        500,
                        &json!({ "success": false, "error": e.to_string() }),
                        &[],
                    )
                }
            };
            let provider = info.provider.unwrap_or_default();
            let model = info.model;
            let source_format = detect_format(&client_body);
            let stream = client_body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let alias = registry::provider_alias(&provider);
            let strip_list = registry::models::get_model_strip(&alias, &model);
            let ctx = RequestCtx::new(if provider.is_empty() {
                None
            } else {
                Some(&provider)
            });
            match translate_request(
                client_body,
                TranslateRequestArgs {
                    source: source_format,
                    target: Format::OpenAi,
                    model: &model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            ) {
                Ok(mut out) => {
                    if let Some(obj) = out.body.as_object_mut() {
                        obj.remove("_toolNameMap");
                    }
                    json_response(
                        200,
                        &json!({
                            "success": true,
                            "result": { "body": out.body }
                        }),
                        &[],
                    )
                }
                Err(e) => json_response(
                    500,
                    &json!({ "success": false, "error": e.to_string() }),
                    &[],
                ),
            }
        }
        3 => {
            let openai_body = body.get("body").cloned().unwrap_or_else(|| body.clone());
            let provider = body
                .get("provider")
                .and_then(Value::as_str)
                .or_else(|| payload.get("provider").and_then(Value::as_str))
                .unwrap_or("");
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .or_else(|| payload.get("model").and_then(Value::as_str))
                .unwrap_or("");
            if provider.is_empty() || model.is_empty() {
                return json_response(
                    400,
                    &json!({ "success": false, "error": "provider and model required" }),
                    &[],
                );
            }
            let resolved_provider = registry::resolve_provider_alias(provider);
            let target_format = get_target_format(&resolved_provider, None);
            let stream = openai_body
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let alias = registry::provider_alias(&resolved_provider);
            let strip_list = registry::models::get_model_strip(&alias, model);
            let ctx = RequestCtx::new(Some(&resolved_provider));
            let mut translated = match translate_request(
                openai_body,
                TranslateRequestArgs {
                    source: Format::OpenAi,
                    target: target_format,
                    model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            ) {
                Ok(out) => out.body,
                Err(e) => {
                    return json_response(
                        500,
                        &json!({ "success": false, "error": e.to_string() }),
                        &[],
                    )
                }
            };
            if let Some(obj) = translated.as_object_mut() {
                obj.remove("_toolNameMap");
            }

            let Some(conn) = first_active_connection(&state, &resolved_provider).await else {
                return json_response(
                    400,
                    &json!({
                        "success": false,
                        "error": format!("No active connection for provider: {provider}")
                    }),
                    &[],
                );
            };
            let creds = Credentials::from_connection(&conn);
            let executor = DefaultExecutor::new(&resolved_provider);
            let url = executor
                .build_url(model, stream, 0, &creds)
                .unwrap_or_default();
            let final_body = executor.transform_request(model, translated, stream, &creds, &url);
            let raw_headers = executor.build_headers(&creds, stream, model, &final_body, None);
            let mut headers_obj = Map::new();
            for (k, v) in raw_headers {
                headers_obj.insert(k, json!(v));
            }
            json_response(
                200,
                &json!({
                    "success": true,
                    "result": {
                        "url": url,
                        "headers": Value::Object(headers_obj),
                        "body": final_body,
                    }
                }),
                &[],
            )
        }
        _ => json_response(
            400,
            &json!({ "success": false, "error": "Invalid step (1-3)" }),
            &[],
        ),
    }
}

/// `GET /api/translator/console-logs` — returns `{ success: true, logs: string[] }`.
pub async fn get_console_logs(State(state): State<AppState>) -> Response {
    let logs = state.live_events.console_logs();
    json_response(200, &json!({ "success": true, "logs": logs }), &[])
}

/// `DELETE /api/translator/console-logs` — clears buffer & broadcasts `{ type: "clear" }`.
pub async fn clear_console_logs(State(state): State<AppState>) -> Response {
    state.live_events.clear_console_logs();
    json_response(200, &json!({ "success": true }), &[])
}

/// `GET /api/translator/console-logs/stream` — matches `console-logs/stream/route.js`.
pub async fn stream_console_logs(State(state): State<AppState>) -> Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    let hub = state.live_events.clone();
    let shutdown = state.shutdown_notify.clone();
    let mut sub = hub.subscribe_console();

    tokio::spawn(async move {
        let buffered = hub.console_logs();
        if !buffered.is_empty() {
            let init_msg = json!({ "type": "init", "logs": buffered });
            if tx
                .send(Ok(Bytes::from(format!("data: {init_msg}\n\n"))))
                .await
                .is_err()
            {
                return;
            }
        }
        let mut keepalive = tokio::time::interval(Duration::from_secs(25));
        keepalive.tick().await;
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = shutdown.notified() => break,
                res = sub.recv() => {
                    match res {
                        Ok(ConsoleLogEvent::Line(line)) => {
                            let msg = json!({ "type": "line", "line": line });
                            if tx
                                .send(Ok(Bytes::from(format!("data: {msg}\n\n"))))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(ConsoleLogEvent::Clear) => {
                            let msg = json!({ "type": "clear" });
                            if tx
                                .send(Ok(Bytes::from(format!("data: {msg}\n\n"))))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
                _ = keepalive.tick() => {
                    if tx.send(Ok(Bytes::from(": ping\n\n"))).await.is_err() {
                        break;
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
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    resp
}

#[derive(Deserialize)]
pub struct LoadFileQuery {
    pub file: Option<String>,
}

/// `GET /api/translator/load?file=...` — matches `src/app/api/translator/load/route.js`.
pub async fn load_stage_file(
    State(state): State<AppState>,
    Query(q): Query<LoadFileQuery>,
) -> Response {
    let Some(filename) = q.file.filter(|s| !s.is_empty()) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "File parameter required" }),
            &[],
        );
    };
    if !TRANSLATOR_LOG_FILES.contains(&filename.as_str()) {
        return json_response(
            400,
            &json!({ "success": false, "error": "Invalid file name" }),
            &[],
        );
    }
    let dir = state.config.data_dir.join("logs").join("translator");
    let path = dir.join(&filename);
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => json_response(200, &json!({ "success": true, "content": content }), &[]),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json_response(
            404,
            &json!({ "success": false, "error": "File not found" }),
            &[],
        ),
        Err(e) => json_response(
            500,
            &json!({ "success": false, "error": e.to_string() }),
            &[],
        ),
    }
}

/// `POST /api/translator/save` — matches `src/app/api/translator/save/route.js`.
pub async fn save_stage_file(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "File and content required" }),
            &[],
        );
    };
    let file = body
        .get("file")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let content_val = body.get("content");
    let (Some(file), Some(content_val)) = (file, content_val) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "File and content required" }),
            &[],
        );
    };
    if !TRANSLATOR_LOG_FILES.contains(&file) {
        return json_response(
            400,
            &json!({ "success": false, "error": "Invalid file name" }),
            &[],
        );
    }
    let content = match content_val {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    };
    let dir = state.config.data_dir.join("logs").join("translator");
    if let Err(e) = tokio::fs::create_dir_all(&dir).await {
        return json_response(
            500,
            &json!({ "success": false, "error": e.to_string() }),
            &[],
        );
    }
    match tokio::fs::write(dir.join(file), content).await {
        Ok(()) => json_response(200, &json!({ "success": true }), &[]),
        Err(e) => json_response(
            500,
            &json!({ "success": false, "error": e.to_string() }),
            &[],
        ),
    }
}

/// `POST /api/translator/send` — matches `src/app/api/translator/send/route.js`.
pub async fn send_live(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "provider, model, and body required" }),
            &[],
        );
    };
    let raw_provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("");
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let body = payload.get("body").cloned();
    let Some(body) = body.filter(|_| !raw_provider.is_empty() && !model.is_empty()) else {
        return json_response(
            400,
            &json!({ "success": false, "error": "provider, model, and body required" }),
            &[],
        );
    };
    let provider = registry::resolve_provider_alias(raw_provider);
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(true);

    let Some(conn) = first_active_connection(&state, &provider).await else {
        return json_response(
            400,
            &json!({
                "success": false,
                "error": format!("No active connection for provider: {raw_provider}")
            }),
            &[],
        );
    };
    let mut creds = Credentials::from_connection(&conn);
    let executor = DefaultExecutor::new(&provider);

    let mut exec_resp = match executor
        .execute(
            &state.http,
            &state.config,
            ExecuteRequest {
                model,
                body: body.clone(),
                stream,
                credentials: &creds,
                provider_overrides: None,
            },
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                500,
                &json!({ "success": false, "error": e.to_string() }),
                &[],
            )
        }
    };

    // Auto-refresh token on 401/403 and retry once
    let st = exec_resp.response.status().as_u16();
    if st == 401 || st == 403 {
        if let Some(refreshed) = refresh_with_retry(&executor, &state.http, &mut creds, 2).await {
            let mut patch = Map::new();
            patch.insert("updatedAt".into(), json!(now_iso()));
            if let Some(at) = refreshed.access_token {
                creds.access_token = Some(at.clone());
                patch.insert("accessToken".into(), json!(at.expose()));
            }
            if let Some(rt) = refreshed.refresh_token {
                creds.refresh_token = Some(rt.clone());
                patch.insert("refreshToken".into(), json!(rt.expose()));
            }
            if let Some(ei) = refreshed.expires_in {
                let exp = (chrono::Utc::now() + chrono::Duration::seconds(ei))
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string();
                creds.expires_at = Some(exp.clone());
                patch.insert("expiresAt".into(), json!(exp));
                patch.insert("expiresIn".into(), json!(ei));
            }
            if let Some(ct) = refreshed.copilot_token {
                let mut psd = conn.provider_specific_data().clone();
                psd.insert("copilotToken".into(), json!(ct.expose()));
                if let Some(ce) = refreshed.copilot_token_expires_at {
                    psd.insert("copilotTokenExpiresAt".into(), json!(ce));
                }
                creds.copilot_token = Some(ct);
                patch.insert("providerSpecificData".into(), Value::Object(psd));
            }
            if patch.len() > 1 {
                let _ = state.db.update_provider_connection(&conn.id, patch).await;
            }
            if let Ok(retried) = executor
                .execute(
                    &state.http,
                    &state.config,
                    ExecuteRequest {
                        model,
                        body,
                        stream,
                        credentials: &creds,
                        provider_overrides: None,
                    },
                )
                .await
            {
                exec_resp = retried;
            }
        }
    }

    if !exec_resp.response.status().is_success() {
        let err_status = exec_resp.response.status().as_u16();
        let error_text = exec_resp.response.text().await.unwrap_or_default();
        return json_response(
            err_status,
            &json!({
                "success": false,
                "error": format!("Provider error: {err_status}"),
                "details": error_text,
            }),
            &[],
        );
    }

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
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp.headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    resp
}

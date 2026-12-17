//! Local-only stdio-to-SSE MCP child-process bridge:
//! `GET /api/mcp/{plugin}/sse` & `POST /api/mcp/{plugin}/message`
//! (reference: `src/app/api/mcp/[plugin]/sse/route.js`, `message/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

static MCP_STDIN_SESSIONS: LazyLock<Mutex<HashMap<String, mpsc::Sender<String>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

async fn resolve_plugin_command(state: &AppState, plugin: &str) -> Option<(String, Vec<String>)> {
    let reg = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "coworkMcpRegistry")
        .await
        .ok()
        .flatten()?;
    let servers = reg.get("servers").and_then(Value::as_array)?;
    let entry = servers.iter().find(|s| {
        s.get("id")
            .or_else(|| s.get("name"))
            .and_then(Value::as_str)
            == Some(plugin)
    })?;
    let cmd = entry
        .get("command")
        .and_then(Value::as_str)?
        .trim()
        .to_string();
    if cmd.is_empty() {
        return None;
    }
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Some((cmd, args))
}

/// `GET /api/mcp/{plugin}/sse` — open a local MCP SSE session backed by a stdio child process.
pub async fn mcp_sse(State(state): State<AppState>, Path(plugin): Path<String>) -> Response {
    let Some((cmd, args)) = resolve_plugin_command(&state, &plugin).await else {
        return json_response(
            404,
            &json!({ "error": format!("MCP plugin '{plugin}' is not configured in coworkMcpRegistry") }),
            &[],
        );
    };

    let mut child = match Command::new(&cmd)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return json_response(
                502,
                &json!({ "error": format!("Failed to spawn MCP plugin '{plugin}': {e}") }),
                &[],
            );
        }
    };

    let Some(mut stdin) = child.stdin.take() else {
        return json_response(500, &json!({ "error": "Failed to capture MCP stdin" }), &[]);
    };
    let Some(stdout) = child.stdout.take() else {
        return json_response(
            500,
            &json!({ "error": "Failed to capture MCP stdout" }),
            &[],
        );
    };

    let session_id = uuid::Uuid::new_v4().to_string();
    let (in_tx, mut in_rx) = mpsc::channel::<String>(32);
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);

    if let Ok(mut guard) = MCP_STDIN_SESSIONS.lock() {
        guard.insert(session_id.clone(), in_tx);
    }

    let endpoint_event =
        format!("event: endpoint\ndata: /api/mcp/{plugin}/message?sessionId={session_id}\n\n");
    let _ = sse_tx.send(Ok(Bytes::from(endpoint_event))).await;

    let sid_clone = session_id.clone();
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            tokio::select! {
                _ = sse_tx.closed() => break,
                maybe_in = in_rx.recv() => {
                    match maybe_in {
                        Some(msg) => {
                            let line = format!("{msg}\n");
                            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                maybe_out = lines.next_line() => {
                    match maybe_out {
                        Ok(Some(line)) => {
                            if !line.trim().is_empty() {
                                let frame = format!("event: message\ndata: {line}\n\n");
                                if sse_tx.send(Ok(Bytes::from(frame))).await.is_err() {
                                    break;
                                }
                            }
                        }
                        _ => break,
                    }
                }
            }
        }
        if let Ok(mut guard) = MCP_STDIN_SESSIONS.lock() {
            guard.remove(&sid_clone);
        }
        let _ = child.kill().await;
    });

    let mut resp = Response::new(Body::from_stream(ReceiverStream::new(sse_rx)));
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
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// `POST /api/mcp/{plugin}/message?sessionId=...` — deliver a JSON-RPC line to an active MCP session.
pub async fn mcp_message(
    Path(_plugin): Path<String>,
    Query(q): Query<HashMap<String, String>>,
    body_bytes: Bytes,
) -> Response {
    let Some(sid) = q.get("sessionId").filter(|s| !s.is_empty()) else {
        return json_response(
            400,
            &json!({ "error": "sessionId query param is required" }),
            &[],
        );
    };
    let sender = MCP_STDIN_SESSIONS
        .lock()
        .ok()
        .and_then(|g| g.get(sid).cloned());
    let Some(tx) = sender else {
        return json_response(404, &json!({ "error": "MCP session not found" }), &[]);
    };
    let msg = String::from_utf8_lossy(&body_bytes).trim().to_string();
    match tx.send(msg).await {
        Ok(()) => json_response(202, &json!({ "accepted": true }), &[]),
        Err(_) => json_response(410, &json!({ "error": "MCP session closed" }), &[]),
    }
}

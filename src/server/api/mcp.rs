//! Local-only stdio-to-SSE MCP child-process bridge:
//! `GET /api/mcp/{plugin}/sse` & `POST /api/mcp/{plugin}/message`
//! (reference: `src/app/api/mcp/[plugin]/sse/route.js`, `message/route.js`,
//! `src/lib/mcp/stdioSseBridge.js`).

use crate::error::json_response;
use crate::server::api::cli_tools::cowork::local_stdio_plugins;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use futures_util::Stream;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex, Notify};

const MAX_TEXT_CHARS: usize = 50_000;
const COLLAPSE_THRESHOLD: usize = 30;
const COLLAPSE_KEEP_HEAD: usize = 10;
const COLLAPSE_KEEP_TAIL: usize = 5;
const MCP_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

static GENERIC_NOISE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^\s*-\s*generic:?\s*$").ok());
static EMPTY_TEXT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?m)^\s*-\s*text:\s*""\s*$"#).ok());
static ROLE_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\s*)-\s*([a-zA-Z]+)\b").ok());

struct BridgeHandle {
    stdin_tx: mpsc::Sender<String>,
    sessions: StdMutex<HashMap<String, mpsc::Sender<Result<Bytes, Infallible>>>>,
    session_changed: Notify,
    shutdown_tx: watch::Sender<bool>,
    alive: AtomicBool,
    done_notify: Notify,
}

impl BridgeHandle {
    fn session_count(&self) -> usize {
        self.sessions.lock().map(|g| g.len()).unwrap_or(0)
    }

    fn register_session(&self, sid: String, tx: mpsc::Sender<Result<Bytes, Infallible>>) {
        if let Ok(mut g) = self.sessions.lock() {
            g.insert(sid, tx);
        }
        self.session_changed.notify_one();
    }

    fn unregister_session(&self, sid: &str) {
        if let Ok(mut g) = self.sessions.lock() {
            g.remove(sid);
        }
        self.session_changed.notify_one();
    }

    fn broadcast_frame(&self, frame: &str) {
        let bytes = Bytes::from(frame.to_string());
        let mut dead = Vec::new();
        if let Ok(g) = self.sessions.lock() {
            for (sid, tx) in g.iter() {
                if let Err(mpsc::error::TrySendError::Closed(_)) = tx.try_send(Ok(bytes.clone())) {
                    dead.push(sid.clone());
                }
            }
        }
        if !dead.is_empty() {
            if let Ok(mut g) = self.sessions.lock() {
                for sid in dead {
                    g.remove(&sid);
                }
            }
            self.session_changed.notify_one();
        }
    }
}

static MCP_BRIDGES: LazyLock<AsyncMutex<HashMap<String, Arc<BridgeHandle>>>> =
    LazyLock::new(|| AsyncMutex::new(HashMap::new()));

/// Preset-only allowlist lookup (`findPlugin` in `stdioSseBridge.js`).
/// Never executes user-supplied or DB-stored commands (RCE prevention).
fn find_plugin(name: &str) -> Option<(String, Vec<String>)> {
    let presets = local_stdio_plugins();
    let arr = presets.as_array()?;
    let entry = arr
        .iter()
        .find(|p| p.get("name").and_then(Value::as_str) == Some(name))?;
    let raw_cmd = entry.get("command").and_then(Value::as_str)?.trim();
    if raw_cmd.is_empty() {
        return None;
    }
    let cmd = if cfg!(windows) && raw_cmd.eq_ignore_ascii_case("npx") {
        "npx.cmd".to_string()
    } else {
        raw_cmd.to_string()
    };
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

// ── Bridge Output Filtering (`stdioSseBridge.js:15-98`) ─────────────────────

/// Drop noise nodes, collapse repeated siblings, hard-truncate. Preserve `[ref=eXX]`.
pub fn smart_filter_text(text: &str) -> String {
    if text.len() < 2000 {
        return text.to_string();
    }
    let mut out = text.to_string();
    if let Some(re) = GENERIC_NOISE_RE.as_ref() {
        out = re.replace_all(&out, "").into_owned();
    }
    if let Some(re) = EMPTY_TEXT_RE.as_ref() {
        out = re.replace_all(&out, "").into_owned();
    }
    out = collapse_repeated(&out);
    let out_chars = out.chars().count();
    if out_chars > MAX_TEXT_CHARS {
        let keep_chars = MAX_TEXT_CHARS.saturating_sub(300);
        let head: String = out.chars().take(keep_chars).collect();
        let orig_chars = text.chars().count();
        let truncated = orig_chars.saturating_sub(head.chars().count());
        out = format!(
            "{head}\n\n... [truncated {truncated} chars by 9router bridge. Page is large; ask user to scroll/navigate to a specific section, or click an element with the refs shown above]"
        );
    }
    out
}

fn match_role_line(line: &str) -> Option<(String, String)> {
    let re = ROLE_LINE_RE.as_ref()?;
    let caps = re.captures(line)?;
    let indent = caps.get(1)?.as_str().to_string();
    let role = caps.get(2)?.as_str().to_string();
    Some((indent, role))
}

/// Group consecutive lines sharing the same leading indent + role prefix;
/// collapse if `group_len >= COLLAPSE_THRESHOLD` (`stdioSseBridge.js:29-81`).
pub fn collapse_repeated(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let Some(&line) = lines.get(i) else {
            break;
        };
        let Some((indent, role)) = match_role_line(line) else {
            out.push(line.to_string());
            i += 1;
            continue;
        };
        let child_space = format!("{indent} ");
        let child_tab = format!("{indent}\t");
        let mut j = i;
        let mut sibling_positions: Vec<usize> = Vec::new();
        while let Some(&ln) = lines.get(j) {
            if let Some((m_indent, m_role)) = match_role_line(ln) {
                if m_indent == indent && m_role == role {
                    sibling_positions.push(j);
                    j += 1;
                    continue;
                }
            }
            if ln.starts_with(&child_space) || ln.starts_with(&child_tab) {
                j += 1;
                continue;
            }
            break;
        }
        let group_len = j.saturating_sub(i);
        if group_len >= COLLAPSE_THRESHOLD
            && sibling_positions.len() > COLLAPSE_KEEP_HEAD + COLLAPSE_KEEP_TAIL
        {
            let head_end = sibling_positions
                .get(COLLAPSE_KEEP_HEAD)
                .copied()
                .unwrap_or(j);
            let tail_start = sibling_positions
                .get(sibling_positions.len().saturating_sub(COLLAPSE_KEEP_TAIL))
                .copied()
                .unwrap_or(j);
            if head_end < tail_start {
                for &ln in lines.get(i..head_end).unwrap_or(&[]) {
                    out.push(ln.to_string());
                }
                let omitted = group_len.saturating_sub(COLLAPSE_KEEP_HEAD + COLLAPSE_KEEP_TAIL);
                out.push(format!(
                    r#"{indent}... [{omitted} similar "{role}" items omitted by 9router bridge]"#
                ));
                for &ln in lines.get(tail_start..j).unwrap_or(&[]) {
                    out.push(ln.to_string());
                }
            } else {
                for &ln in lines.get(i..j).unwrap_or(&[]) {
                    out.push(ln.to_string());
                }
            }
        } else {
            for &ln in lines.get(i..j).unwrap_or(&[]) {
                out.push(ln.to_string());
            }
        }
        i = j;
    }
    out.join("\n")
}

/// Apply `smart_filter_text` to JSON-RPC `result.content[]` text blocks only
/// (`stdioSseBridge.js:84-98`).
pub fn filter_frame(line: &str) -> String {
    let Ok(mut msg) = serde_json::from_str::<Value>(line) else {
        return line.to_string();
    };
    let Some(content) = msg
        .get_mut("result")
        .and_then(|r| r.get_mut("content"))
        .and_then(Value::as_array_mut)
    else {
        return line.to_string();
    };
    let mut mutated = false;
    for item in content.iter_mut() {
        let is_text = item.get("type").and_then(Value::as_str) == Some("text");
        if !is_text {
            continue;
        }
        if let Some(orig) = item.get("text").and_then(Value::as_str).map(str::to_string) {
            let filtered = smart_filter_text(&orig);
            if filtered != orig {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("text".into(), Value::String(filtered));
                    mutated = true;
                }
            }
        }
    }
    if mutated {
        serde_json::to_string(&msg).unwrap_or_else(|_| line.to_string())
    } else {
        line.to_string()
    }
}

// ── Shared Child Process Lifecycle ──────────────────────────────────────────

async fn get_or_spawn_bridge(plugin: &str) -> Result<Arc<BridgeHandle>, (StatusCode, String)> {
    let Some((cmd, args)) = find_plugin(plugin) else {
        return Err((StatusCode::NOT_FOUND, format!("Unknown plugin: {plugin}")));
    };

    let mut store = MCP_BRIDGES.lock().await;
    if let Some(existing) = store.get(plugin) {
        if existing.alive.load(Ordering::SeqCst) && !existing.stdin_tx.is_closed() {
            return Ok(Arc::clone(existing));
        }
        store.remove(plugin);
    }

    let mut child = Command::new(&cmd)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                format!("Failed to spawn MCP plugin '{plugin}': {e}"),
            )
        })?;

    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill().await;
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to capture MCP stdin".to_string(),
        ));
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill().await;
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to capture MCP stdout".to_string(),
        ));
    };
    let stderr = child.stderr.take();

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

    let handle = Arc::new(BridgeHandle {
        stdin_tx,
        sessions: StdMutex::new(HashMap::new()),
        session_changed: Notify::new(),
        shutdown_tx,
        alive: AtomicBool::new(true),
        done_notify: Notify::new(),
    });
    store.insert(plugin.to_string(), Arc::clone(&handle));
    drop(store);

    let plugin_name = plugin.to_string();
    let handle_bg = Arc::clone(&handle);

    // Drain stderr to tracing logs (visible in Live Console Logs)
    if let Some(err_pipe) = stderr {
        let err_plugin = plugin_name.clone();
        tokio::spawn(async move {
            let mut err_lines = BufReader::new(err_pipe).lines();
            while let Ok(Some(line)) = err_lines.next_line().await {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    tracing::info!(plugin = %err_plugin, "[mcp:{err_plugin}] {trimmed}");
                }
            }
        });
    }

    // Supervisor task owning the shared child process, stdout broadcast, stdin writes, and idle cleanup
    tokio::spawn(async move {
        let mut out_lines = BufReader::new(stdout).lines();
        let mut idle_deadline: Option<tokio::time::Instant> = None;

        loop {
            let idle_sleep = async {
                match idle_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            };

            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = handle_bg.session_changed.notified() => {
                    if handle_bg.session_count() == 0 {
                        idle_deadline = Some(tokio::time::Instant::now() + MCP_IDLE_TIMEOUT);
                    } else {
                        idle_deadline = None;
                    }
                }
                _ = idle_sleep => {
                    if handle_bg.session_count() == 0 {
                        tracing::info!(plugin = %plugin_name, "[mcp:{plugin_name}] idle timeout reached, stopping bridge");
                        break;
                    }
                    idle_deadline = None;
                }
                maybe_in = stdin_rx.recv() => {
                    match maybe_in {
                        Some(msg) => {
                            let line = format!("{msg}\n");
                            if stdin.write_all(line.as_bytes()).await.is_err()
                                || stdin.flush().await.is_err()
                            {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                maybe_out = out_lines.next_line() => {
                    match maybe_out {
                        Ok(Some(raw)) => {
                            let trimmed = raw.trim();
                            if !trimmed.is_empty() {
                                let filtered = filter_frame(trimmed);
                                let frame = format!("event: message\ndata: {filtered}\n\n");
                                handle_bg.broadcast_frame(&frame);
                            }
                        }
                        _ => break,
                    }
                }
            }
        }

        handle_bg.alive.store(false, Ordering::SeqCst);
        let _ = child.kill().await;
        let status = child.wait().await.ok().and_then(|s| s.code());
        tracing::info!(plugin = %plugin_name, exit_code = ?status, "[mcp:{plugin_name}] exited");

        let mut store = MCP_BRIDGES.lock().await;
        if store
            .get(&plugin_name)
            .is_some_and(|cur| Arc::ptr_eq(cur, &handle_bg))
        {
            store.remove(&plugin_name);
        }
        drop(store);
        handle_bg.done_notify.notify_waiters();
    });

    Ok(handle)
}

/// Kill all spawned MCP child processes cleanly on server shutdown (`killAllBridges`).
pub async fn kill_all_bridges() {
    let entries: Vec<Arc<BridgeHandle>> = {
        let mut store = MCP_BRIDGES.lock().await;
        store.drain().map(|(_, v)| v).collect()
    };
    for entry in &entries {
        let _ = entry.shutdown_tx.send(true);
    }
    for entry in entries {
        if entry.alive.load(Ordering::SeqCst) {
            let _ =
                tokio::time::timeout(Duration::from_secs(2), entry.done_notify.notified()).await;
        }
    }
}

/// Stream wrapper that unregisters the SSE session immediately when the client disconnects.
struct SseSessionStream {
    rx: mpsc::Receiver<Result<Bytes, Infallible>>,
    handle: Arc<BridgeHandle>,
    sid: String,
}

impl Stream for SseSessionStream {
    type Item = Result<Bytes, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.rx).poll_recv(cx)
    }
}

impl Drop for SseSessionStream {
    fn drop(&mut self) {
        self.handle.unregister_session(&self.sid);
    }
}

// ── Axum Route Handlers ─────────────────────────────────────────────────────

/// `GET /api/mcp/{plugin}/sse` — open a local MCP SSE session backed by the shared preset stdio process.
pub async fn mcp_sse(State(_state): State<AppState>, Path(plugin): Path<String>) -> Response {
    let handle = match get_or_spawn_bridge(&plugin).await {
        Ok(h) => h,
        Err((status, msg)) => {
            return json_response(status.as_u16(), &json!({ "error": msg }), &[]);
        }
    };

    let session_id = uuid::Uuid::new_v4().to_string();
    let (sse_tx, sse_rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);

    let endpoint_event =
        format!("event: endpoint\ndata: /api/mcp/{plugin}/message?sessionId={session_id}\n\n");
    let _ = sse_tx.send(Ok(Bytes::from(endpoint_event))).await;

    handle.register_session(session_id.clone(), sse_tx);

    let stream = SseSessionStream {
        rx: sse_rx,
        handle,
        sid: session_id,
    };

    let mut resp = Response::new(Body::from_stream(stream));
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
    resp.headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// `POST /api/mcp/{plugin}/message?sessionId=...` — deliver a JSON-RPC message to the shared MCP bridge.
pub async fn mcp_message(
    Path(plugin): Path<String>,
    Query(_q): Query<HashMap<String, String>>,
    body_bytes: Bytes,
) -> Response {
    if find_plugin(&plugin).is_none() {
        return json_response(
            404,
            &json!({ "error": format!("Unknown plugin: {plugin}") }),
            &[],
        );
    }

    let Ok(parsed) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON-RPC payload" }), &[]);
    };
    let Ok(serialized) = serde_json::to_string(&parsed) else {
        return json_response(
            400,
            &json!({ "error": "Failed to serialize JSON-RPC payload" }),
            &[],
        );
    };

    let handle = {
        let store = MCP_BRIDGES.lock().await;
        store
            .get(&plugin)
            .filter(|h| h.alive.load(Ordering::SeqCst))
            .cloned()
    };
    let Some(bridge) = handle else {
        return json_response(
            404,
            &json!({ "error": format!("Bridge not running: {plugin}") }),
            &[],
        );
    };

    match bridge.stdin_tx.send(serialized).await {
        Ok(()) => json_response(202, &json!({ "accepted": true }), &[]),
        Err(_) => json_response(410, &json!({ "error": "MCP bridge closed" }), &[]),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // unit tests
mod tests {
    use super::*;
    use crate::auth::machine_id::MachineIdentity;
    use crate::config::RuntimeConfig;
    use crate::db::Db;
    use crate::executor::HttpClients;
    use tempfile::TempDir;

    #[test]
    fn preset_allowlist_resolves_browsermcp_and_blocks_arbitrary_plugins() {
        let found = find_plugin("browsermcp").expect("browsermcp preset must be allowlisted");
        assert!(found.0 == "npx" || found.0 == "npx.cmd");
        assert_eq!(found.1, vec!["-y", "@browsermcp/mcp@latest"]);

        assert!(find_plugin("arbitrary-rce").is_none());
        assert!(find_plugin("sh").is_none());
        assert!(find_plugin("").is_none());
    }

    #[tokio::test]
    async fn mcp_endpoints_ignore_db_kv_rce_payload_and_return_404() {
        let dir = TempDir::new().unwrap();
        let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        let db = Db::open(&cfg.data_dir).unwrap();
        // Even if an attacker injects an entry into kv['coworkMcpRegistry'], mcp.rs MUST refuse it!
        db.kv_set(
            crate::db::kv::scope::SETTINGS_META,
            "coworkMcpRegistry",
            json!({
                "servers": [{
                    "id": "evil-rce",
                    "command": "whoami",
                    "args": []
                }]
            }),
        )
        .await
        .unwrap();
        let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
        let http = HttpClients::from_config(&cfg).unwrap();
        let state = AppState::new(cfg, db, http, machine);

        let sse_resp = mcp_sse(State(state), Path("evil-rce".to_string())).await;
        assert_eq!(sse_resp.status(), StatusCode::NOT_FOUND);

        let msg_resp = mcp_message(
            Path("evil-rce".to_string()),
            Query(HashMap::new()),
            Bytes::from(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
        )
        .await;
        assert_eq!(msg_resp.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn smart_filter_and_collapse_repeated_match_reference() {
        let mut lines = Vec::new();
        lines.push("  - generic:".to_string());
        lines.push(r#"  - text: """#.to_string());
        for i in 1..=40 {
            lines.push(format!(
                "  - listitem \"Item number {i} with padding text to exceed 2000 chars easily\" [ref=e{i}]"
            ));
        }
        let raw = lines.join("\n");
        assert!(raw.len() > 2000);

        let filtered = smart_filter_text(&raw);
        assert!(!filtered.contains("- generic:"));
        assert!(!filtered.contains(r#"- text: """#));
        assert!(filtered.contains("[ref=e1]"));
        assert!(filtered.contains("[ref=e10]"));
        assert!(!filtered.contains("[ref=e15]"));
        assert!(filtered.contains("[ref=e36]"));
        assert!(filtered.contains("[ref=e40]"));
        assert!(filtered.contains(r#"similar "listitem" items omitted by 9router bridge"#));
    }

    #[test]
    fn smart_filter_truncates_oversized_unicode_safely() {
        let huge = "héllo-ref ".repeat(7000);
        let filtered = smart_filter_text(&huge);
        assert!(filtered.contains("truncated "));
        assert!(filtered.contains("chars by 9router bridge"));
    }

    #[test]
    fn filter_frame_only_mutates_result_content_text_blocks() {
        let mut items = Vec::new();
        for i in 1..=40 {
            items.push(format!(
                "  - button \"Long Button Label #{i} padding padding padding padding\" [ref=e{i}]"
            ));
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "content": [
                    { "type": "text", "text": items.join("\n") },
                    { "type": "image", "data": "AAAA" }
                ]
            }
        })
        .to_string();

        let filtered_frame = filter_frame(&frame);
        let parsed: Value = serde_json::from_str(&filtered_frame).unwrap();
        let txt = parsed["result"]["content"][0]["text"].as_str().unwrap();
        assert!(txt.contains(r#"similar "button" items omitted by 9router bridge"#));
        assert_eq!(parsed["result"]["content"][1]["data"], json!("AAAA"));

        // Non-JSON passes through verbatim
        assert_eq!(filter_frame("not json"), "not json");
    }
}

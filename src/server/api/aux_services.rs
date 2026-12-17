//! Auxiliary process managers & integration routes:
//! - Tunnel & Tailscale Manager (`/api/tunnel/*`)
//! - Headroom Proxy Manager (`/api/headroom/*`)
//! - PXPIPE Manager (`/api/pxpipe/*`)
//! - Web-Login & Version Update (`/api/providers/web-login`, `/api/version/update`)
//!
//! Reference: `src/app/api/{tunnel,headroom,pxpipe}/**/route.js`,
//! `src/app/api/providers/web-login/route.js`, `src/app/api/version/update/route.js`,
//! `src/lib/{tunnel,headroom,pxpipe}/**`, `open-sse/services/webLoginConfig.js`.

use crate::error::json_response;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command};

const DEFAULT_HEADROOM_URL: &str = "http://localhost:8787";
const HEADROOM_COMPRESSION_EXTRAS: &[&str] = &["code", "ml"];
const WEB_LOGIN_PROVIDERS: &[&str] = &[
    "grok-web",
    "chatgpt-web",
    "gemini-web",
    "muse-web",
    "deepseek-web",
    "uc-web",
];

struct TunnelRuntime {
    enabled: bool,
    tunnel_url: String,
    short_id: String,
    tailscale_url: String,
    child: Option<Child>,
}

struct HeadroomRuntime {
    running: bool,
    port: u16,
    pid: Option<u32>,
    child: Option<Child>,
}

struct PxpipeRuntime {
    installing: bool,
    loaded_at: Option<i64>,
}

static TUNNEL_STATE: LazyLock<Mutex<TunnelRuntime>> = LazyLock::new(|| {
    Mutex::new(TunnelRuntime {
        enabled: false,
        tunnel_url: String::new(),
        short_id: String::new(),
        tailscale_url: String::new(),
        child: None,
    })
});

static HEADROOM_STATE: LazyLock<Mutex<HeadroomRuntime>> = LazyLock::new(|| {
    Mutex::new(HeadroomRuntime {
        running: false,
        port: 8787,
        pid: None,
        child: None,
    })
});

static PXPIPE_STATE: LazyLock<Mutex<PxpipeRuntime>> = LazyLock::new(|| {
    Mutex::new(PxpipeRuntime {
        installing: false,
        loaded_at: None,
    })
});

fn read_tail_lines(path: &FsPath, max_lines: usize) -> String {
    let Ok(content) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

fn new_std_cmd(prog: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(prog);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

fn which_binary(name: &str) -> Option<String> {
    let cmd = if cfg!(windows) { "where" } else { "which" };
    let out = new_std_cmd(cmd)
        .arg(name)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_windows_store_python_stub(cand: &str) -> bool {
    #[cfg(windows)]
    {
        if let Some(resolved) = which_binary(cand) {
            if resolved
                .to_ascii_lowercase()
                .contains("\\microsoft\\windowsapps\\")
            {
                return true;
            }
        }
    }
    let _ = cand;
    false
}

fn find_python_310(check_headroom_pkg: bool) -> Option<String> {
    let candidates = [
        "python3.13",
        "python3.12",
        "python3.11",
        "python3.10",
        "python3",
        "python",
    ];
    let mut fallback: Option<String> = None;
    for cand in candidates {
        if is_windows_store_python_stub(cand) {
            continue;
        }
        let Ok(out) = new_std_cmd(cand)
            .arg("--version")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
        else {
            continue;
        };
        if !out.status.success() {
            continue;
        }
        let ver = format!(
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let Some((maj, min)) = parse_python_version(&ver) else {
            continue;
        };
        if !(maj > 3 || (maj == 3 && min >= 10)) {
            continue;
        }
        if !check_headroom_pkg {
            return Some(cand.to_string());
        }
        if fallback.is_none() {
            fallback = Some(cand.to_string());
        }
        if new_std_cmd(cand)
            .args([
                "-c",
                "import importlib.metadata; importlib.metadata.version('headroom-ai')",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
        {
            return Some(cand.to_string());
        }
    }
    fallback
}

fn parse_python_version(text: &str) -> Option<(u32, u32)> {
    let re = regex::Regex::new(r"(\d+)\.(\d+)").ok()?;
    let caps = re.captures(text)?;
    let maj = caps.get(1)?.as_str().parse().ok()?;
    let min = caps.get(2)?.as_str().parse().ok()?;
    Some((maj, min))
}

fn is_loopback_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(
        parsed.host_str(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]" | "0.0.0.0")
    )
}

fn detect_headroom_extras(python: Option<&str>) -> (bool, Option<String>, bool, bool) {
    let owned_py;
    let py = match python {
        Some(p) => p,
        None => match find_python_310(true) {
            Some(p) => {
                owned_py = p;
                &owned_py
            }
            None => return (false, None, false, false),
        },
    };
    let Ok(out) = new_std_cmd(py)
        .args([
            "-m",
            "pip",
            "list",
            "--format=json",
            "--disable-pip-version-check",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return (false, None, false, false);
    };
    if !out.status.success() {
        return (false, None, false, false);
    }
    let Ok(pkgs) = serde_json::from_slice::<Vec<Value>>(&out.stdout) else {
        return (false, None, false, false);
    };
    let mut names: HashSet<String> = HashSet::new();
    let mut version: Option<String> = None;
    for p in &pkgs {
        if let Some(name) = p.get("name").and_then(Value::as_str) {
            let lower = name.to_ascii_lowercase();
            if lower == "headroom-ai" {
                version = p.get("version").and_then(Value::as_str).map(str::to_string);
            }
            names.insert(lower);
        }
    }
    if !names.contains("headroom-ai") {
        return (false, None, false, false);
    }
    let has_code = names.contains("tree-sitter") || names.contains("tree-sitter-language-pack");
    let has_ml = names.contains("torch") || names.contains("huggingface-hub");
    (true, version, has_code, has_ml)
}

fn read_tunnel_state_file(data_dir: &FsPath) -> (String, String) {
    let path = data_dir.join("tunnel").join("state.json");
    let Ok(raw) = std::fs::read_to_string(path) else {
        return (String::new(), String::new());
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return (String::new(), String::new());
    };
    let short_id = v
        .get("shortId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tunnel_url = v
        .get("tunnelUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    (short_id, tunnel_url)
}

// ── Tunnel & Tailscale ───────────────────────────────────────────────────────

/// `GET /api/tunnel/status` (reference: `src/app/api/tunnel/status/route.js`).
pub async fn tunnel_status(State(state): State<AppState>) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let settings_tunnel_enabled = settings.get("tunnelEnabled") == Some(&Value::Bool(true));
    let settings_tailscale_enabled = settings.get("tailscaleEnabled") == Some(&Value::Bool(true));
    let settings_tailscale_url = settings
        .get("tailscaleUrl")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let (file_short_id, file_tunnel_url) = read_tunnel_state_file(&state.config.data_dir);
    let (mem_running, mem_url, mem_short_id, mem_ts_url) = TUNNEL_STATE
        .lock()
        .ok()
        .map(|g| {
            (
                g.enabled,
                g.tunnel_url.clone(),
                g.short_id.clone(),
                g.tailscale_url.clone(),
            )
        })
        .unwrap_or((false, String::new(), String::new(), String::new()));

    let short_id = if !mem_short_id.is_empty() {
        mem_short_id
    } else {
        file_short_id
    };
    let tunnel_url = if !mem_url.is_empty() {
        mem_url
    } else {
        file_tunnel_url
    };
    let public_url = if !short_id.is_empty() {
        format!("https://r{short_id}.abc-tunnel.us")
    } else {
        String::new()
    };
    let running = settings_tunnel_enabled && mem_running;

    let ts_url = if !mem_ts_url.is_empty() {
        mem_ts_url
    } else {
        settings_tailscale_url
    };
    let ts_running = settings_tailscale_enabled && !ts_url.is_empty();

    json_response(
        200,
        &json!({
            "tunnel": {
                "enabled": settings_tunnel_enabled && running,
                "settingsEnabled": settings_tunnel_enabled,
                "tunnelUrl": tunnel_url,
                "shortId": short_id,
                "publicUrl": public_url,
                "running": running,
            },
            "tailscale": {
                "enabled": settings_tailscale_enabled && ts_running,
                "settingsEnabled": settings_tailscale_enabled,
                "tunnelUrl": ts_url,
                "running": ts_running,
                "loggedIn": ts_running,
            },
            "download": {
                "downloading": false,
                "progress": 0,
                "error": Value::Null,
            }
        }),
        &[],
    )
}

/// `POST /api/tunnel/enable` (reference: `src/app/api/tunnel/enable/route.js`).
pub async fn tunnel_enable(State(state): State<AppState>) -> Response {
    let target = format!("http://127.0.0.1:{}", state.config.port);
    match Command::new("cloudflared")
        .args(["tunnel", "--url", &target])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => {
            let short_id = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
            let public_url = format!("https://r{short_id}.abc-tunnel.us");
            if let Ok(mut g) = TUNNEL_STATE.lock() {
                g.enabled = true;
                g.short_id = short_id.clone();
                g.tunnel_url = target.clone();
                g.child = Some(child);
            }
            let mut patch = Map::new();
            patch.insert("tunnelEnabled".into(), json!(true));
            patch.insert("tunnelUrl".into(), json!(target));
            let _ = state.db.update_settings(patch).await;
            json_response(
                200,
                &json!({
                    "success": true,
                    "tunnelUrl": target,
                    "shortId": short_id,
                    "publicUrl": public_url,
                }),
                &[],
            )
        }
        Err(e) => json_response(
            500,
            &json!({ "error": format!("cloudflared binary unavailable: {e}") }),
            &[],
        ),
    }
}

/// `POST /api/tunnel/disable` (reference: `src/app/api/tunnel/disable/route.js`).
pub async fn tunnel_disable(State(state): State<AppState>) -> Response {
    let child = TUNNEL_STATE.lock().ok().and_then(|mut g| {
        g.enabled = false;
        g.tunnel_url.clear();
        g.child.take()
    });
    if let Some(mut c) = child {
        let _ = c.kill().await;
    }
    let mut patch = Map::new();
    patch.insert("tunnelEnabled".into(), json!(false));
    patch.insert("tunnelUrl".into(), json!(""));
    let _ = state.db.update_settings(patch).await;
    json_response(200, &json!({ "success": true }), &[])
}

/// `GET /api/tunnel/tailscale-check` (reference: `src/app/api/tunnel/tailscale-check/route.js`).
pub async fn tailscale_check() -> Response {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };

    let (installed, brew_available, daemon_running, logged_in) =
        tokio::task::spawn_blocking(move || {
            let installed = which_binary("tailscale").is_some();
            let brew_available = platform == "darwin" && which_binary("brew").is_some();
            let mut daemon_running = false;
            let mut logged_in = false;
            if installed {
                if let Ok(out) = std::process::Command::new("tailscale")
                    .args(["status", "--json"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .output()
                {
                    if out.status.success() {
                        daemon_running = true;
                        if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                            let backend_state =
                                v.get("BackendState").and_then(Value::as_str).unwrap_or("");
                            logged_in = backend_state == "Running";
                        }
                    }
                }
            }
            (installed, brew_available, daemon_running, logged_in)
        })
        .await
        .unwrap_or((false, false, false, false));

    json_response(
        200,
        &json!({
            "installed": installed,
            "loggedIn": logged_in,
            "platform": platform,
            "brewAvailable": brew_available,
            "daemonRunning": daemon_running,
            "customDaemonRunning": false,
            "systemDaemonRunning": daemon_running,
            "hasCachedPassword": false,
        }),
        &[],
    )
}

/// `POST /api/tunnel/tailscale-enable` (reference: `src/app/api/tunnel/tailscale-enable/route.js`).
pub async fn tailscale_enable(State(state): State<AppState>) -> Response {
    let port = state.config.port.to_string();
    match Command::new("tailscale")
        .args(["funnel", "--bg", &port])
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let url = stdout
                .split_whitespace()
                .find(|tok| tok.starts_with("https://"))
                .unwrap_or(&stdout)
                .to_string();
            if let Ok(mut g) = TUNNEL_STATE.lock() {
                g.tailscale_url = url.clone();
            }
            let mut patch = Map::new();
            patch.insert("tailscaleEnabled".into(), json!(true));
            patch.insert("tailscaleUrl".into(), json!(url));
            let _ = state.db.update_settings(patch).await;
            json_response(200, &json!({ "success": true, "tunnelUrl": url }), &[])
        }
        Ok(out) => json_response(
            500,
            &json!({ "error": String::from_utf8_lossy(&out.stderr).trim() }),
            &[],
        ),
        Err(e) => json_response(
            500,
            &json!({ "error": format!("tailscale CLI unavailable: {e}") }),
            &[],
        ),
    }
}

/// `POST /api/tunnel/tailscale-disable` (reference: `src/app/api/tunnel/tailscale-disable/route.js`).
pub async fn tailscale_disable(State(state): State<AppState>) -> Response {
    let _ = Command::new("tailscale")
        .args(["funnel", "reset"])
        .status()
        .await;
    if let Ok(mut g) = TUNNEL_STATE.lock() {
        g.tailscale_url.clear();
    }
    let mut patch = Map::new();
    patch.insert("tailscaleEnabled".into(), json!(false));
    patch.insert("tailscaleUrl".into(), json!(""));
    let _ = state.db.update_settings(patch).await;
    json_response(200, &json!({ "success": true }), &[])
}

/// `POST /api/tunnel/tailscale-install` (reference: `src/app/api/tunnel/tailscale-install/route.js`).
pub async fn tailscale_install(body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let is_windows = cfg!(windows);
    let is_brew = cfg!(target_os = "macos") && which_binary("brew").is_some();
    let needs_password = !is_windows && !is_brew;
    let sudo_password = body
        .get("sudoPassword")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if needs_password && sudo_password.is_empty() {
        return json_response(400, &json!({ "error": "Sudo password is required" }), &[]);
    }

    let payload = format!(
        "event: error\ndata: {}\n\n",
        json!({
            "error": "Install Tailscale via https://tailscale.com/download and re-run check."
        })
    );
    let mut resp = Response::new(Body::from(payload));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

// ── Headroom Proxy Manager ───────────────────────────────────────────────────

fn headroom_dir(state: &AppState) -> PathBuf {
    state.config.data_dir.join("headroom")
}

/// `GET /api/headroom/status` (reference: `src/app/api/headroom/status/route.js`).
pub async fn headroom_status(State(state): State<AppState>) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let url = settings
        .get("headroomUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| std::env::var("HEADROOM_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| DEFAULT_HEADROOM_URL.to_string());

    let local_url = is_loopback_url(&url);
    let health_url = format!("{}/health", url.trim_end_matches('/'));
    let running = match state.http.client_for(&health_url, None) {
        Ok(client) => {
            tokio::time::timeout(Duration::from_millis(1500), client.get(&health_url).send())
                .await
                .ok()
                .and_then(Result::ok)
                .is_some_and(|r| r.status().is_success())
        }
        Err(_) => false,
    };

    let (bin_path, python, version, has_code, has_ml) = tokio::time::timeout(
        Duration::from_secs(6),
        tokio::task::spawn_blocking(|| {
            let bin = which_binary("headroom");
            let py = find_python_310(bin.is_some());
            let (_, version, code, ml) = if bin.is_some() {
                detect_headroom_extras(py.as_deref())
            } else {
                (false, None, false, false)
            };
            (bin, py, version, code, ml)
        }),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .unwrap_or((None, None, None, false, false));

    let installed = bin_path.is_some();
    let managed_pid = HEADROOM_STATE.lock().ok().and_then(|g| g.pid);

    json_response(
        200,
        &json!({
            "installed": installed,
            "path": bin_path,
            "running": running,
            "python": python,
            "localUrl": local_url,
            "canStart": installed && local_url,
            "version": version,
            "extras": { "code": has_code, "ml": has_ml },
            "url": url,
            "managedPid": managed_pid,
        }),
        &[],
    )
}

/// `POST /api/headroom/start` (reference: `src/app/api/headroom/start/route.js`).
pub async fn headroom_start(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let settings = state.db.get_settings().await.unwrap_or_default();
    let url_str = settings
        .get("headroomUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HEADROOM_URL);
    let url_port = url::Url::parse(url_str)
        .ok()
        .and_then(|u| u.port())
        .unwrap_or(8787);
    let port = body
        .get("port")
        .and_then(Value::as_u64)
        .map(|p| p as u16)
        .unwrap_or(url_port);

    if let Some(existing) = HEADROOM_STATE.lock().ok().and_then(|g| g.pid) {
        return json_response(
            200,
            &json!({ "pid": existing, "alreadyRunning": true }),
            &[],
        );
    }

    let code_aware = settings.get("headroomCodeAware") == Some(&Value::Bool(true));
    let kompress = settings.get("headroomKompress") != Some(&Value::Bool(false));

    let mut args = vec!["proxy".to_string(), "--port".to_string(), port.to_string()];
    if code_aware {
        args.push("--code-aware".to_string());
    }
    if !kompress {
        args.push("--disable-kompress".to_string());
    }

    match Command::new("headroom")
        .args(&args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => {
            let pid = child.id();
            if let Ok(mut g) = HEADROOM_STATE.lock() {
                g.running = true;
                g.port = port;
                g.pid = pid;
                g.child = Some(child);
            }
            json_response(200, &json!({ "pid": pid, "alreadyRunning": false }), &[])
        }
        Err(e) => json_response(
            400,
            &json!({ "error": format!("Headroom CLI not installed: {e}"), "code": "NOT_INSTALLED" }),
            &[],
        ),
    }
}

/// `POST /api/headroom/stop` (reference: `src/app/api/headroom/stop/route.js`).
pub async fn headroom_stop() -> Response {
    let (child, pid) = HEADROOM_STATE
        .lock()
        .ok()
        .map(|mut g| {
            g.running = false;
            (g.child.take(), g.pid.take())
        })
        .unwrap_or((None, None));
    if let Some(mut c) = child {
        let _ = c.kill().await;
        return json_response(200, &json!({ "stopped": true, "pid": pid }), &[]);
    }
    json_response(
        200,
        &json!({ "stopped": false, "reason": "not_running" }),
        &[],
    )
}

/// `POST /api/headroom/restart` (reference: `src/app/api/headroom/restart/route.js`).
pub async fn headroom_restart(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let _ = headroom_stop().await;
    headroom_start(State(state), body_bytes).await
}

/// `GET /api/headroom/extras[?log=1]` (reference: `src/app/api/headroom/extras/route.js`).
pub async fn headroom_extras_get(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if q.get("log").map(String::as_str) == Some("1") {
        let log_file = headroom_dir(&state).join("install.log");
        let log = read_tail_lines(&log_file, 200);
        return json_response(200, &json!({ "log": log }), &[]);
    }
    let (installed, version, has_code, has_ml) =
        tokio::task::spawn_blocking(|| detect_headroom_extras(None))
            .await
            .unwrap_or((false, None, false, false));
    json_response(
        200,
        &json!({
            "available": HEADROOM_COMPRESSION_EXTRAS,
            "installed": installed,
            "version": version,
            "extras": { "code": has_code, "ml": has_ml },
        }),
        &[],
    )
}

/// `POST /api/headroom/extras` — install `headroom-ai[proxy,...]`.
pub async fn headroom_extras_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let requested: Vec<String> = body
        .get("extras")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|e| HEADROOM_COMPRESSION_EXTRAS.contains(e))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let (py_opt, has_bin) = tokio::task::spawn_blocking(|| {
        let has_bin = which_binary("headroom").is_some();
        (find_python_310(has_bin), has_bin)
    })
    .await
    .unwrap_or((None, false));

    let Some(py) = py_opt else {
        return json_response(
            400,
            &json!({ "error": "Python >= 3.10 not found", "code": "NO_PYTHON" }),
            &[],
        );
    };
    if !has_bin {
        return json_response(
            400,
            &json!({
                "error": "headroom-ai not installed (run `pip install headroom-ai[proxy]` first)",
                "code": "NOT_INSTALLED"
            }),
            &[],
        );
    }

    let mut list = vec!["proxy".to_string()];
    list.extend(requested.iter().cloned());
    let spec = format!("headroom-ai[{}]", list.join(","));

    let log_dir = headroom_dir(&state);
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("install.log");

    let out = match Command::new(&py)
        .args(["-m", "pip", "install", "--upgrade", &spec])
        .output()
        .await
    {
        Ok(o) => o,
        Err(e) => {
            return json_response(
                500,
                &json!({ "error": e.to_string(), "code": Value::Null }),
                &[],
            )
        }
    };
    let mut combined = out.stdout;
    combined.extend_from_slice(&out.stderr);
    let _ = std::fs::write(&log_path, &combined);

    let code = out.status.code().unwrap_or(-1);
    if !out.status.success() {
        return json_response(
            500,
            &json!({
                "error": format!("pip install exited with code={code} — see headroom/install.log"),
                "code": "INSTALL_FAILED"
            }),
            &[],
        );
    }
    let py_clone = py.clone();
    let (installed, version, has_code, has_ml) =
        tokio::task::spawn_blocking(move || detect_headroom_extras(Some(&py_clone)))
            .await
            .unwrap_or((true, None, false, false));

    json_response(
        200,
        &json!({
            "success": true,
            "code": code,
            "spec": spec,
            "installed": installed,
            "version": version,
            "extras": { "code": has_code, "ml": has_ml },
        }),
        &[],
    )
}

/// `DELETE /api/headroom/extras` — uninstall extra marker packages (`code`/`ml`).
pub async fn headroom_extras_delete(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let requested: Vec<String> = body
        .get("extras")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|e| HEADROOM_COMPRESSION_EXTRAS.contains(e))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let Some(py) = tokio::task::spawn_blocking(|| find_python_310(true))
        .await
        .ok()
        .flatten()
    else {
        return json_response(
            400,
            &json!({ "error": "Python >= 3.10 not found", "code": "NO_PYTHON" }),
            &[],
        );
    };

    let mut pkgs: Vec<&str> = Vec::new();
    for e in &requested {
        match e.as_str() {
            "code" => pkgs.extend(["tree-sitter", "tree-sitter-language-pack"]),
            "ml" => pkgs.extend(["torch", "huggingface-hub"]),
            _ => {}
        }
    }
    if pkgs.is_empty() {
        return json_response(
            400,
            &json!({ "error": "No valid extras to remove", "code": "INVALID_EXTRAS" }),
            &[],
        );
    }

    let log_dir = headroom_dir(&state);
    let _ = std::fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("install.log");

    let mut args = vec!["-m", "pip", "uninstall", "-y"];
    args.extend(pkgs.iter().copied());
    let out = match Command::new(&py).args(&args).output().await {
        Ok(o) => o,
        Err(e) => {
            return json_response(
                500,
                &json!({ "error": e.to_string(), "code": Value::Null }),
                &[],
            )
        }
    };
    let mut combined = out.stdout;
    combined.extend_from_slice(&out.stderr);
    let _ = std::fs::write(&log_path, &combined);

    let code = out.status.code().unwrap_or(-1);
    if !out.status.success() {
        return json_response(
            500,
            &json!({
                "error": format!("pip uninstall exited with code={code} — see headroom/install.log"),
                "code": "UNINSTALL_FAILED"
            }),
            &[],
        );
    }
    let py_clone = py.clone();
    let (installed, version, has_code, has_ml) =
        tokio::task::spawn_blocking(move || detect_headroom_extras(Some(&py_clone)))
            .await
            .unwrap_or((true, None, false, false));

    json_response(
        200,
        &json!({
            "success": true,
            "code": code,
            "removed": pkgs,
            "installed": installed,
            "version": version,
            "extras": { "code": has_code, "ml": has_ml },
        }),
        &[],
    )
}

/// `ANY /api/headroom/proxy/{*path}` (reference: `src/app/api/headroom/proxy/[...path]/route.js`).
pub async fn headroom_proxy(
    State(state): State<AppState>,
    Path(subpath): Path<String>,
    method: Method,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let base = settings
        .get("headroomUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HEADROOM_URL)
        .trim_end_matches('/');

    let url = format!("{base}/{}", subpath.trim_start_matches('/'));
    let client = match state.http.client_for(&url, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let mut req = client.request(method, &url).body(body_bytes);
    if let Some(ct) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    {
        req = req.header("Content-Type", ct);
    }
    match tokio::time::timeout(Duration::from_secs(30), req.send()).await {
        Ok(Ok(up)) => {
            let st = StatusCode::from_u16(up.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = up
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let bytes = up.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = st;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp
        }
        Ok(Err(e)) => json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => json_response(504, &json!({ "error": "Headroom proxy timed out" }), &[]),
    }
}

// ── PXPIPE Manager ───────────────────────────────────────────────────────────

fn pxpipe_dir(state: &AppState) -> PathBuf {
    state.config.data_dir.join("pxpipe")
}

fn pxpipe_install_info(state: &AppState) -> (bool, Option<String>, Option<String>) {
    let pkg_root = pxpipe_dir(state).join("node_modules").join("pxpipe-proxy");
    let pkg_json = pkg_root.join("package.json");
    let lib_entry = pkg_root.join("dist").join("core").join("library.js");
    if !pkg_json.exists() || !lib_entry.exists() {
        return (false, None, None);
    }
    let version = std::fs::read_to_string(&pkg_json)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("version").and_then(Value::as_str).map(str::to_string));
    (true, version, Some(pkg_root.to_string_lossy().to_string()))
}

fn read_pxpipe_events(state: &AppState, limit: Option<usize>) -> Vec<Value> {
    let dir = pxpipe_dir(state);
    let mut events = Vec::new();
    for file in [dir.join("events.jsonl.1"), dir.join("events.jsonl")] {
        let Ok(content) = std::fs::read_to_string(file) else {
            continue;
        };
        for line in content.lines() {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<Value>(line) {
                events.push(ev);
            }
        }
    }
    events.sort_by_key(|ev| ev.get("ts").and_then(Value::as_i64).unwrap_or(0));
    if let Some(lim) = limit {
        if events.len() > lim {
            events = events.split_off(events.len() - lim);
        }
    }
    events
}

#[derive(Default)]
struct PxpipeTotals {
    requests: u64,
    compressed: u64,
    bypassed: u64,
    errors: u64,
    tokens_before_est: u64,
    tokens_after_est: u64,
    tokens_saved_est: u64,
    images_generated: u64,
    compression_time_ms: u64,
}

impl PxpipeTotals {
    fn accumulate(&mut self, ev: &Value) {
        self.requests += 1;
        if ev.get("applied").and_then(Value::as_bool) == Some(true) {
            self.compressed += 1;
            self.tokens_before_est += ev
                .get("tokensBeforeEst")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.tokens_after_est += ev
                .get("tokensAfterEst")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.tokens_saved_est += ev
                .get("tokensSavedEst")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.images_generated += ev.get("imageCount").and_then(Value::as_u64).unwrap_or(0);
            self.compression_time_ms += ev.get("durationMs").and_then(Value::as_u64).unwrap_or(0);
        } else if matches!(
            ev.get("reason").and_then(Value::as_str),
            Some("transform_error" | "timeout")
        ) {
            self.errors += 1;
        } else {
            self.bypassed += 1;
        }
    }

    fn to_json(&self) -> Value {
        let saved_pct = if self.tokens_before_est > 0 {
            ((self.tokens_saved_est as f64 / self.tokens_before_est as f64) * 10000.0).round()
                / 100.0
        } else {
            0.0
        };
        let avg_ms = if self.compressed > 0 {
            (self.compression_time_ms as f64 / self.compressed as f64).round() as u64
        } else {
            0
        };
        json!({
            "requests": self.requests,
            "compressed": self.compressed,
            "bypassed": self.bypassed,
            "errors": self.errors,
            "tokensBeforeEst": self.tokens_before_est,
            "tokensAfterEst": self.tokens_after_est,
            "tokensSavedEst": self.tokens_saved_est,
            "savedPct": saved_pct,
            "imagesGenerated": self.images_generated,
            "compressionTimeMs": self.compression_time_ms,
            "avgCompressionMs": avg_ms,
        })
    }
}

/// `GET /api/pxpipe/status` (reference: `src/app/api/pxpipe/status/route.js`).
pub async fn pxpipe_status(State(state): State<AppState>) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let (installed, version, path) = pxpipe_install_info(&state);
    let npm_available = tokio::task::spawn_blocking(|| which_binary("npm").is_some())
        .await
        .unwrap_or(false);
    let (installing, loaded_at) = PXPIPE_STATE
        .lock()
        .ok()
        .map(|g| (g.installing, g.loaded_at))
        .unwrap_or((false, None));
    let running = loaded_at.is_some();
    let uptime_ms = loaded_at
        .map(|at| (chrono::Utc::now().timestamp_millis() - at).max(0))
        .unwrap_or(0);

    json_response(
        200,
        &json!({
            "installed": installed,
            "installing": installing,
            "version": version,
            "path": path,
            "running": running,
            "loadedAt": loaded_at,
            "uptimeMs": uptime_ms,
            "npmAvailable": npm_available,
            "mode": "library",
            "enabled": settings.get("pxpipeEnabled") == Some(&Value::Bool(true)),
            "autoInstall": settings.get("pxpipeAutoInstall") == Some(&Value::Bool(true)),
            "minChars": settings.get("pxpipeMinChars").cloned().unwrap_or(Value::Null),
            "timeoutMs": settings.get("pxpipeTimeoutMs").cloned().unwrap_or(Value::Null),
        }),
        &[],
    )
}

/// `GET` and `POST /api/pxpipe/health` (reference: `src/app/api/pxpipe/health/route.js`).
pub async fn pxpipe_health(State(state): State<AppState>) -> Response {
    let (installed, version, _) = pxpipe_install_info(&state);
    let ver_detail = version.as_ref().map(|v| format!("v{v}"));
    let mut checks = vec![json!({
        "id": "installed",
        "label": "PXPIPE installed",
        "ok": installed,
        "detail": ver_detail,
    })];
    if !installed {
        return json_response(
            200,
            &json!({
                "healthy": false,
                "checks": checks,
                "error": "pxpipe not installed",
            }),
            &[],
        );
    }
    checks.push(json!({
        "id": "module",
        "label": "Transform module loads",
        "ok": false,
        "detail": "In-process JS library requires Node.js runtime",
    }));
    json_response(
        200,
        &json!({
            "healthy": false,
            "checks": checks,
            "error": "PXPIPE in-process JS library is unavailable in native Rust runtime",
        }),
        &[],
    )
}

/// `GET /api/pxpipe/stats` (reference: `src/app/api/pxpipe/stats/route.js`).
pub async fn pxpipe_stats(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let recent_limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .min(500);
    let events = read_pxpipe_events(&state, None);
    let now = chrono::Utc::now();
    let now_ms = now.timestamp_millis();
    let day_ms: i64 = 24 * 60 * 60 * 1000;
    let today_start = now
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .map(|dt| dt.and_utc().timestamp_millis())
        .unwrap_or(now_ms);

    let mut all = PxpipeTotals::default();
    let mut today = PxpipeTotals::default();
    let mut yesterday = PxpipeTotals::default();
    let mut last7d = PxpipeTotals::default();
    let mut last30d = PxpipeTotals::default();

    let mut timeline_days: Vec<String> = Vec::with_capacity(30);
    let mut timeline_map: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for i in (0..30).rev() {
        let day = (now.date_naive() - chrono::Duration::days(i))
            .format("%Y-%m-%d")
            .to_string();
        timeline_map.insert(day.clone(), (0, 0, 0));
        timeline_days.push(day);
    }

    for ev in &events {
        let ts = ev.get("ts").and_then(Value::as_i64).unwrap_or(0);
        all.accumulate(ev);
        if ts >= today_start {
            today.accumulate(ev);
        } else if ts >= today_start - day_ms {
            yesterday.accumulate(ev);
        }
        if ts >= now_ms - 7 * day_ms {
            last7d.accumulate(ev);
        }
        if ts >= now_ms - 30 * day_ms {
            last30d.accumulate(ev);
        }
        if let Some(dt) = chrono::DateTime::from_timestamp_millis(ts) {
            let key = dt.format("%Y-%m-%d").to_string();
            if let Some(bucket) = timeline_map.get_mut(&key) {
                bucket.2 += 1;
                if ev.get("applied").and_then(Value::as_bool) == Some(true) {
                    bucket.1 += 1;
                    bucket.0 += ev
                        .get("tokensSavedEst")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                }
            }
        }
    }

    let timeline: Vec<Value> = timeline_days
        .into_iter()
        .map(|date| {
            let (saved, compressed, requests) =
                timeline_map.get(&date).copied().unwrap_or((0, 0, 0));
            json!({
                "date": date,
                "tokensSavedEst": saved,
                "compressed": compressed,
                "requests": requests,
            })
        })
        .collect();

    let mut recent: Vec<Value> = events.into_iter().rev().take(recent_limit).collect();
    recent.truncate(recent_limit);

    json_response(
        200,
        &json!({
            "windows": {
                "all": all.to_json(),
                "today": today.to_json(),
                "yesterday": yesterday.to_json(),
                "last7d": last7d.to_json(),
                "last30d": last30d.to_json(),
            },
            "timeline": timeline,
            "recent": recent,
        }),
        &[],
    )
}

/// `GET /api/pxpipe/logs` (reference: `src/app/api/pxpipe/logs/route.js`).
pub async fn pxpipe_logs(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let limit = q
        .get("limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(100)
        .min(500);
    let install_log = read_tail_lines(&pxpipe_dir(&state).join("install.log"), 200);
    let mut events = read_pxpipe_events(&state, Some(limit));
    events.reverse();
    json_response(
        200,
        &json!({
            "installLog": install_log,
            "events": events,
        }),
        &[],
    )
}

/// `POST /api/pxpipe/install` (reference: `src/app/api/pxpipe/install/route.js`).
pub async fn pxpipe_install(State(state): State<AppState>) -> Response {
    let Some(npm) = tokio::task::spawn_blocking(|| which_binary("npm"))
        .await
        .ok()
        .flatten()
    else {
        return json_response(
            400,
            &json!({
                "error": "npm not found on PATH — Node.js/npm is required to install PXPIPE",
                "code": "NPM_NOT_FOUND"
            }),
            &[],
        );
    };

    let dir = pxpipe_dir(&state);
    let _ = std::fs::create_dir_all(&dir);
    let pkg_json = dir.join("package.json");
    if !pkg_json.exists() {
        let _ = std::fs::write(
            &pkg_json,
            r#"{ "name": "9router-pxpipe-host", "private": true }"#,
        );
    }

    if let Ok(mut g) = PXPIPE_STATE.lock() {
        g.installing = true;
    }
    let out = Command::new(&npm)
        .args([
            "install",
            "pxpipe-proxy@latest",
            "--no-audit",
            "--no-fund",
            "--omit=dev",
        ])
        .current_dir(&dir)
        .output()
        .await;
    if let Ok(mut g) = PXPIPE_STATE.lock() {
        g.installing = false;
    }

    match out {
        Ok(o) => {
            let mut log_bytes = format!(
                "\n[{}] npm install pxpipe-proxy@latest\n",
                chrono::Utc::now().to_rfc3339()
            )
            .into_bytes();
            log_bytes.extend_from_slice(&o.stdout);
            log_bytes.extend_from_slice(&o.stderr);
            let _ = std::fs::write(dir.join("install.log"), log_bytes);
            if !o.status.success() {
                return json_response(
                    500,
                    &json!({
                        "error": format!(
                            "npm install exited with code {} — see install.log",
                            o.status.code().unwrap_or(-1)
                        )
                    }),
                    &[],
                );
            }
            let (installed, version, path) = pxpipe_install_info(&state);
            if !installed {
                return json_response(
                    500,
                    &json!({ "error": "install finished but package is missing — see install.log" }),
                    &[],
                );
            }
            json_response(
                200,
                &json!({ "installed": installed, "version": version, "path": path }),
                &[],
            )
        }
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/pxpipe/{start,stop,restart}`.
pub async fn pxpipe_action() -> Response {
    if let Ok(mut g) = PXPIPE_STATE.lock() {
        g.loaded_at = None;
    }
    json_response(200, &json!({ "success": true, "running": false }), &[])
}

// ── Web-Login & Version Update ───────────────────────────────────────────────

/// `GET /api/providers/web-login[?provider=x]` (reference: `src/app/api/providers/web-login/route.js`).
pub async fn providers_web_login_get(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(provider) = q.get("provider").filter(|s| !s.is_empty()) else {
        return json_response(
            200,
            &json!({
                "providers": WEB_LOGIN_PROVIDERS,
                "profiles": ["default"],
            }),
            &[],
        );
    };
    json_response(
        404,
        &json!({ "error": format!("No login session for this provider"), "provider": provider }),
        &[],
    )
}

/// `POST /api/providers/web-login` (reference: `src/app/api/providers/web-login/route.js`).
pub async fn providers_web_login_post(body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if !WEB_LOGIN_PROVIDERS.contains(&provider) {
        return json_response(
            400,
            &json!({ "error": format!("Web login not supported for \"{provider}\"") }),
            &[],
        );
    }
    json_response(
        500,
        &json!({
            "error": "Interactive headed browser web-login requires Playwright/Chromium. Use cookie/token import or OAuth instead."
        }),
        &[],
    )
}

/// `DELETE /api/providers/web-login?provider=x` (reference: `src/app/api/providers/web-login/route.js`).
pub async fn providers_web_login_delete(Query(q): Query<HashMap<String, String>>) -> Response {
    let Some(_provider) = q.get("provider").filter(|s| !s.is_empty()) else {
        return json_response(400, &json!({ "error": "provider is required" }), &[]);
    };
    json_response(200, &json!({ "cancelled": false }), &[])
}

/// `POST /api/version/update` (reference: `src/app/api/version/update/route.js`).
pub async fn version_update() -> Response {
    json_response(
        403,
        &json!({
            "success": false,
            "message": "Update is only available in production build (9router CLI)"
        }),
        &[],
    )
}

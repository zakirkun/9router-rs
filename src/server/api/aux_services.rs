//! Auxiliary process managers & integration routes:
//! - Tunnel & Tailscale Manager (`/api/tunnel/*`)
//! - Headroom Proxy Manager (`/api/headroom/*`)
//! - pxpipe Manager (`/api/pxpipe/*`)
//! - Web-Login & Binary Self-Update Info (`/api/providers/web-login`, `/api/version/update`)
//!
//! Reference: `src/app/api/{tunnel,headroom,pxpipe}/**/route.js`, `providers/web-login/route.js`,
//! `version/update/route.js`.

use crate::error::json_response;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::process::{Child, Command};

struct TunnelRuntime {
    enabled: bool,
    public_url: Option<String>,
    tailscale_url: Option<String>,
    child: Option<Child>,
}

struct HeadroomRuntime {
    running: bool,
    port: u16,
    child: Option<Child>,
}

static TUNNEL_STATE: LazyLock<Mutex<TunnelRuntime>> = LazyLock::new(|| {
    Mutex::new(TunnelRuntime {
        enabled: false,
        public_url: None,
        tailscale_url: None,
        child: None,
    })
});

static HEADROOM_STATE: LazyLock<Mutex<HeadroomRuntime>> = LazyLock::new(|| {
    Mutex::new(HeadroomRuntime {
        running: false,
        port: 8787,
        child: None,
    })
});

// ── Tunnel & Tailscale ───────────────────────────────────────────────────────

pub async fn tunnel_status() -> Response {
    let (enabled, public_url, tailscale_url) = TUNNEL_STATE
        .lock()
        .ok()
        .map(|g| (g.enabled, g.public_url.clone(), g.tailscale_url.clone()))
        .unwrap_or((false, None, None));
    json_response(
        200,
        &json!({
            "enabled": enabled,
            "publicUrl": public_url,
            "tailscaleUrl": tailscale_url,
        }),
        &[],
    )
}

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
            if let Ok(mut g) = TUNNEL_STATE.lock() {
                g.enabled = true;
                g.child = Some(child);
            }
            json_response(
                200,
                &json!({ "success": true, "enabled": true, "target": target }),
                &[],
            )
        }
        Err(e) => json_response(
            400,
            &json!({ "success": false, "error": format!("cloudflared binary unavailable: {e}") }),
            &[],
        ),
    }
}

pub async fn tunnel_disable() -> Response {
    let child = TUNNEL_STATE.lock().ok().and_then(|mut g| {
        g.enabled = false;
        g.public_url = None;
        g.child.take()
    });
    if let Some(mut c) = child {
        let _ = c.kill().await;
    }
    json_response(200, &json!({ "success": true, "enabled": false }), &[])
}

pub async fn tailscale_check() -> Response {
    let installed = Command::new("tailscale")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .is_ok_and(|s| s.success());
    json_response(200, &json!({ "installed": installed }), &[])
}

pub async fn tailscale_enable(State(state): State<AppState>) -> Response {
    let port = state.config.port.to_string();
    match Command::new("tailscale")
        .args(["funnel", "--bg", &port])
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if let Ok(mut g) = TUNNEL_STATE.lock() {
                g.tailscale_url = Some(stdout.clone());
            }
            json_response(200, &json!({ "success": true, "output": stdout }), &[])
        }
        Ok(out) => json_response(
            400,
            &json!({ "success": false, "error": String::from_utf8_lossy(&out.stderr).trim() }),
            &[],
        ),
        Err(e) => json_response(
            400,
            &json!({ "success": false, "error": format!("tailscale CLI unavailable: {e}") }),
            &[],
        ),
    }
}

pub async fn tailscale_disable() -> Response {
    let _ = Command::new("tailscale")
        .args(["funnel", "reset"])
        .status()
        .await;
    if let Ok(mut g) = TUNNEL_STATE.lock() {
        g.tailscale_url = None;
    }
    json_response(200, &json!({ "success": true }), &[])
}

pub async fn tailscale_install() -> Response {
    json_response(
        200,
        &json!({
            "supported": false,
            "message": "Install Tailscale via https://tailscale.com/download and re-run /api/tunnel/tailscale-check."
        }),
        &[],
    )
}

// ── Headroom Proxy Manager ───────────────────────────────────────────────────

pub async fn headroom_status() -> Response {
    let (running, port) = HEADROOM_STATE
        .lock()
        .ok()
        .map(|g| (g.running, g.port))
        .unwrap_or((false, 8787));
    json_response(
        200,
        &json!({ "running": running, "port": port, "url": format!("http://127.0.0.1:{port}") }),
        &[],
    )
}

pub async fn headroom_start(body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let port = body.get("port").and_then(Value::as_u64).unwrap_or(8787) as u16;
    match Command::new("headroom")
        .args(["proxy", "--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => {
            if let Ok(mut g) = HEADROOM_STATE.lock() {
                g.running = true;
                g.port = port;
                g.child = Some(child);
            }
            json_response(
                200,
                &json!({ "success": true, "running": true, "port": port }),
                &[],
            )
        }
        Err(e) => json_response(
            400,
            &json!({ "success": false, "error": format!("headroom binary unavailable: {e}") }),
            &[],
        ),
    }
}

pub async fn headroom_stop() -> Response {
    let child = HEADROOM_STATE.lock().ok().and_then(|mut g| {
        g.running = false;
        g.child.take()
    });
    if let Some(mut c) = child {
        let _ = c.kill().await;
    }
    json_response(200, &json!({ "success": true, "running": false }), &[])
}

pub async fn headroom_restart(body_bytes: Bytes) -> Response {
    let _ = headroom_stop().await;
    headroom_start(body_bytes).await
}

pub async fn headroom_extras() -> Response {
    json_response(200, &json!({ "extras": [] }), &[])
}

pub async fn headroom_proxy(
    State(state): State<AppState>,
    Path(subpath): Path<String>,
    method: Method,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let (running, port) = HEADROOM_STATE
        .lock()
        .ok()
        .map(|g| (g.running, g.port))
        .unwrap_or((false, 8787));
    if !running {
        return json_response(
            503,
            &json!({ "error": "Headroom proxy is not running" }),
            &[],
        );
    }
    let url = format!(
        "http://127.0.0.1:{port}/{}",
        subpath.trim_start_matches('/')
    );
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

// ── pxpipe Manager ───────────────────────────────────────────────────────────

pub async fn pxpipe_status() -> Response {
    json_response(
        200,
        &json!({
            "installed": false,
            "running": false,
            "mode": "native-rust-http",
            "message": "9Router Rust uses native reqwest/rustls HTTP/SOCKS proxy pooling directly."
        }),
        &[],
    )
}

pub async fn pxpipe_health() -> Response {
    json_response(200, &json!({ "ok": true, "mode": "native-rust-http" }), &[])
}

pub async fn pxpipe_stats() -> Response {
    json_response(
        200,
        &json!({ "requests": 0, "errors": 0, "running": false }),
        &[],
    )
}

pub async fn pxpipe_logs() -> Response {
    json_response(200, &json!({ "logs": [] }), &[])
}

pub async fn pxpipe_action() -> Response {
    json_response(
        200,
        &json!({
            "success": true,
            "running": false,
            "mode": "native-rust-http",
        }),
        &[],
    )
}

// ── Web-Login & Version Update ───────────────────────────────────────────────

pub async fn providers_web_login() -> Response {
    json_response(
        200,
        &json!({
            "supported": false,
            "requiresExternalBrowser": true,
            "message": "Interactive browser web-login requires an external Playwright/Chromium browser automation driver. Use cookie/token import or OAuth PKCE/device-code flows instead."
        }),
        &[],
    )
}

pub async fn version_update() -> Response {
    json_response(
        200,
        &json!({
            "updated": false,
            "currentVersion": env!("CARGO_PKG_VERSION"),
            "instructions": "Rebuild from source (`cargo build --release`) or download the latest release binary from GitHub Releases."
        }),
        &[],
    )
}

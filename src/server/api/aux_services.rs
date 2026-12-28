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
use crate::executor::HttpClients;
use crate::secret::Secret;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use futures_util::StreamExt;
use rand::Rng;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::path::{Path as FsPath, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::ReceiverStream;

const DEFAULT_HEADROOM_URL: &str = "http://localhost:8787";
const HEADROOM_DEFAULT_PORT: u16 = 8787;
const HEADROOM_STARTUP_TIMEOUT_MS: u64 = 8_000;
const HEADROOM_STOP_GRACE_MS: u64 = 5_000;
const HEADROOM_COMPRESSION_EXTRAS: &[&str] = &["code", "ml"];
const WEB_LOGIN_PROVIDERS: &[&str] = &[
    "grok-web",
    "chatgpt-web",
    "gemini-web",
    "muse-web",
    "deepseek-web",
    "uc-web",
];

// ── Tunnel & Watchdog Constants (reference: `src/lib/tunnel/**`) ─────────────

const CLOUDFLARED_GITHUB_BASE: &str =
    "https://github.com/cloudflare/cloudflared/releases/latest/download";
const DEFAULT_TUNNEL_WORKER_URL: &str = "https://abc-tunnel.us";
const DEFAULT_QUICK_TUNNEL_PROTOCOL: &str = "http2";
const MIN_CLOUDFLARED_BINARY_SIZE: u64 = 1024 * 1024;
const CF_SPAWN_TIMEOUT_MS: u64 = 90_000;
const CF_HEALTH_INTERVAL_MS: u64 = 2_000;
const CF_HEALTH_TIMEOUT_MS: u64 = 60_000;
const CF_FETCH_TIMEOUT_MS: u64 = 5_000;
const CF_DNS_TIMEOUT_MS: u64 = 2_000;
const CF_DNS_WARMUP_DELAY_MS: u64 = 8_000;

const TS_HEALTH_INTERVAL_MS: u64 = 2_000;
const TS_ENABLE_HEALTH_TIMEOUT_MS: u64 = 20_000;
const TS_FETCH_TIMEOUT_MS: u64 = 8_000;
const TS_DNS_TIMEOUT_MS: u64 = 3_000;
const TS_PROBE_TTL_MS: u64 = 10_000;
const TS_PROBE_TIMEOUT_MS: u64 = 1_500;
const TS_LOGIN_TIMEOUT_MS: u64 = 15_000;
const TS_FUNNEL_TIMEOUT_MS: u64 = 30_000;
const STATUS_CACHE_TTL_MS: u64 = 3_000;

const SHORT_ID_LENGTH: usize = 6;
const SHORT_ID_CHARS: &[u8] = b"abcdefghijklmnpqrstuvwxyz23456789";

const RESTART_COOLDOWN_MS: u64 = 120_000;
const NETWORK_SETTLE_MS: u64 = 2_500;
const WATCHDOG_INTERVAL_MS: u64 = 60_000;
const NETWORK_CHECK_INTERVAL_MS: u64 = 5_000;
const INTERNET_CHECK_ADDR: &str = "1.1.1.1:443";
const INTERNET_CHECK_TIMEOUT_MS: u64 = 3_000;

const MITM_PWD_ENCRYPT_SALT: &str = "9router-mitm-pwd";

#[cfg(windows)]
const WINDOWS_TAILSCALE_BIN: &str = r"C:\Program Files\Tailscale\tailscale.exe";

#[cfg(unix)]
const SYSTEM_TAILSCALE_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";

#[cfg(unix)]
const UNIX_TAILSCALE_CANDIDATES: &[&str] = &[
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    "/usr/local/bin/tailscale",
    "/opt/homebrew/bin/tailscale",
    "/usr/sbin/tailscale",
    "/usr/bin/tailscale",
    "/snap/bin/tailscale",
];

// ── Global Runtime State ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
struct DownloadStatus {
    downloading: bool,
    progress: u8,
    error: Option<String>,
}

struct TunnelServiceState {
    cancel_token: Arc<AtomicBool>,
    manually_disabled: bool,
    spawn_in_progress: bool,
    last_restart_at: u64,
    active_local_port: Option<u16>,
    active_pid: Option<u32>,
    kill_tx: Option<oneshot::Sender<()>>,
    running_in_mem: bool,
}

impl Default for TunnelServiceState {
    fn default() -> Self {
        Self {
            cancel_token: Arc::new(AtomicBool::new(false)),
            manually_disabled: false,
            spawn_in_progress: false,
            last_restart_at: 0,
            active_local_port: None,
            active_pid: None,
            kill_tx: None,
            running_in_mem: false,
        }
    }
}

struct TailscaleServiceState {
    cancel_token: Arc<AtomicBool>,
    spawn_in_progress: bool,
    last_restart_at: u64,
    active_local_port: Option<u16>,
    #[cfg(unix)]
    custom_daemon_started_by_us: bool,
    logged_in_cache: (bool, u64),
    running_cache: (bool, u64),
}

impl Default for TailscaleServiceState {
    fn default() -> Self {
        Self {
            cancel_token: Arc::new(AtomicBool::new(false)),
            spawn_in_progress: false,
            last_restart_at: 0,
            active_local_port: None,
            #[cfg(unix)]
            custom_daemon_started_by_us: false,
            logged_in_cache: (false, 0),
            running_cache: (false, 0),
        }
    }
}

struct TunnelStatusCache {
    value: Option<(Value, Value)>,
    fetched_at_ms: u64,
}

struct WatchdogHandles {
    stop_notify: Arc<Notify>,
    watchdog_task: Option<JoinHandle<()>>,
    network_task: Option<JoinHandle<()>>,
}

struct HeadroomRuntime {
    pid: Option<u32>,
    child: Option<Child>,
}

struct PxpipeRuntime {
    installing: bool,
    loaded_at: Option<i64>,
}

static DOWNLOAD_STATUS: LazyLock<Mutex<DownloadStatus>> =
    LazyLock::new(|| Mutex::new(DownloadStatus::default()));
static CLOUDFLARED_DOWNLOAD_LOCK: LazyLock<AsyncMutex<()>> = LazyLock::new(|| AsyncMutex::new(()));
static TUNNEL_SVC: LazyLock<Mutex<TunnelServiceState>> =
    LazyLock::new(|| Mutex::new(TunnelServiceState::default()));
static TAILSCALE_SVC: LazyLock<Mutex<TailscaleServiceState>> =
    LazyLock::new(|| Mutex::new(TailscaleServiceState::default()));
static TUNNEL_STATUS_CACHE: LazyLock<Mutex<TunnelStatusCache>> = LazyLock::new(|| {
    Mutex::new(TunnelStatusCache {
        value: None,
        fetched_at_ms: 0,
    })
});
static WATCHDOG_STATE: LazyLock<Mutex<WatchdogHandles>> = LazyLock::new(|| {
    Mutex::new(WatchdogHandles {
        stop_notify: Arc::new(Notify::new()),
        watchdog_task: None,
        network_task: None,
    })
});
static TUNNEL_AUTO_RESUMED: AtomicBool = AtomicBool::new(false);
static TAILSCALE_AUTO_RESUMED: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_REQUESTED: AtomicBool = AtomicBool::new(false);
static TS_CACHED_SUDO_PASSWORD: LazyLock<Mutex<Option<Secret>>> =
    LazyLock::new(|| Mutex::new(None));
static CLOUDFLARED_URL_RE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)https://([a-z0-9-]+)\.trycloudflare\.com").ok());
static TS_AUTH_URL_RE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"https://login\.tailscale\.com/a/[a-zA-Z0-9]+").ok());
static TS_ENABLE_URL_RE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"https://login\.tailscale\.com/[^\s]+").ok());
static PYTHON_VER_RE: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(\d+)\.(\d+)").ok());
static LAST_WATCHDOG_TICK: AtomicU64 = AtomicU64::new(0);

static HEADROOM_STATE: LazyLock<Mutex<HeadroomRuntime>> = LazyLock::new(|| {
    Mutex::new(HeadroomRuntime {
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

// ── Common Process, Filesystem & Network Helpers ─────────────────────────────

fn now_epoch_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

fn read_tail_lines(path: &FsPath, max_lines: usize) -> String {
    let Ok(content) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let lines: Vec<&str> = content.lines().filter(|l| !l.is_empty()).collect();
    let start = lines.len().saturating_sub(max_lines);
    lines.get(start..).unwrap_or(&[]).join("\n")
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

fn new_tokio_cmd(prog: &str) -> Command {
    let mut cmd = Command::new(prog);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

#[cfg(unix)]
fn extended_unix_path() -> String {
    let base = std::env::var("PATH").unwrap_or_default();
    format!("/usr/local/bin:/opt/homebrew/bin:/usr/sbin:/usr/bin:/bin:/snap/bin:{base}")
}

fn which_binary(name: &str) -> Option<String> {
    let cmd = if cfg!(windows) { "where" } else { "which" };
    let mut proc = new_std_cmd(cmd);
    proc.arg(name).stdout(Stdio::piped()).stderr(Stdio::null());
    #[cfg(unix)]
    {
        proc.env("PATH", extended_unix_path());
    }
    let out = proc.output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(windows)]
    {
        let Ok(out) = new_std_cmd("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()
        else {
            return false;
        };
        if !out.status.success() {
            return false;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let needle = format!(",\"{pid}\",");
        text.lines().any(|line| line.contains(&needle))
    }
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        {
            if FsPath::new(&format!("/proc/{pid}")).exists() {
                return true;
            }
        }
        let Ok(out) = new_std_cmd("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .output()
        else {
            return false;
        };
        if out.status.success() {
            return true;
        }
        let err = String::from_utf8_lossy(&out.stderr).to_ascii_lowercase();
        err.contains("operation not permitted") || err.contains("not owner")
    }
}

fn terminate_pid(pid: u32, force: bool) {
    if pid == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let mut args: Vec<String> = Vec::new();
        if force {
            args.push("/F".to_string());
        }
        args.push("/PID".to_string());
        args.push(pid.to_string());
        let _ = new_std_cmd("taskkill")
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let sig = if force { "-KILL" } else { "-TERM" };
        let _ = new_std_cmd("kill")
            .args([sig, &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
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

fn find_headroom_binary() -> Option<String> {
    if let Some(found) = which_binary("headroom") {
        return Some(found);
    }
    #[cfg(windows)]
    {
        let local = std::env::var("LOCALAPPDATA").unwrap_or_default();
        let roaming = std::env::var("APPDATA").unwrap_or_default();
        let candidates = [
            format!(r"{local}\Programs\Python\Python313\Scripts\headroom.exe"),
            format!(r"{local}\Programs\Python\Python312\Scripts\headroom.exe"),
            format!(r"{local}\Programs\Python\Python311\Scripts\headroom.exe"),
            format!(r"{local}\Programs\Python\Python310\Scripts\headroom.exe"),
            format!(r"{roaming}\Python\Python313\Scripts\headroom.exe"),
        ];
        for cand in candidates {
            if !cand.starts_with('\\') && FsPath::new(&cand).exists() {
                return Some(cand);
            }
        }
    }
    #[cfg(unix)]
    {
        let home = std::env::var("HOME").unwrap_or_default();
        let candidates = [
            "/usr/local/bin/headroom".to_string(),
            "/opt/homebrew/bin/headroom".to_string(),
            "/Library/Frameworks/Python.framework/Versions/3.13/bin/headroom".to_string(),
            "/Library/Frameworks/Python.framework/Versions/3.12/bin/headroom".to_string(),
            "/Library/Frameworks/Python.framework/Versions/3.11/bin/headroom".to_string(),
            "/Library/Frameworks/Python.framework/Versions/3.10/bin/headroom".to_string(),
            format!("{home}/.local/bin/headroom"),
            "/usr/bin/headroom".to_string(),
            "/bin/headroom".to_string(),
        ];
        for cand in candidates {
            if FsPath::new(&cand).exists() {
                return Some(cand);
            }
        }
    }
    None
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
    let re = PYTHON_VER_RE.as_ref()?;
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

// ── Shared Tunnel State, PID, Internet & DNS Helpers ─────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct TunnelStateFile {
    #[serde(default)]
    short_id: String,
    #[serde(default)]
    tunnel_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
}

fn tunnel_dir(data_dir: &FsPath) -> PathBuf {
    data_dir.join("tunnel")
}

fn tunnel_state_path(data_dir: &FsPath) -> PathBuf {
    tunnel_dir(data_dir).join("state.json")
}

fn cloudflared_pid_path(data_dir: &FsPath) -> PathBuf {
    tunnel_dir(data_dir).join("cloudflared.pid")
}

fn tailscale_dir(data_dir: &FsPath) -> PathBuf {
    // Reference: `src/lib/tunnel/tailscale/tailscale.js:19-20`.
    data_dir.join("tailscale")
}

#[cfg(unix)]
fn tailscale_socket_path(data_dir: &FsPath) -> PathBuf {
    tailscale_dir(data_dir).join("tailscaled.sock")
}

fn public_url_for_short_id(short_id: &str) -> String {
    if short_id.is_empty() {
        String::new()
    } else {
        format!("https://r{short_id}.abc-tunnel.us")
    }
}

fn generate_short_id() -> String {
    let mut rng = rand::rng();
    let mut out = String::with_capacity(SHORT_ID_LENGTH);
    for _ in 0..SHORT_ID_LENGTH {
        let idx = rng.random_range(0..SHORT_ID_CHARS.len());
        if let Some(&b) = SHORT_ID_CHARS.get(idx) {
            out.push(char::from(b));
        }
    }
    out
}

fn load_tunnel_state_file(data_dir: &FsPath) -> Option<TunnelStateFile> {
    let path = tunnel_state_path(data_dir);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str::<TunnelStateFile>(&raw).ok()
}

fn save_tunnel_state_file(data_dir: &FsPath, state: &TunnelStateFile) -> std::io::Result<()> {
    let dir = tunnel_dir(data_dir);
    std::fs::create_dir_all(&dir)?;
    let text = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(tunnel_state_path(data_dir), text)
}

fn save_cloudflared_pid(data_dir: &FsPath, pid: u32) {
    let dir = tunnel_dir(data_dir);
    if std::fs::create_dir_all(&dir).is_ok() {
        let _ = std::fs::write(cloudflared_pid_path(data_dir), pid.to_string());
    }
}

fn load_cloudflared_pid(data_dir: &FsPath) -> Option<u32> {
    std::fs::read_to_string(cloudflared_pid_path(data_dir))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
}

fn clear_cloudflared_pid(data_dir: &FsPath, expected_pid: Option<u32>) -> bool {
    let path = cloudflared_pid_path(data_dir);
    if !path.exists() {
        return false;
    }
    if let Some(expected) = expected_pid {
        if load_cloudflared_pid(data_dir) != Some(expected) {
            return false;
        }
    }
    std::fs::remove_file(path).is_ok()
}

/// `checkInternet()` from `shared/internetCheck.js` — TCP connect to `1.1.1.1:443` (3s timeout).
async fn check_internet() -> bool {
    tokio::time::timeout(
        Duration::from_millis(INTERNET_CHECK_TIMEOUT_MS),
        tokio::net::TcpStream::connect(INTERNET_CHECK_ADDR),
    )
    .await
    .is_ok_and(|res| res.is_ok())
}

/// Build a minimal RFC 1035 DNS A-record query packet for public resolver probing.
fn build_dns_a_query(hostname: &str, tx_id: u16) -> Option<Vec<u8>> {
    let clean = hostname.trim().trim_end_matches('.');
    if clean.is_empty() || clean.len() > 253 {
        return None;
    }
    let mut pkt = Vec::with_capacity(12 + clean.len() + 6);
    pkt.extend_from_slice(&tx_id.to_be_bytes());
    pkt.extend_from_slice(&0x0100u16.to_be_bytes()); // standard query, recursion desired
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT = 1
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT = 0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT = 0
    pkt.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT = 0
    for label in clean.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0); // root label
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QTYPE = A
    pkt.extend_from_slice(&1u16.to_be_bytes()); // QCLASS = IN
    Some(pkt)
}

async fn resolve_via_public_dns(hostname: &str, timeout_ms: u64) -> bool {
    let tx_id: u16 = rand::rng().random_range(1..=u16::MAX);
    let Some(query) = build_dns_a_query(hostname, tx_id) else {
        return false;
    };
    let servers = ["1.1.1.1:53", "1.0.0.1:53", "8.8.8.8:53"];
    let per_server = Duration::from_millis((timeout_ms / servers.len() as u64).max(400));
    for server in servers {
        let Ok(sock) = tokio::net::UdpSocket::bind("0.0.0.0:0").await else {
            continue;
        };
        if sock.connect(server).await.is_err() {
            continue;
        }
        if sock.send(&query).await.is_err() {
            continue;
        }
        let mut buf = [0u8; 512];
        if let Ok(Ok(n)) = tokio::time::timeout(per_server, sock.recv(&mut buf)).await {
            if n >= 12 {
                let resp_id = u16::from_be_bytes([buf[0], buf[1]]);
                let rcode = buf[3] & 0x0f;
                let ancount = u16::from_be_bytes([buf[6], buf[7]]);
                if resp_id == tx_id && rcode == 0 && ancount > 0 {
                    return true;
                }
            }
        }
    }
    false
}

/// `resolveDns(hostname, timeoutMs)` from `shared/dnsResolver.js`.
/// Tries public DNS (`1.1.1.1` / `1.0.0.1` / `8.8.8.8`) first to bypass OS NXDOMAIN caches,
/// then falls back to OS resolver (`*.ts.net`, split DNS).
async fn resolve_dns(hostname: &str, timeout_ms: u64) -> bool {
    if resolve_via_public_dns(hostname, timeout_ms).await {
        return true;
    }
    tokio::time::timeout(
        Duration::from_millis(timeout_ms),
        tokio::net::lookup_host((hostname, 443)),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some_and(|mut addrs| addrs.next().is_some())
}

/// Lightweight cross-platform default-route IPv4 fingerprint (zero packets sent).
fn get_network_fingerprint() -> String {
    let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") else {
        return String::new();
    };
    if sock.connect(INTERNET_CHECK_ADDR).is_err() {
        return String::new();
    }
    sock.local_addr()
        .map(|addr| addr.ip().to_string())
        .unwrap_or_default()
}

fn invalidate_tunnel_status_cache() {
    if let Ok(mut cache) = TUNNEL_STATUS_CACHE.lock() {
        cache.value = None;
        cache.fetched_at_ms = 0;
    }
}

fn effective_gateway_port(state: &AppState) -> u16 {
    if state.config.port == 0 {
        crate::config::DEFAULT_PORT
    } else {
        state.config.port
    }
}

// ── Cloudflare Quick Tunnel (`cloudflare/*`) ─────────────────────────────────

/// Map `(os, arch)` to the exact GitHub release download URL from `cloudflare/cloudflared.js`.
fn cloudflared_download_url_for(os: &str, arch: &str) -> Result<String, String> {
    let binary = match os {
        "macos" | "darwin" => match arch {
            "aarch64" | "arm64" => "cloudflared-darwin-arm64.tgz",
            _ => "cloudflared-darwin-amd64.tgz",
        },
        "windows" | "win32" => match arch {
            "x86_64" | "x64" => "cloudflared-windows-amd64.exe",
            _ => "cloudflared-windows-386.exe",
        },
        "linux" => match arch {
            "aarch64" | "arm64" => "cloudflared-linux-arm64",
            _ => "cloudflared-linux-amd64",
        },
        other => return Err(format!("Unsupported platform: {other}")),
    };
    Ok(format!("{CLOUDFLARED_GITHUB_BASE}/{binary}"))
}

fn cloudflared_managed_bin_path(data_dir: &FsPath) -> PathBuf {
    let name = if cfg!(windows) {
        "cloudflared.exe"
    } else {
        "cloudflared"
    };
    data_dir.join("bin").join(name)
}

fn is_valid_cloudflared_binary(path: &FsPath) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if meta.len() < MIN_CLOUDFLARED_BINARY_SIZE {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if std::io::Read::read_exact(&mut file, &mut magic).is_err() {
        return false;
    }
    if cfg!(windows) {
        magic[0] == 0x4d && magic[1] == 0x5a
    } else if cfg!(target_os = "macos") {
        magic == [0xcf, 0xfa, 0xed, 0xfe]
            || magic == [0xce, 0xfa, 0xed, 0xfe]
            || magic == [0xca, 0xfe, 0xba, 0xbe]
    } else {
        magic == [0x7f, 0x45, 0x4c, 0x46]
    }
}

fn set_download_status(downloading: bool, progress: u8, error: Option<String>) {
    if let Ok(mut dl) = DOWNLOAD_STATUS.lock() {
        dl.downloading = downloading;
        dl.progress = progress;
        dl.error = error;
    }
}

fn get_download_status_json() -> Value {
    let dl = DOWNLOAD_STATUS
        .lock()
        .ok()
        .map(|g| g.clone())
        .unwrap_or_default();
    json!({
        "downloading": dl.downloading,
        "progress": dl.progress,
        "error": dl.error,
    })
}

/// Locate `cloudflared` in `<data_dir>/bin/cloudflared[.exe]` or PATH; download official release
/// binary on demand while updating `DOWNLOAD_STATUS`.
async fn ensure_cloudflared(data_dir: &FsPath, http: &HttpClients) -> Result<PathBuf, String> {
    let _guard = CLOUDFLARED_DOWNLOAD_LOCK.lock().await;
    let bin_dir = data_dir.join("bin");
    std::fs::create_dir_all(&bin_dir)
        .map_err(|e| format!("Failed to create bin directory: {e}"))?;
    let bin_path = cloudflared_managed_bin_path(data_dir);

    // Clean up incomplete downloads from previous runs
    let tmp_path = bin_dir.join(if cfg!(windows) {
        "cloudflared.exe.tmp"
    } else {
        "cloudflared.tmp"
    });
    let tgz_tmp = bin_dir.join("cloudflared.tgz.tmp");
    let _ = std::fs::remove_file(&tmp_path);
    let _ = std::fs::remove_file(&tgz_tmp);

    if bin_path.exists() {
        if is_valid_cloudflared_binary(&bin_path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755));
            }
            return Ok(bin_path);
        }
        tracing::warn!(path = %bin_path.display(), "Invalid cloudflared binary detected, re-downloading");
        let _ = std::fs::remove_file(&bin_path);
    }

    // Check PATH before downloading
    if let Ok(Some(sys_bin)) = tokio::task::spawn_blocking(|| which_binary("cloudflared")).await {
        let candidate = PathBuf::from(&sys_bin);
        if candidate.exists() {
            return Ok(candidate);
        }
    }

    let url = cloudflared_download_url_for(std::env::consts::OS, std::env::consts::ARCH)?;
    let is_archive = url.ends_with(".tgz");
    let download_dest = if is_archive { tgz_tmp } else { tmp_path };

    set_download_status(true, 0, None);

    let download_res: Result<(), String> = async {
        let client = http.client_for(&url, None)?;
        let resp = tokio::time::timeout(Duration::from_secs(60), client.get(&url).send())
            .await
            .map_err(|_| "cloudflared download timed out".to_string())?
            .map_err(|e| format!("cloudflared download request failed: {e}"))?;

        if !resp.status().is_success() {
            return Err(format!(
                "Download failed with status {}",
                resp.status().as_u16()
            ));
        }

        let total_bytes = resp.content_length().unwrap_or(0);
        let mut received_bytes: u64 = 0;
        let mut out_file = tokio::fs::File::create(&download_dest)
            .await
            .map_err(|e| format!("Failed to create cloudflared temp file: {e}"))?;

        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res.map_err(|e| format!("Download stream error: {e}"))?;
            out_file
                .write_all(&chunk)
                .await
                .map_err(|e| format!("Failed writing cloudflared binary: {e}"))?;
            received_bytes = received_bytes.saturating_add(chunk.len() as u64);
            if let Some(pct) = received_bytes
                .saturating_mul(100)
                .checked_div(total_bytes)
                .map(|p| p.min(100) as u8)
            {
                set_download_status(true, pct, None);
            }
        }
        out_file
            .flush()
            .await
            .map_err(|e| format!("Failed flushing cloudflared binary: {e}"))?;
        drop(out_file);

        if is_archive {
            let status = new_tokio_cmd("tar")
                .args([
                    "-xzf",
                    &download_dest.to_string_lossy(),
                    "-C",
                    &bin_dir.to_string_lossy(),
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .output()
                .await
                .map_err(|e| format!("Failed to extract cloudflared archive: {e}"))?;
            let _ = std::fs::remove_file(&download_dest);
            if !status.status.success() {
                let stderr = String::from_utf8_lossy(&status.stderr).trim().to_string();
                return Err(format!("Failed to extract cloudflared archive: {stderr}"));
            }
        } else {
            std::fs::rename(&download_dest, &bin_path)
                .map_err(|e| format!("Failed to finalize cloudflared binary: {e}"))?;
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&bin_path, std::fs::Permissions::from_mode(0o755));
        }

        if !bin_path.exists() {
            return Err("cloudflared binary missing after download".to_string());
        }
        Ok(())
    }
    .await;

    match download_res {
        Ok(()) => {
            set_download_status(false, 100, None);
            Ok(bin_path)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&download_dest);
            set_download_status(false, 0, Some(e.clone()));
            Err(e)
        }
    }
}

/// Extract the latest quick-tunnel URL from `cloudflared` logs (`cloudflare/cloudflared.js:313-327`),
/// ignoring `api.trycloudflare.com`.
fn parse_quick_tunnel_url(text: &str) -> Option<String> {
    let re = CLOUDFLARED_URL_RE.as_ref()?;
    let mut last_match: Option<String> = None;
    for caps in re.captures_iter(text) {
        if let Some(host) = caps.get(1).map(|m| m.as_str()) {
            if host.eq_ignore_ascii_case("api") {
                continue;
            }
            last_match = Some(format!(
                "https://{}.trycloudflare.com",
                host.to_ascii_lowercase()
            ));
        }
    }
    last_match
}

fn tunnel_worker_url() -> String {
    std::env::var("TUNNEL_WORKER_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_TUNNEL_WORKER_URL.to_string())
}

/// `registerTunnelUrl(shortId, tunnelUrl)` from `cloudflare/manager.js:22-28`.
async fn register_tunnel_url(
    http: &HttpClients,
    short_id: &str,
    tunnel_url: &str,
) -> Result<String, String> {
    let worker = tunnel_worker_url();
    let endpoint = format!("{}/api/tunnel/register", worker.trim_end_matches('/'));
    let client = http.client_for(&endpoint, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .json(&json!({ "shortId": short_id, "tunnelUrl": tunnel_url }))
            .send(),
    )
    .await
    .map_err(|_| "Tunnel registration timed out".to_string())?
    .map_err(|e| format!("Tunnel registration failed: {e}"))?;

    let status = resp.status();
    let body_text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        tracing::warn!(
            status = status.as_u16(),
            body = %body_text.chars().take(200).collect::<String>(),
            "Tunnel worker register returned non-2xx"
        );
    }
    if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
        if let Some(public_url) = v
            .get("publicUrl")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            return Ok(public_url.trim().to_string());
        }
    }
    Ok(public_url_for_short_id(short_id))
}

async fn probe_url_alive(
    http: &HttpClients,
    url: &str,
    dns_timeout_ms: u64,
    fetch_timeout_ms: u64,
) -> bool {
    if url.is_empty() {
        return false;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let Some(hostname) = parsed.host_str() else {
        return false;
    };
    if !resolve_dns(hostname, dns_timeout_ms).await {
        return false;
    }
    let health_url = format!("{}/api/health", url.trim_end_matches('/'));
    let Ok(client) = http.client_for(&health_url, None) else {
        return false;
    };
    tokio::time::timeout(
        Duration::from_millis(fetch_timeout_ms),
        client.get(&health_url).send(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some_and(|r| r.status().is_success())
}

async fn probe_cf_url_alive(http: &HttpClients, url: &str) -> bool {
    probe_url_alive(http, url, CF_DNS_TIMEOUT_MS, CF_FETCH_TIMEOUT_MS).await
}

async fn wait_for_health_url(
    http: &HttpClients,
    url: &str,
    cancel_token: &Arc<AtomicBool>,
    timeout_ms: u64,
    interval_ms: u64,
    dns_timeout_ms: u64,
    fetch_timeout_ms: u64,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if cancel_token.load(Ordering::Acquire) {
            return Err("cancelled".to_string());
        }
        if probe_url_alive(http, url, dns_timeout_ms, fetch_timeout_ms).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(interval_ms)).await;
    }
    Err(format!("Health check timeout after {timeout_ms}ms"))
}

fn kill_cloudflared_by_port(port: u16) {
    if port == 0 {
        return;
    }
    #[cfg(windows)]
    {
        let ps_cmd = format!(
            "Get-CimInstance Win32_Process -Filter \"Name='cloudflared.exe'\" | Where-Object {{ $_.CommandLine -match ':{port}(\\D|$)' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}"
        );
        let _ = new_std_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                &ps_cmd,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        let pattern = format!("cloudflared.*:{port}([^0-9]|$)");
        let _ = new_std_cmd("pkill")
            .args(["-f", &pattern])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

async fn kill_cloudflared(data_dir: &FsPath, local_port: Option<u16>) {
    let (kill_tx, active_pid) = TUNNEL_SVC
        .lock()
        .ok()
        .map(|mut g| {
            g.running_in_mem = false;
            (g.kill_tx.take(), g.active_pid.take())
        })
        .unwrap_or((None, None));

    if let Some(tx) = kill_tx {
        let _ = tx.send(());
    }

    let file_pid = load_cloudflared_pid(data_dir);
    let state_pid = load_tunnel_state_file(data_dir).and_then(|s| s.pid);
    clear_cloudflared_pid(data_dir, None);

    let pids: Vec<u32> = [active_pid, file_pid, state_pid]
        .into_iter()
        .flatten()
        .collect();
    let _ = tokio::task::spawn_blocking(move || {
        for pid in pids {
            terminate_pid(pid, false);
        }
        if let Some(port) = local_port {
            kill_cloudflared_by_port(port);
        }
    })
    .await;
}

async fn is_cloudflared_running(data_dir: &FsPath) -> bool {
    let in_mem = TUNNEL_SVC
        .lock()
        .ok()
        .is_some_and(|g| g.running_in_mem && g.active_pid.is_some());
    if in_mem {
        return true;
    }
    let pid = load_cloudflared_pid(data_dir)
        .or_else(|| load_tunnel_state_file(data_dir).and_then(|s| s.pid));
    let Some(pid) = pid else {
        return false;
    };
    tokio::task::spawn_blocking(move || is_pid_alive(pid))
        .await
        .unwrap_or(false)
}

fn quick_tunnel_protocol() -> String {
    let raw = std::env::var("TUNNEL_TRANSPORT_PROTOCOL")
        .ok()
        .or_else(|| std::env::var("CLOUDFLARED_PROTOCOL").ok())
        .unwrap_or_else(|| DEFAULT_QUICK_TUNNEL_PROTOCOL.to_string())
        .trim()
        .to_ascii_lowercase();
    match raw.as_str() {
        "http2" | "quic" | "auto" => raw,
        _ => DEFAULT_QUICK_TUNNEL_PROTOCOL.to_string(),
    }
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(total - max_chars).collect()
    }
}

/// Spawn `cloudflared tunnel --url http://127.0.0.1:<port> ...`, wait for the real
/// `https://<slug>.trycloudflare.com` URL, monitor URL changes and unexpected exits.
async fn spawn_quick_tunnel(
    state: AppState,
    local_port: u16,
    short_id: String,
    cancel_token: Arc<AtomicBool>,
) -> Result<(u32, String), String> {
    let binary_path = ensure_cloudflared(&state.config.data_dir, &state.http).await?;
    if cancel_token.load(Ordering::Acquire) {
        return Err("tunnel cancelled".to_string());
    }

    let config_dir =
        std::env::temp_dir().join(format!("cloudflared-quick-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&config_dir)
        .map_err(|e| format!("Failed to create cloudflared temp config dir: {e}"))?;
    let config_path = config_dir.join("config.yml");
    std::fs::write(&config_path, "# quick-tunnel config placeholder\n")
        .map_err(|e| format!("Failed to write cloudflared placeholder config: {e}"))?;

    let target = format!("http://127.0.0.1:{local_port}");
    let protocol = quick_tunnel_protocol();

    let mut child = new_tokio_cmd(&binary_path.to_string_lossy())
        .args([
            "tunnel",
            "--url",
            &target,
            "--config",
            &config_path.to_string_lossy(),
            "--no-autoupdate",
            "--retries",
            "99",
        ])
        .current_dir(std::env::temp_dir())
        .env("TUNNEL_TRANSPORT_PROTOCOL", &protocol)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&config_dir);
            format!("Failed to spawn cloudflared: {e}")
        })?;

    let pid = child.id().unwrap_or(0);
    if pid > 0 {
        save_cloudflared_pid(&state.config.data_dir, pid);
    }

    let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
    if let Ok(mut svc) = TUNNEL_SVC.lock() {
        svc.active_pid = (pid > 0).then_some(pid);
        svc.kill_tx = Some(kill_tx);
        svc.running_in_mem = true;
    }

    let (line_tx, mut line_rx) = mpsc::channel::<String>(256);
    if let Some(stdout) = child.stdout.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx = line_tx.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                if tx.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(line_tx);

    let (initial_tx, initial_rx) = oneshot::channel::<Result<String, String>>();
    let sup_state = state.clone();
    let sup_short_id = short_id.clone();
    let sup_cancel = cancel_token.clone();

    tokio::spawn(async move {
        let mut initial_tx = Some(initial_tx);
        let mut log_tail = String::new();
        let mut last_url: Option<String> = None;
        let mut connected = false;
        let mut intentional = false;

        loop {
            tokio::select! {
                _ = &mut kill_rx => {
                    intentional = true;
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    if let Some(tx) = initial_tx.take() {
                        let _ = tx.send(Err("cloudflared killed".to_string()));
                    }
                    break;
                }
                maybe_line = line_rx.recv() => {
                    let Some(line) = maybe_line else {
                        // Both stdout & stderr closed; wait for child exit next.
                        let status = child.wait().await;
                        let code = status.ok().and_then(|s| s.code());
                        if let Some(tx) = initial_tx.take() {
                            let msg = format_cloudflared_exit_error(code, local_port, &log_tail);
                            let _ = tx.send(Err(msg));
                        }
                        break;
                    };
                    log_tail.push_str(&line);
                    log_tail.push('\n');
                    if log_tail.len() > 8000 {
                        log_tail = tail_chars(&log_tail, 4000);
                    }
                    if let Some(found_url) = parse_quick_tunnel_url(&line) {
                        if !connected {
                            connected = true;
                            last_url = Some(found_url.clone());
                            let _ = std::fs::remove_dir_all(&config_dir);
                            tracing::info!(tunnel_url = %found_url, "cloudflared quick tunnel URL acquired");
                            if let Some(tx) = initial_tx.take() {
                                let _ = tx.send(Ok(found_url));
                            }
                        } else if last_url.as_deref() != Some(found_url.as_str()) {
                            last_url = Some(found_url.clone());
                            if !sup_cancel.load(Ordering::Acquire) {
                                tracing::info!(tunnel_url = %found_url, "cloudflared quick tunnel URL rotated");
                                let re_state = sup_state.clone();
                                let re_short = sup_short_id.clone();
                                let re_url = found_url.clone();
                                tokio::spawn(async move {
                                    let public_url = register_tunnel_url(&re_state.http, &re_short, &re_url)
                                        .await
                                        .unwrap_or_else(|_| public_url_for_short_id(&re_short));
                                    let _ = save_tunnel_state_file(
                                        &re_state.config.data_dir,
                                        &TunnelStateFile {
                                            short_id: re_short,
                                            tunnel_url: Some(re_url.clone()),
                                            public_url: Some(public_url),
                                            pid: (pid > 0).then_some(pid),
                                            updated_at: Some(chrono::Utc::now().to_rfc3339()),
                                        },
                                    );
                                    let mut patch = Map::new();
                                    patch.insert("tunnelEnabled".into(), json!(true));
                                    patch.insert("tunnelUrl".into(), json!(re_url));
                                    let _ = re_state.db.update_settings(patch).await;
                                    invalidate_tunnel_status_cache();
                                });
                            }
                        }
                    }
                }
                status_res = child.wait() => {
                    let code = status_res.ok().and_then(|s| s.code());
                    if let Some(tx) = initial_tx.take() {
                        let msg = format_cloudflared_exit_error(code, local_port, &log_tail);
                        let _ = tx.send(Err(msg));
                    }
                    break;
                }
            }
        }

        let _ = std::fs::remove_dir_all(&config_dir);
        clear_cloudflared_pid(&sup_state.config.data_dir, (pid > 0).then_some(pid));
        let manually_disabled = TUNNEL_SVC
            .lock()
            .ok()
            .map(|mut svc| {
                if svc.active_pid == Some(pid) {
                    svc.active_pid = None;
                    svc.kill_tx = None;
                    svc.running_in_mem = false;
                }
                svc.manually_disabled
            })
            .unwrap_or(false);
        invalidate_tunnel_status_cache();

        if connected
            && !intentional
            && !manually_disabled
            && !sup_cancel.load(Ordering::Acquire)
            && !SHUTDOWN_REQUESTED.load(Ordering::Acquire)
        {
            tracing::warn!("cloudflared exited unexpectedly, scheduling respawn");
            let restart_state = sup_state.clone();
            tokio::spawn(async move {
                safe_restart_tunnel(restart_state, "unexpected-exit").await;
            });
        }
    });

    match tokio::time::timeout(Duration::from_millis(CF_SPAWN_TIMEOUT_MS), initial_rx).await {
        Ok(Ok(Ok(url))) => Ok((pid, url)),
        Ok(Ok(Err(e))) => Err(e),
        Ok(Err(_)) => Err("cloudflared supervisor closed unexpectedly".to_string()),
        Err(_) => {
            kill_cloudflared(&state.config.data_dir, Some(local_port)).await;
            Err("Quick tunnel timed out after 90s waiting for trycloudflare.com URL".to_string())
        }
    }
}

fn format_cloudflared_exit_error(code: Option<i32>, local_port: u16, log_tail: &str) -> String {
    let trimmed = tail_chars(log_tail, 600);
    let tail = if trimmed.trim().is_empty() {
        "(empty)"
    } else {
        trimmed.trim()
    };
    match code {
        Some(1) => format!(
            "cloudflared quick tunnel exited (code 1). Common causes: (1) outbound port 7844 (TCP/UDP) blocked, (2) TryCloudflare service issue, (3) cannot reach 127.0.0.1:{local_port}, (4) protocol (http2/quic) blocked by network. Last log: {tail}"
        ),
        Some(2) => format!("cloudflared exited (code 2). Bad arguments. Last log: {tail}"),
        Some(c) => format!("cloudflared exited (code {c}). Last log: {tail}"),
        None => format!("cloudflared exited unexpectedly. Last log: {tail}"),
    }
}

struct TunnelSpawnGuard;
impl Drop for TunnelSpawnGuard {
    fn drop(&mut self) {
        if let Ok(mut svc) = TUNNEL_SVC.lock() {
            svc.spawn_in_progress = false;
        }
    }
}

struct TailscaleSpawnGuard;
impl Drop for TailscaleSpawnGuard {
    fn drop(&mut self) {
        if let Ok(mut svc) = TAILSCALE_SVC.lock() {
            svc.spawn_in_progress = false;
        }
    }
}

struct TunnelEnableOutcome {
    tunnel_url: String,
    short_id: String,
    public_url: String,
    already_running: bool,
}

async fn enable_tunnel_core(state: &AppState) -> Result<TunnelEnableOutcome, String> {
    let local_port = effective_gateway_port(state);
    let cancel_token = Arc::new(AtomicBool::new(false));
    if let Ok(mut svc) = TUNNEL_SVC.lock() {
        svc.cancel_token = cancel_token.clone();
        svc.manually_disabled = false;
        svc.active_local_port = Some(local_port);
        svc.spawn_in_progress = true;
    }
    let _guard = TunnelSpawnGuard;

    // Reuse existing live tunnel only if both direct + public URLs pass health probe
    if is_cloudflared_running(&state.config.data_dir).await {
        if let Some(existing) = load_tunnel_state_file(&state.config.data_dir) {
            if let Some(existing_url) = existing.tunnel_url.filter(|u| !u.is_empty()) {
                if !existing.short_id.is_empty() {
                    let public_url = existing
                        .public_url
                        .filter(|u| !u.is_empty())
                        .unwrap_or_else(|| public_url_for_short_id(&existing.short_id));
                    let (direct_ok, public_ok) = tokio::join!(
                        probe_cf_url_alive(&state.http, &existing_url),
                        probe_cf_url_alive(&state.http, &public_url),
                    );
                    if direct_ok && public_ok {
                        return Ok(TunnelEnableOutcome {
                            tunnel_url: existing_url,
                            short_id: existing.short_id,
                            public_url,
                            already_running: true,
                        });
                    }
                }
            }
        }
    }

    kill_cloudflared(&state.config.data_dir, Some(local_port)).await;
    if cancel_token.load(Ordering::Acquire) {
        return Err("tunnel cancelled".to_string());
    }

    let short_id = load_tunnel_state_file(&state.config.data_dir)
        .map(|s| s.short_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_short_id);

    let (pid, tunnel_url) = spawn_quick_tunnel(
        state.clone(),
        local_port,
        short_id.clone(),
        cancel_token.clone(),
    )
    .await?;

    if cancel_token.load(Ordering::Acquire) {
        kill_cloudflared(&state.config.data_dir, Some(local_port)).await;
        return Err("tunnel cancelled".to_string());
    }

    let public_url = register_tunnel_url(&state.http, &short_id, &tunnel_url).await?;
    let state_doc = TunnelStateFile {
        short_id: short_id.clone(),
        tunnel_url: Some(tunnel_url.clone()),
        public_url: Some(public_url.clone()),
        pid: (pid > 0).then_some(pid),
        updated_at: Some(chrono::Utc::now().to_rfc3339()),
    };
    save_tunnel_state_file(&state.config.data_dir, &state_doc)
        .map_err(|e| format!("Failed saving tunnel state: {e}"))?;

    let mut patch = Map::new();
    patch.insert("tunnelEnabled".into(), json!(true));
    patch.insert("tunnelUrl".into(), json!(tunnel_url));
    let _ = state.db.update_settings(patch).await;
    invalidate_tunnel_status_cache();

    tracing::info!(
        short_id = %short_id,
        public_url = %public_url,
        tunnel_url = %tunnel_url,
        "Cloudflare tunnel registered"
    );

    // Verify publicUrl first (worker route is reliable; direct *.trycloudflare.com DNS may lag)
    wait_for_health_url(
        &state.http,
        &public_url,
        &cancel_token,
        CF_HEALTH_TIMEOUT_MS,
        CF_HEALTH_INTERVAL_MS,
        CF_DNS_TIMEOUT_MS,
        CF_FETCH_TIMEOUT_MS,
    )
    .await?;

    // Direct URL probe is best-effort
    if !probe_cf_url_alive(&state.http, &tunnel_url).await {
        tracing::warn!(tunnel_url = %tunnel_url, "Direct trycloudflare URL not reachable yet; continuing via publicUrl");
    }

    Ok(TunnelEnableOutcome {
        tunnel_url,
        short_id,
        public_url,
        already_running: false,
    })
}

async fn disable_tunnel_core(state: &AppState) {
    let active_port = TUNNEL_SVC.lock().ok().and_then(|mut svc| {
        svc.cancel_token.store(true, Ordering::Release);
        svc.manually_disabled = true;
        svc.spawn_in_progress = false;
        svc.active_local_port.take()
    });

    kill_cloudflared(&state.config.data_dir, active_port).await;
    clear_cloudflared_pid(&state.config.data_dir, None);

    if let Some(existing) = load_tunnel_state_file(&state.config.data_dir) {
        let preserved = TunnelStateFile {
            short_id: existing.short_id.clone(),
            tunnel_url: None,
            public_url: (!existing.short_id.is_empty())
                .then(|| public_url_for_short_id(&existing.short_id)),
            pid: None,
            updated_at: Some(chrono::Utc::now().to_rfc3339()),
        };
        let _ = save_tunnel_state_file(&state.config.data_dir, &preserved);
    }

    let mut patch = Map::new();
    patch.insert("tunnelEnabled".into(), json!(false));
    patch.insert("tunnelUrl".into(), json!(""));
    let _ = state.db.update_settings(patch).await;
    invalidate_tunnel_status_cache();
}

// ── Tailscale Funnel (`tailscale/*`) ─────────────────────────────────────────

fn decrypt_mitm_sudo_password(data_dir: &FsPath, stored: &str) -> Option<String> {
    let mut parts = stored.split(':');
    let iv_hex = parts.next()?;
    let tag_hex = parts.next()?;
    let data_hex = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let iv_bytes = hex::decode(iv_hex).ok()?;
    let tag_bytes = hex::decode(tag_hex).ok()?;
    let cipher_bytes = hex::decode(data_hex).ok()?;
    let nonce_arr: [u8; 12] = iv_bytes.try_into().ok()?;

    let raw_machine = std::fs::read_to_string(data_dir.join("machine-id"))
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let mut key_candidates: Vec<[u8; 32]> = Vec::new();
    if !raw_machine.is_empty() {
        let mut h = Sha256::new();
        h.update(raw_machine.as_bytes());
        h.update(MITM_PWD_ENCRYPT_SALT.as_bytes());
        key_candidates.push(h.finalize().into());
    }
    let mut h_fallback = Sha256::new();
    h_fallback.update(MITM_PWD_ENCRYPT_SALT.as_bytes());
    key_candidates.push(h_fallback.finalize().into());

    for key_bytes in key_candidates {
        let Ok(unbound) = UnboundKey::new(&AES_256_GCM, &key_bytes) else {
            continue;
        };
        let key = LessSafeKey::new(unbound);
        let nonce = Nonce::assume_unique_for_key(nonce_arr);
        let mut in_out = Vec::with_capacity(cipher_bytes.len() + tag_bytes.len());
        in_out.extend_from_slice(&cipher_bytes);
        in_out.extend_from_slice(&tag_bytes);
        if let Ok(plain) = key.open_in_place(nonce, Aad::empty(), &mut in_out) {
            if let Ok(text) = String::from_utf8(plain.to_vec()) {
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

async fn resolve_sudo_password(state: &AppState, provided: Option<&str>) -> Option<String> {
    if let Some(pwd) = provided.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(mut g) = TS_CACHED_SUDO_PASSWORD.lock() {
            *g = Some(Secret::new(pwd.to_string()));
        }
        return Some(pwd.to_string());
    }
    if let Some(cached) = TS_CACHED_SUDO_PASSWORD
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.expose().to_string()))
        .filter(|s| !s.is_empty())
    {
        return Some(cached);
    }
    let settings = state.db.get_settings().await.unwrap_or_default();
    let encrypted = settings
        .str_key("mitmSudoEncrypted")
        .filter(|s| !s.is_empty())?;
    decrypt_mitm_sudo_password(&state.config.data_dir, encrypted)
}

async fn has_cached_sudo_password(state: &AppState) -> bool {
    if TS_CACHED_SUDO_PASSWORD
        .lock()
        .ok()
        .is_some_and(|g| g.is_some())
    {
        return true;
    }
    let settings = state.db.get_settings().await.unwrap_or_default();
    settings
        .str_key("mitmSudoEncrypted")
        .is_some_and(|s| !s.is_empty())
}

fn get_tailscale_bin(data_dir: &FsPath) -> Option<String> {
    let managed = data_dir.join("bin").join(if cfg!(windows) {
        "tailscale.exe"
    } else {
        "tailscale"
    });
    if managed.exists() {
        return Some(managed.to_string_lossy().to_string());
    }
    if let Some(found) = which_binary("tailscale") {
        return Some(found);
    }
    #[cfg(windows)]
    {
        if FsPath::new(WINDOWS_TAILSCALE_BIN).exists() {
            return Some(WINDOWS_TAILSCALE_BIN.to_string());
        }
    }
    #[cfg(unix)]
    {
        for cand in UNIX_TAILSCALE_CANDIDATES {
            if FsPath::new(cand).exists() {
                return Some((*cand).to_string());
            }
        }
    }
    None
}

fn tailscale_socket_args(data_dir: &FsPath) -> Vec<String> {
    #[cfg(unix)]
    {
        vec![
            "--socket".to_string(),
            tailscale_socket_path(data_dir)
                .to_string_lossy()
                .to_string(),
        ]
    }
    #[cfg(not(unix))]
    {
        let _ = data_dir;
        Vec::new()
    }
}

async fn run_tailscale_cmd(
    bin: &str,
    args: &[String],
    timeout_ms: u64,
) -> Result<std::process::Output, String> {
    let mut cmd = new_tokio_cmd(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        cmd.env("PATH", extended_unix_path());
    }
    tokio::time::timeout(Duration::from_millis(timeout_ms), cmd.output())
        .await
        .map_err(|_| format!("tailscale command timed out after {timeout_ms}ms"))?
        .map_err(|e| format!("Failed running tailscale: {e}"))
}

async fn probe_tailscale_status_json(
    bin: &str,
    socket_args: &[String],
    timeout_ms: u64,
) -> Option<Value> {
    let mut args = socket_args.to_vec();
    args.push("status".to_string());
    args.push("--json".to_string());
    let out = run_tailscale_cmd(bin, &args, timeout_ms).await.ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice::<Value>(&out.stdout).ok()
}

/// Probe `status --json` over custom socket first, then system socket on Unix.
async fn probe_tailscale_status_dual(
    data_dir: &FsPath,
    bin: &str,
    timeout_ms: u64,
) -> Option<Value> {
    let custom = tailscale_socket_args(data_dir);
    if let Some(v) = probe_tailscale_status_json(bin, &custom, timeout_ms).await {
        return Some(v);
    }
    #[cfg(unix)]
    {
        if FsPath::new(SYSTEM_TAILSCALE_SOCKET).exists() {
            let sys = vec!["--socket".to_string(), SYSTEM_TAILSCALE_SOCKET.to_string()];
            if let Some(v) = probe_tailscale_status_json(bin, &sys, timeout_ms).await {
                return Some(v);
            }
        }
    }
    None
}

fn is_status_json_logged_in(status: &Value) -> bool {
    let backend_ok = status.get("BackendState").and_then(Value::as_str) == Some("Running");
    let self_online = status
        .get("Self")
        .and_then(|s| s.get("Online"))
        .and_then(Value::as_bool)
        == Some(true);
    backend_ok && self_online
}

fn dns_name_from_status_json(status: &Value) -> Option<String> {
    status
        .get("Self")
        .and_then(|s| s.get("DNSName"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty())
}

async fn is_tailscale_logged_in_strict(data_dir: &FsPath) -> bool {
    let data_dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&data_dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let custom = tailscale_socket_args(data_dir);
    let logged_in = probe_tailscale_status_json(&bin, &custom, 5_000)
        .await
        .is_some_and(|v| is_status_json_logged_in(&v));
    if let Ok(mut svc) = TAILSCALE_SVC.lock() {
        svc.logged_in_cache = (logged_in, now_epoch_ms());
    }
    logged_in
}

async fn is_tailscale_logged_in_cached(data_dir: &FsPath) -> bool {
    let now = now_epoch_ms();
    if let Ok(svc) = TAILSCALE_SVC.lock() {
        let (val, fetched) = svc.logged_in_cache;
        if fetched > 0 && now.saturating_sub(fetched) <= TS_PROBE_TTL_MS {
            return val;
        }
    }
    let data_dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&data_dir_owned))
        .await
        .ok()
        .flatten()
    else {
        if let Ok(mut svc) = TAILSCALE_SVC.lock() {
            svc.logged_in_cache = (false, now);
        }
        return false;
    };
    let logged_in = probe_tailscale_status_dual(data_dir, &bin, TS_PROBE_TIMEOUT_MS)
        .await
        .is_some_and(|v| is_status_json_logged_in(&v));
    if let Ok(mut svc) = TAILSCALE_SVC.lock() {
        svc.logged_in_cache = (logged_in, now_epoch_ms());
    }
    logged_in
}

async fn probe_funnel_active(bin: &str, socket_args: &[String], timeout_ms: u64) -> bool {
    let mut args = socket_args.to_vec();
    args.push("funnel".to_string());
    args.push("status".to_string());
    args.push("--json".to_string());
    let Ok(out) = run_tailscale_cmd(bin, &args, timeout_ms).await else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    serde_json::from_slice::<Value>(&out.stdout)
        .ok()
        .and_then(|v| v.get("AllowFunnel").and_then(Value::as_object).cloned())
        .is_some_and(|map| !map.is_empty())
}

async fn is_tailscale_running_strict(data_dir: &FsPath) -> bool {
    let data_dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&data_dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return false;
    };
    let custom = tailscale_socket_args(data_dir);
    let running = probe_funnel_active(&bin, &custom, TS_PROBE_TIMEOUT_MS).await;
    if let Ok(mut svc) = TAILSCALE_SVC.lock() {
        svc.running_cache = (running, now_epoch_ms());
    }
    running
}

async fn is_tailscale_running_cached(data_dir: &FsPath) -> bool {
    let now = now_epoch_ms();
    if let Ok(svc) = TAILSCALE_SVC.lock() {
        let (val, fetched) = svc.running_cache;
        if fetched > 0 && now.saturating_sub(fetched) <= TS_PROBE_TTL_MS {
            return val;
        }
    }
    is_tailscale_running_strict(data_dir).await
}

async fn get_actual_funnel_url(data_dir: &FsPath) -> Option<String> {
    let data_dir_owned = data_dir.to_path_buf();
    let bin = tokio::task::spawn_blocking(move || get_tailscale_bin(&data_dir_owned))
        .await
        .ok()
        .flatten()?;
    let custom = tailscale_socket_args(data_dir);
    let status = probe_tailscale_status_json(&bin, &custom, 5_000).await?;
    let dns_name = dns_name_from_status_json(&status)?;
    Some(format!("https://{dns_name}"))
}

async fn get_auth_url_from_status(data_dir: &FsPath, bin: &str) -> Option<String> {
    let custom = tailscale_socket_args(data_dir);
    let status = probe_tailscale_status_json(bin, &custom, 2_000).await?;
    status
        .get("AuthURL")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Parse interactive Tailscale login URL (`https://login.tailscale.com/a/...`) from CLI output.
fn parse_tailscale_auth_url(text: &str) -> Option<String> {
    if let Some(re) = TS_AUTH_URL_RE.as_ref() {
        if let Some(m) = re.find(text) {
            return Some(m.as_str().to_string());
        }
    }
    None
}

/// Detect `"Funnel is not enabled"` and extract the admin enablement URL from CLI output.
fn parse_tailscale_funnel_enable_url(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("funnel is not enabled") && !lower.contains("funnel not enabled") {
        return None;
    }
    TS_ENABLE_URL_RE
        .as_ref()
        .and_then(|re| re.find(text))
        .map(|m| m.as_str().trim_end_matches(['.', ',', ')']).to_string())
}

#[cfg(unix)]
fn is_daemon_tun_mode(data_dir: &FsPath) -> Option<bool> {
    let sock = tailscale_socket_path(data_dir)
        .to_string_lossy()
        .to_string();
    let pattern = format!("tailscaled.*{sock}");
    let out = new_std_cmd("pgrep")
        .args(["-af", &pattern])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(!text.contains("--tun=userspace-networking"))
}

async fn is_tailscale_daemon_alive(data_dir: &FsPath) -> bool {
    #[cfg(unix)]
    {
        let dir = data_dir.to_path_buf();
        tokio::task::spawn_blocking(move || is_daemon_tun_mode(&dir).is_some())
            .await
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let dir = data_dir.to_path_buf();
        let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir))
            .await
            .ok()
            .flatten()
        else {
            return false;
        };
        probe_tailscale_status_json(&bin, &[], TS_PROBE_TIMEOUT_MS)
            .await
            .is_some()
    }
}

#[cfg(unix)]
async fn exec_with_sudo_password(command: &str, sudo_password: &str) -> Result<String, String> {
    if sudo_password.contains('\n') || sudo_password.contains('\r') {
        return Err("Invalid sudo password".to_string());
    }
    let has_sudo = tokio::task::spawn_blocking(|| which_binary("sudo").is_some())
        .await
        .unwrap_or(false);
    let mut cmd = if has_sudo {
        let mut c = new_tokio_cmd("sudo");
        c.args(["-S", "sh", "-c", command]).stdin(Stdio::piped());
        c
    } else {
        let mut c = new_tokio_cmd("sh");
        c.args(["-c", command]);
        c
    };
    cmd.stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("PATH", extended_unix_path());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed spawning privileged command: {e}"))?;
    if has_sudo {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin
                .write_all(format!("{sudo_password}\n").as_bytes())
                .await;
            let _ = stdin.shutdown().await;
        }
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("Failed waiting on privileged command: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("incorrect password") || stderr.contains("Sorry") {
            Err("Wrong sudo password".to_string())
        } else if !stderr.is_empty() {
            Err(stderr)
        } else {
            Err(format!("Exit code {}", out.status.code().unwrap_or(-1)))
        }
    }
}

async fn start_tailscale_daemon_with_password(
    data_dir: &FsPath,
    sudo_password: &str,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = sudo_password;
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            new_tokio_cmd("net")
                .args(["start", "Tailscale"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        let dir = data_dir.to_path_buf();
        let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir))
            .await
            .ok()
            .flatten()
        else {
            return Ok(());
        };
        for _ in 0..20 {
            if let Some(v) = probe_tailscale_status_json(&bin, &[], 2_000).await {
                if let Some(bs) = v.get("BackendState").and_then(Value::as_str) {
                    if !bs.is_empty() && bs != "NoState" {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }
    #[cfg(unix)]
    {
        let dir = tailscale_dir(data_dir);
        let sock = tailscale_socket_path(data_dir);
        let sock_str = sock.to_string_lossy().to_string();
        let dir_str = dir.to_string_lossy().to_string();

        let dir_for_probe = data_dir.to_path_buf();
        let current_mode = tokio::task::spawn_blocking(move || is_daemon_tun_mode(&dir_for_probe))
            .await
            .ok()
            .flatten();
        let want_tun = if !sudo_password.is_empty() {
            true
        } else {
            current_mode == Some(true)
        };

        // Reuse already running custom daemon in matching mode if responsive
        if current_mode == Some(want_tun) {
            let dir_for_bin = data_dir.to_path_buf();
            let bin = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir_for_bin))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "tailscale".to_string());
            let custom = tailscale_socket_args(data_dir);
            if probe_tailscale_status_json(&bin, &custom, 3_000)
                .await
                .is_some()
            {
                return Ok(());
            }
        }

        // Kill stale/mismatched custom tailscaled on our socket
        let pkill_pattern = format!("tailscaled.*{sock_str}");
        let _ = new_tokio_cmd("pkill")
            .args(["-9", "-f", &pkill_pattern])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if !sudo_password.is_empty() {
            let _ = exec_with_sudo_password(
                &format!(
                    "pkill -9 -f 'tailscaled.*{}'",
                    sock_str.replace('\'', "'\\''")
                ),
                sudo_password,
            )
            .await;
        } else {
            let _ = new_tokio_cmd("sudo")
                .args(["-n", "pkill", "-9", "-f", &pkill_pattern])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let _ = std::fs::create_dir_all(&dir);

        let tailscaled_bin =
            if cfg!(target_os = "macos") && FsPath::new("/usr/local/bin/tailscaled").exists() {
                "/usr/local/bin/tailscaled".to_string()
            } else {
                tokio::task::spawn_blocking(|| which_binary("tailscaled"))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| "tailscaled".to_string())
            };

        let mut daemon_args = vec![
            format!("--socket={sock_str}"),
            format!("--statedir={dir_str}"),
        ];
        if !want_tun {
            daemon_args.push("--tun=userspace-networking".to_string());
        }

        if want_tun && !sudo_password.is_empty() {
            if sudo_password.contains('\n') || sudo_password.contains('\r') {
                return Err("Invalid sudo password".to_string());
            }
            let mut child = new_tokio_cmd("sudo")
                .arg("-S")
                .arg(&tailscaled_bin)
                .args(&daemon_args)
                .current_dir(std::env::temp_dir())
                .env("PATH", extended_unix_path())
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed starting tailscaled via sudo: {e}"))?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin
                    .write_all(format!("{sudo_password}\n").as_bytes())
                    .await;
                let _ = stdin.shutdown().await;
            }
        } else {
            let _child = new_tokio_cmd(&tailscaled_bin)
                .args(&daemon_args)
                .current_dir(std::env::temp_dir())
                .env("PATH", extended_unix_path())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed starting tailscaled: {e}"))?;
        }

        if let Ok(mut svc) = TAILSCALE_SVC.lock() {
            svc.custom_daemon_started_by_us = true;
        }

        tokio::time::sleep(Duration::from_millis(3000)).await;
        Ok(())
    }
}

enum TailscaleLoginOutcome {
    AuthUrl(String),
    AlreadyLoggedIn,
}

async fn start_tailscale_login(
    data_dir: &FsPath,
    hostname: Option<&str>,
) -> Result<TailscaleLoginOutcome, String> {
    let dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return Err("Tailscale not installed".to_string());
    };

    if is_tailscale_logged_in_strict(data_dir).await {
        return Ok(TailscaleLoginOutcome::AlreadyLoggedIn);
    }

    let mut args = tailscale_socket_args(data_dir);
    args.push("up".to_string());
    args.push("--accept-routes".to_string());
    if let Some(h) = hostname.filter(|s| !s.is_empty()) {
        args.push(format!("--hostname={h}"));
    }

    let mut cmd = new_tokio_cmd(&bin);
    cmd.args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        cmd.env("PATH", extended_unix_path());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn tailscale up: {e}"))?;

    let (tx, mut rx) = mpsc::channel::<String>(128);
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_out.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_err.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    let mut output = String::new();
    let mut poll = tokio::time::interval(Duration::from_millis(500));
    let deadline = tokio::time::sleep(Duration::from_millis(TS_LOGIN_TIMEOUT_MS));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                if let Some(url) = parse_tailscale_auth_url(&output) {
                    return Ok(TailscaleLoginOutcome::AuthUrl(url));
                }
                if let Some(url) = get_auth_url_from_status(data_dir, &bin).await {
                    return Ok(TailscaleLoginOutcome::AuthUrl(url));
                }
                if is_tailscale_logged_in_strict(data_dir).await {
                    return Ok(TailscaleLoginOutcome::AlreadyLoggedIn);
                }
                return Err("tailscale up timed out without auth URL".to_string());
            }
            _ = poll.tick() => {
                if let Some(url) = get_auth_url_from_status(data_dir, &bin).await {
                    return Ok(TailscaleLoginOutcome::AuthUrl(url));
                }
            }
            maybe_line = rx.recv() => {
                match maybe_line {
                    Some(line) => {
                        output.push_str(&line);
                        output.push('\n');
                        if let Some(url) = parse_tailscale_auth_url(&output) {
                            return Ok(TailscaleLoginOutcome::AuthUrl(url));
                        }
                    }
                    None => {
                        let _ = child.try_wait();
                        if let Some(url) = parse_tailscale_auth_url(&output) {
                            return Ok(TailscaleLoginOutcome::AuthUrl(url));
                        }
                        if let Some(url) = get_auth_url_from_status(data_dir, &bin).await {
                            return Ok(TailscaleLoginOutcome::AuthUrl(url));
                        }
                        if is_tailscale_logged_in_strict(data_dir).await {
                            return Ok(TailscaleLoginOutcome::AlreadyLoggedIn);
                        }
                        // Keep polling until deadline — daemon may publish AuthURL shortly after exit
                        tokio::time::sleep(Duration::from_millis(500)).await;
                    }
                }
            }
        }
    }
}

enum FunnelStartOutcome {
    Running { tunnel_url: String },
    FunnelNotEnabled { enable_url: String },
}

async fn stop_tailscale_funnel(data_dir: &FsPath) {
    let dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    let mut args = tailscale_socket_args(data_dir);
    args.extend([
        "funnel".to_string(),
        "--bg".to_string(),
        "reset".to_string(),
    ]);
    let _ = run_tailscale_cmd(&bin, &args, 5_000).await;
}

async fn stop_custom_tailscaled(data_dir: &FsPath, sudo_password: Option<&str>) {
    #[cfg(unix)]
    {
        let started_by_us = TAILSCALE_SVC
            .lock()
            .ok()
            .map(|mut svc| {
                let prev = svc.custom_daemon_started_by_us;
                svc.custom_daemon_started_by_us = false;
                prev
            })
            .unwrap_or(false);
        if !started_by_us {
            return;
        }
        let sock = tailscale_socket_path(data_dir);
        let sock_str = sock.to_string_lossy().to_string();
        let pattern = format!("tailscaled.*{sock_str}");
        let _ = new_tokio_cmd("pkill")
            .args(["-f", &pattern])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        if let Some(pwd) = sudo_password.filter(|s| !s.is_empty()) {
            let _ = exec_with_sudo_password(
                &format!("pkill -f 'tailscaled.*{}'", sock_str.replace('\'', "'\\''")),
                pwd,
            )
            .await;
        }
        let _ = std::fs::remove_file(&sock);
    }
    #[cfg(not(unix))]
    {
        let _ = (data_dir, sudo_password);
    }
}

async fn start_tailscale_funnel(
    data_dir: &FsPath,
    port: u16,
) -> Result<FunnelStartOutcome, String> {
    let dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return Err("Tailscale not installed".to_string());
    };

    // Reset any existing funnel first
    stop_tailscale_funnel(data_dir).await;

    let mut args = tailscale_socket_args(data_dir);
    args.extend(["funnel".to_string(), "--bg".to_string(), port.to_string()]);

    let mut cmd = new_tokio_cmd(&bin);
    cmd.args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        cmd.env("PATH", extended_unix_path());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn tailscale funnel: {e}"))?;

    let (tx, mut rx) = mpsc::channel::<String>(128);
    if let Some(stdout) = child.stdout.take() {
        let tx_out = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_out.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_err.send(line).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(tx);

    let mut output = String::new();
    let deadline = tokio::time::sleep(Duration::from_millis(TS_FUNNEL_TIMEOUT_MS));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => {
                let _ = child.kill().await;
                if let Some(enable_url) = parse_tailscale_funnel_enable_url(&output) {
                    return Ok(FunnelStartOutcome::FunnelNotEnabled { enable_url });
                }
                if let Some(url) = get_actual_funnel_url(data_dir).await {
                    return Ok(FunnelStartOutcome::Running { tunnel_url: url });
                }
                return Err(format!(
                    "Tailscale funnel timed out: {}",
                    if output.trim().is_empty() { "no output" } else { output.trim() }
                ));
            }
            maybe_line = rx.recv() => {
                match maybe_line {
                    Some(line) => {
                        output.push_str(&line);
                        output.push('\n');
                        if let Some(enable_url) = parse_tailscale_funnel_enable_url(&output) {
                            let _ = child.kill().await;
                            return Ok(FunnelStartOutcome::FunnelNotEnabled { enable_url });
                        }
                    }
                    None => {
                        let status = child.wait().await;
                        let code = status.ok().and_then(|s| s.code()).unwrap_or(-1);
                        if let Some(enable_url) = parse_tailscale_funnel_enable_url(&output) {
                            return Ok(FunnelStartOutcome::FunnelNotEnabled { enable_url });
                        }
                        if code == 0 {
                            if let Some(url) = get_actual_funnel_url(data_dir).await {
                                return Ok(FunnelStartOutcome::Running { tunnel_url: url });
                            }
                        }
                        return Err(format!(
                            "tailscale funnel failed (code {code}): {}",
                            output.trim()
                        ));
                    }
                }
            }
        }
    }
}

async fn provision_tailscale_cert(data_dir: &FsPath, hostname: &str) {
    if hostname.is_empty() {
        return;
    }
    let dir_owned = data_dir.to_path_buf();
    let Some(bin) = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir_owned))
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    let certs_dir = tailscale_dir(data_dir).join("certs");
    if std::fs::create_dir_all(&certs_dir).is_err() {
        return;
    }
    let cert_file = certs_dir.join(format!("{hostname}.crt"));
    let key_file = certs_dir.join(format!("{hostname}.key"));
    let mut args = tailscale_socket_args(data_dir);
    args.extend([
        "cert".to_string(),
        "--cert-file".to_string(),
        cert_file.to_string_lossy().to_string(),
        "--key-file".to_string(),
        key_file.to_string_lossy().to_string(),
        hostname.to_string(),
    ]);
    match run_tailscale_cmd(&bin, &args, 30_000).await {
        Ok(out) if out.status.success() => {
            tracing::info!(hostname = %hostname, "Tailscale TLS cert provisioned");
        }
        Ok(out) => {
            tracing::warn!(
                hostname = %hostname,
                stderr = %String::from_utf8_lossy(&out.stderr).trim(),
                "Tailscale cert provision failed (non-fatal)"
            );
        }
        Err(e) => {
            tracing::warn!(hostname = %hostname, error = %e, "Tailscale cert provision failed (non-fatal)");
        }
    }
}

fn is_tailscale_login_required_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("nostate")
        || lower.contains("unexpected state")
        || lower.contains("not logged in")
        || lower.contains("logged out")
        || lower.contains("loggedout")
        || lower.contains("needslogin")
}

enum TailscaleEnableOutcome {
    Connected { tunnel_url: String },
    NeedsLogin { auth_url: String },
    FunnelNotEnabled { enable_url: String },
    NotConnectedError(String),
}

async fn enable_tailscale_core(
    state: &AppState,
    provided_sudo: Option<&str>,
) -> Result<TailscaleEnableOutcome, String> {
    let local_port = effective_gateway_port(state);
    let cancel_token = Arc::new(AtomicBool::new(false));
    if let Ok(mut svc) = TAILSCALE_SVC.lock() {
        svc.cancel_token = cancel_token.clone();
        svc.active_local_port = Some(local_port);
        svc.spawn_in_progress = true;
    }
    let _guard = TailscaleSpawnGuard;

    let sudo_pass = resolve_sudo_password(state, provided_sudo)
        .await
        .unwrap_or_default();
    start_tailscale_daemon_with_password(&state.config.data_dir, &sudo_pass).await?;
    if cancel_token.load(Ordering::Acquire) {
        return Err("tailscale cancelled".to_string());
    }

    let short_id = load_tunnel_state_file(&state.config.data_dir)
        .map(|s| s.short_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_short_id);

    if !is_tailscale_logged_in_strict(&state.config.data_dir).await {
        if let TailscaleLoginOutcome::AuthUrl(auth_url) =
            start_tailscale_login(&state.config.data_dir, Some(&short_id)).await?
        {
            return Ok(TailscaleEnableOutcome::NeedsLogin { auth_url });
        }
    }
    if cancel_token.load(Ordering::Acquire) {
        return Err("tailscale cancelled".to_string());
    }

    let funnel_res = match start_tailscale_funnel(&state.config.data_dir, local_port).await {
        Ok(res) => res,
        Err(err_msg) => {
            if is_tailscale_login_required_error(&err_msg) {
                if let Ok(TailscaleLoginOutcome::AuthUrl(auth_url)) =
                    start_tailscale_login(&state.config.data_dir, Some(&short_id)).await
                {
                    return Ok(TailscaleEnableOutcome::NeedsLogin { auth_url });
                }
            }
            return Err(err_msg);
        }
    };
    if cancel_token.load(Ordering::Acquire) {
        return Err("tailscale cancelled".to_string());
    }

    let tunnel_url = match funnel_res {
        FunnelStartOutcome::FunnelNotEnabled { enable_url } => {
            return Ok(TailscaleEnableOutcome::FunnelNotEnabled { enable_url });
        }
        FunnelStartOutcome::Running { tunnel_url } => tunnel_url,
    };

    if !is_tailscale_logged_in_strict(&state.config.data_dir).await
        || !is_tailscale_running_strict(&state.config.data_dir).await
    {
        stop_tailscale_funnel(&state.config.data_dir).await;
        return Ok(TailscaleEnableOutcome::NotConnectedError(
            "Tailscale not connected. Device may have been removed. Please re-login.".to_string(),
        ));
    }

    let mut patch = Map::new();
    patch.insert("tailscaleEnabled".into(), json!(true));
    patch.insert("tailscaleUrl".into(), json!(tunnel_url));
    let _ = state.db.update_settings(patch).await;
    invalidate_tunnel_status_cache();

    if let Ok(parsed) = url::Url::parse(&tunnel_url) {
        if let Some(host) = parsed.host_str() {
            provision_tailscale_cert(&state.config.data_dir, host).await;
        }
    }

    // Health check timeout is non-fatal (Tailscale *.ts.net DNS / TLS cert may still be propagating)
    if let Err(he) = wait_for_health_url(
        &state.http,
        &tunnel_url,
        &cancel_token,
        TS_ENABLE_HEALTH_TIMEOUT_MS,
        TS_HEALTH_INTERVAL_MS,
        TS_DNS_TIMEOUT_MS,
        TS_FETCH_TIMEOUT_MS,
    )
    .await
    {
        if !he.starts_with("Health check timeout") {
            return Err(he);
        }
        tracing::warn!(tunnel_url = %tunnel_url, "Tailscale health check timed out; watchdog will re-verify");
    }

    Ok(TailscaleEnableOutcome::Connected { tunnel_url })
}

// ── Watchdog, Safe Restart & Lifecycle Hooks (Wave 2C) ───────────────────────

fn is_force_restart_reason(reason: &str) -> bool {
    matches!(
        reason,
        "startup" | "netchange" | "sleep" | "sleep+netchange" | "online" | "unexpected-exit"
    )
}

fn safe_restart_tunnel(
    state: AppState,
    reason: &'static str,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(async move {
        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
            return;
        }
        let settings = state.db.get_settings().await.unwrap_or_default();
        if settings.get("tunnelEnabled") != Some(&Value::Bool(true)) {
            return;
        }
        let (cancelled, spawn_in_progress, last_restart_at) = TUNNEL_SVC
            .lock()
            .ok()
            .map(|svc| {
                (
                    svc.cancel_token.load(Ordering::Acquire) || svc.manually_disabled,
                    svc.spawn_in_progress,
                    svc.last_restart_at,
                )
            })
            .unwrap_or((true, true, 0));
        if cancelled || spawn_in_progress {
            return;
        }
        if is_cloudflared_running(&state.config.data_dir).await {
            return;
        }
        let force = is_force_restart_reason(reason);
        let now = now_epoch_ms();
        if !force && now.saturating_sub(last_restart_at) < RESTART_COOLDOWN_MS {
            tracing::debug!(
                reason = reason,
                "Cloudflare tunnel cooldown active, skipping restart"
            );
            return;
        }
        if !check_internet().await {
            return;
        }
        tracing::info!(
            reason = reason,
            force = force,
            "Restarting Cloudflare tunnel"
        );
        match enable_tunnel_core(&state).await {
            Ok(_) => {
                if let Ok(mut svc) = TUNNEL_SVC.lock() {
                    svc.last_restart_at = now_epoch_ms();
                }
                tracing::info!("Cloudflare tunnel restart succeeded");
            }
            Err(err) => {
                if !err.contains("cloudflared killed") && !err.contains("tunnel cancelled") {
                    tracing::warn!(error = %err, "Cloudflare tunnel restart failed");
                }
            }
        }
    })
}

async fn safe_restart_tailscale(state: AppState, reason: &str) {
    if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        return;
    }
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.get("tailscaleEnabled") != Some(&Value::Bool(true)) {
        return;
    }
    let (cancelled, spawn_in_progress, last_restart_at, active_port) = TAILSCALE_SVC
        .lock()
        .ok()
        .map(|svc| {
            (
                svc.cancel_token.load(Ordering::Acquire),
                svc.spawn_in_progress,
                svc.last_restart_at,
                svc.active_local_port,
            )
        })
        .unwrap_or((true, true, 0, None));
    if cancelled || spawn_in_progress {
        return;
    }

    let running = if reason == "startup" {
        is_tailscale_running_strict(&state.config.data_dir).await
    } else {
        is_tailscale_running_cached(&state.config.data_dir).await
    };
    if running {
        return;
    }

    // Daemon alive but funnel dropped: recover funnel only (preserves login/daemon)
    let port = active_port.unwrap_or_else(|| effective_gateway_port(&state));
    if is_tailscale_daemon_alive(&state.config.data_dir).await && active_port.is_some() {
        match start_tailscale_funnel(&state.config.data_dir, port).await {
            Ok(FunnelStartOutcome::Running { tunnel_url }) => {
                if let Ok(mut svc) = TAILSCALE_SVC.lock() {
                    svc.last_restart_at = now_epoch_ms();
                }
                let mut patch = Map::new();
                patch.insert("tailscaleUrl".into(), json!(tunnel_url));
                let _ = state.db.update_settings(patch).await;
                invalidate_tunnel_status_cache();
                tracing::info!("Tailscale funnel re-established while daemon remained alive");
            }
            Ok(FunnelStartOutcome::FunnelNotEnabled { .. }) => {
                tracing::warn!("Tailscale funnel recovery blocked: funnel not enabled");
            }
            Err(err) => {
                tracing::warn!(error = %err, "Tailscale funnel recovery failed");
            }
        }
        return;
    }

    let force = is_force_restart_reason(reason);
    let now = now_epoch_ms();
    if !force && now.saturating_sub(last_restart_at) < RESTART_COOLDOWN_MS {
        tracing::debug!(
            reason = reason,
            "Tailscale cooldown active, skipping restart"
        );
        return;
    }
    if !check_internet().await {
        return;
    }
    tracing::info!(
        reason = reason,
        force = force,
        "Restarting Tailscale funnel"
    );
    match enable_tailscale_core(&state, None).await {
        Ok(TailscaleEnableOutcome::Connected { .. }) => {
            if let Ok(mut svc) = TAILSCALE_SVC.lock() {
                svc.last_restart_at = now_epoch_ms();
            }
            tracing::info!("Tailscale restart succeeded");
        }
        Ok(_) => {
            tracing::warn!("Tailscale restart requires interactive login or funnel enablement");
        }
        Err(err) => {
            tracing::warn!(error = %err, "Tailscale restart failed");
        }
    }
}

fn stop_tunnel_monitoring() {
    if let Ok(mut guard) = WATCHDOG_STATE.lock() {
        guard.stop_notify.notify_waiters();
        if let Some(h) = guard.watchdog_task.take() {
            h.abort();
        }
        if let Some(h) = guard.network_task.take() {
            h.abort();
        }
        guard.stop_notify = Arc::new(Notify::new());
    }
}

fn start_tunnel_monitoring(state: AppState) {
    if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
        return;
    }
    let Ok(mut guard) = WATCHDOG_STATE.lock() else {
        return;
    };

    if guard.watchdog_task.is_none() {
        let stop = guard.stop_notify.clone();
        let wd_state = state.clone();
        guard.watchdog_task = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(WATCHDOG_INTERVAL_MS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await; // skip immediate tick on startup
            loop {
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = interval.tick() => {
                        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                            break;
                        }
                        let st_cf = wd_state.clone();
                        let st_ts = wd_state.clone();
                        tokio::spawn(async move { safe_restart_tunnel(st_cf, "watchdog").await; });
                        tokio::spawn(async move { safe_restart_tailscale(st_ts, "watchdog").await; });
                    }
                }
            }
        }));
    }

    if guard.network_task.is_none() {
        let stop = guard.stop_notify.clone();
        let net_state = state;
        LAST_WATCHDOG_TICK.store(now_epoch_ms(), Ordering::Release);
        guard.network_task = Some(tokio::spawn(async move {
            let mut last_fingerprint = get_network_fingerprint();
            let mut last_online: Option<bool> = None;
            let mut interval =
                tokio::time::interval(Duration::from_millis(NETWORK_CHECK_INTERVAL_MS));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;

            loop {
                tokio::select! {
                    _ = stop.notified() => break,
                    _ = interval.tick() => {
                        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                            break;
                        }
                        let now = now_epoch_ms();
                        let prev_tick = LAST_WATCHDOG_TICK.swap(now, Ordering::AcqRel);
                        let elapsed = now.saturating_sub(prev_tick);

                        let current_fp = get_network_fingerprint();
                        let network_changed = current_fp != last_fingerprint;
                        if network_changed {
                            last_fingerprint = current_fp;
                        }
                        let was_sleep = elapsed > NETWORK_CHECK_INTERVAL_MS * 6;

                        let online = check_internet().await;
                        let was_offline = last_online == Some(false);
                        last_online = Some(online);
                        if !online {
                            continue;
                        }

                        let online_edge = was_offline;
                        if !network_changed && !was_sleep && !online_edge {
                            continue;
                        }

                        tokio::time::sleep(Duration::from_millis(NETWORK_SETTLE_MS)).await;
                        if SHUTDOWN_REQUESTED.load(Ordering::Acquire) {
                            break;
                        }
                        let reason = if online_edge {
                            "online"
                        } else if was_sleep && network_changed {
                            "sleep+netchange"
                        } else if was_sleep {
                            "sleep"
                        } else {
                            "netchange"
                        };
                        let st_cf = net_state.clone();
                        let st_ts = net_state.clone();
                        tokio::spawn(async move { safe_restart_tunnel(st_cf, reason).await; });
                        tokio::spawn(async move { safe_restart_tailscale(st_ts, reason).await; });
                    }
                }
            }
        }));
    }
}

async fn configure_tunnel_monitoring(state: AppState) {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let cf_on = settings.get("tunnelEnabled") == Some(&Value::Bool(true));
    let ts_on = settings.get("tailscaleEnabled") == Some(&Value::Bool(true));
    if cf_on || ts_on {
        start_tunnel_monitoring(state);
    } else {
        stop_tunnel_monitoring();
    }
}

/// Auto-resume enabled Cloudflare/Tailscale tunnels and start the 60s watchdog + network monitor.
/// Matches `_reference_9router/src/shared/services/initializeApp.js:86-109,169-280`.
pub async fn auto_resume_tunnels_and_start_watchdog(state: crate::state::AppState) {
    SHUTDOWN_REQUESTED.store(false, Ordering::Release);
    let settings = state.db.get_settings().await.unwrap_or_default();
    let tunnel_enabled = settings.get("tunnelEnabled") == Some(&Value::Bool(true));
    let tailscale_enabled = settings.get("tailscaleEnabled") == Some(&Value::Bool(true));

    if tunnel_enabled && !TUNNEL_AUTO_RESUMED.swap(true, Ordering::SeqCst) {
        tracing::info!("Cloudflare tunnel was enabled, auto-resuming...");
        let st = state.clone();
        tokio::spawn(async move {
            safe_restart_tunnel(st, "startup").await;
        });
    }

    if tailscale_enabled && !TAILSCALE_AUTO_RESUMED.swap(true, Ordering::SeqCst) {
        tracing::info!("Tailscale funnel was enabled, auto-resuming...");
        let st = state.clone();
        tokio::spawn(async move {
            safe_restart_tailscale(st, "startup").await;
        });
    }

    if tunnel_enabled {
        let data_dir = state.config.data_dir.clone();
        let http = state.http.clone();
        tokio::spawn(async move {
            let _ = ensure_cloudflared(&data_dir, &http).await;
        });
    }

    if tunnel_enabled || tailscale_enabled {
        start_tunnel_monitoring(state);
    } else {
        stop_tunnel_monitoring();
    }
}

/// Gracefully terminate managed `cloudflared` and Headroom child processes and stop watchdogs.
pub async fn shutdown_aux_children(data_dir: &std::path::Path) {
    SHUTDOWN_REQUESTED.store(true, Ordering::Release);
    stop_tunnel_monitoring();

    if let Ok(mut svc) = TUNNEL_SVC.lock() {
        svc.cancel_token.store(true, Ordering::Release);
        svc.manually_disabled = true;
    }
    if let Ok(svc) = TAILSCALE_SVC.lock() {
        svc.cancel_token.store(true, Ordering::Release);
    }

    let active_port = TUNNEL_SVC.lock().ok().and_then(|svc| svc.active_local_port);
    kill_cloudflared(data_dir, active_port).await;
    let _ = stop_headroom_proxy_internal(data_dir).await;
}

// ── Tunnel & Tailscale HTTP Routes ───────────────────────────────────────────

/// `GET /api/tunnel/status` (reference: `src/app/api/tunnel/status/route.js`).
pub async fn tunnel_status(State(state): State<AppState>) -> Response {
    let now = now_epoch_ms();
    let cached = TUNNEL_STATUS_CACHE.lock().ok().and_then(|c| {
        if now.saturating_sub(c.fetched_at_ms) < STATUS_CACHE_TTL_MS {
            c.value.clone()
        } else {
            None
        }
    });

    let (tunnel_json, tailscale_json) = if let Some(pair) = cached {
        pair
    } else {
        let settings = state.db.get_settings().await.unwrap_or_default();
        let settings_tunnel_enabled = settings.get("tunnelEnabled") == Some(&Value::Bool(true));
        let settings_tailscale_enabled =
            settings.get("tailscaleEnabled") == Some(&Value::Bool(true));
        let settings_tailscale_url = settings
            .get("tailscaleUrl")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        let file_state = load_tunnel_state_file(&state.config.data_dir).unwrap_or_default();
        let short_id = file_state.short_id;
        let public_url = file_state
            .public_url
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| public_url_for_short_id(&short_id));
        let tunnel_url = file_state.tunnel_url.unwrap_or_default();

        let (cf_running, ts_logged_in) = tokio::join!(
            async {
                if settings_tunnel_enabled {
                    is_cloudflared_running(&state.config.data_dir).await
                } else {
                    false
                }
            },
            async {
                if settings_tailscale_enabled {
                    is_tailscale_logged_in_cached(&state.config.data_dir).await
                } else {
                    false
                }
            },
        );
        let ts_running = if ts_logged_in {
            is_tailscale_running_cached(&state.config.data_dir).await
        } else {
            false
        };

        let tunnel_val = json!({
            "enabled": settings_tunnel_enabled && cf_running,
            "settingsEnabled": settings_tunnel_enabled,
            "tunnelUrl": tunnel_url,
            "shortId": short_id,
            "publicUrl": public_url,
            "running": cf_running,
        });
        let tailscale_val = json!({
            "enabled": settings_tailscale_enabled && ts_running,
            "settingsEnabled": settings_tailscale_enabled,
            "tunnelUrl": settings_tailscale_url,
            "running": ts_running,
            "loggedIn": ts_logged_in,
        });

        if let Ok(mut cache) = TUNNEL_STATUS_CACHE.lock() {
            cache.value = Some((tunnel_val.clone(), tailscale_val.clone()));
            cache.fetched_at_ms = now_epoch_ms();
        }
        (tunnel_val, tailscale_val)
    };

    json_response(
        200,
        &json!({
            "tunnel": tunnel_json,
            "tailscale": tailscale_json,
            "download": get_download_status_json(),
        }),
        &[],
    )
}

/// `POST /api/tunnel/enable` (reference: `src/app/api/tunnel/enable/route.js`).
pub async fn tunnel_enable(State(state): State<AppState>) -> Response {
    match enable_tunnel_core(&state).await {
        Ok(outcome) => {
            let mon_state = state.clone();
            tokio::spawn(async move {
                configure_tunnel_monitoring(mon_state).await;
            });

            // Wait for Cloudflare edge DNS warmup (matching `enable/route.js:15`), abortable on disable
            if !outcome.already_running {
                let cancel = TUNNEL_SVC
                    .lock()
                    .ok()
                    .map(|svc| svc.cancel_token.clone())
                    .unwrap_or_else(|| Arc::new(AtomicBool::new(false)));
                let warmup_end = Instant::now() + Duration::from_millis(CF_DNS_WARMUP_DELAY_MS);
                while Instant::now() < warmup_end {
                    if cancel.load(Ordering::Acquire) {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
            invalidate_tunnel_status_cache();

            let mut resp_obj = json!({
                "success": true,
                "tunnelUrl": outcome.tunnel_url,
                "shortId": outcome.short_id,
                "publicUrl": outcome.public_url,
            });
            if outcome.already_running {
                if let Some(map) = resp_obj.as_object_mut() {
                    map.insert("alreadyRunning".into(), json!(true));
                }
            }
            json_response(200, &resp_obj, &[])
        }
        Err(e) => {
            if !e.contains("cloudflared killed") && !e.contains("tunnel cancelled") {
                tracing::error!(error = %e, "Tunnel enable error");
            }
            json_response(500, &json!({ "error": e }), &[])
        }
    }
}

/// `POST /api/tunnel/disable` (reference: `src/app/api/tunnel/disable/route.js`).
pub async fn tunnel_disable(State(state): State<AppState>) -> Response {
    disable_tunnel_core(&state).await;
    configure_tunnel_monitoring(state).await;
    json_response(200, &json!({ "success": true }), &[])
}

/// `GET /api/tunnel/tailscale-check` (reference: `src/app/api/tunnel/tailscale-check/route.js`).
pub async fn tailscale_check(State(state): State<AppState>) -> Response {
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };

    let data_dir = state.config.data_dir.clone();
    let bin = tokio::task::spawn_blocking(move || get_tailscale_bin(&data_dir))
        .await
        .ok()
        .flatten();
    let installed = bin.is_some();

    let (brew_available, custom_daemon_running, system_daemon_running, has_cached_password) = tokio::join!(
        async {
            if platform == "darwin" {
                tokio::task::spawn_blocking(|| which_binary("brew").is_some())
                    .await
                    .unwrap_or(false)
            } else {
                false
            }
        },
        async {
            let Some(ref b) = bin else {
                return false;
            };
            let custom_args = tailscale_socket_args(&state.config.data_dir);
            if probe_tailscale_status_json(b, &custom_args, TS_PROBE_TIMEOUT_MS)
                .await
                .is_some()
            {
                return true;
            }
            #[cfg(unix)]
            {
                tokio::time::timeout(
                    Duration::from_millis(TS_PROBE_TIMEOUT_MS),
                    new_tokio_cmd("pgrep")
                        .args(["-x", "tailscaled"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status(),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .is_some_and(|s| s.success())
            }
            #[cfg(not(unix))]
            {
                false
            }
        },
        async {
            #[cfg(unix)]
            {
                let Some(ref b) = bin else {
                    return false;
                };
                if !FsPath::new(SYSTEM_TAILSCALE_SOCKET).exists() {
                    return false;
                }
                let sys = vec!["--socket".to_string(), SYSTEM_TAILSCALE_SOCKET.to_string()];
                probe_tailscale_status_json(b, &sys, TS_PROBE_TIMEOUT_MS)
                    .await
                    .is_some_and(|v| {
                        v.get("BackendState").and_then(Value::as_str) == Some("Running")
                    })
            }
            #[cfg(not(unix))]
            {
                let Some(ref b) = bin else {
                    return false;
                };
                probe_tailscale_status_json(b, &[], TS_PROBE_TIMEOUT_MS)
                    .await
                    .is_some()
            }
        },
        has_cached_sudo_password(&state),
    );

    let daemon_running = custom_daemon_running || system_daemon_running;
    let (logged_in, hostname, funnel_enabled) = if daemon_running {
        if let Some(ref b) = bin {
            let custom_args = tailscale_socket_args(&state.config.data_dir);
            let (status_opt, funnel_ok) = tokio::join!(
                probe_tailscale_status_dual(&state.config.data_dir, b, TS_PROBE_TIMEOUT_MS),
                probe_funnel_active(b, &custom_args, TS_PROBE_TIMEOUT_MS),
            );
            let logged = status_opt.as_ref().is_some_and(is_status_json_logged_in);
            let host = status_opt.as_ref().and_then(dns_name_from_status_json);
            if let Ok(mut svc) = TAILSCALE_SVC.lock() {
                svc.logged_in_cache = (logged, now_epoch_ms());
                svc.running_cache = (funnel_ok, now_epoch_ms());
            }
            (logged, host, funnel_ok)
        } else {
            (false, None, false)
        }
    } else {
        (false, None, false)
    };

    let needs_sudo = !(cfg!(windows) || (platform == "darwin" && brew_available));

    json_response(
        200,
        &json!({
            "installed": installed,
            "running": daemon_running && funnel_enabled,
            "loggedIn": logged_in,
            "platform": platform,
            "brewAvailable": brew_available,
            "daemonRunning": daemon_running,
            "customDaemonRunning": custom_daemon_running,
            "systemDaemonRunning": system_daemon_running,
            "funnelEnabled": funnel_enabled,
            "hostname": hostname,
            "needsSudo": needs_sudo,
            "hasCachedPassword": has_cached_password,
        }),
        &[],
    )
}

/// `POST /api/tunnel/tailscale-enable` (reference: `src/app/api/tunnel/tailscale-enable/route.js`).
pub async fn tailscale_enable(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let provided_sudo = body.get("sudoPassword").and_then(Value::as_str);

    match enable_tailscale_core(&state, provided_sudo).await {
        Ok(TailscaleEnableOutcome::Connected { tunnel_url }) => {
            let mon_state = state.clone();
            tokio::spawn(async move {
                configure_tunnel_monitoring(mon_state).await;
            });
            json_response(
                200,
                &json!({ "success": true, "tunnelUrl": tunnel_url }),
                &[],
            )
        }
        Ok(TailscaleEnableOutcome::NeedsLogin { auth_url }) => json_response(
            200,
            &json!({ "success": false, "needsLogin": true, "authUrl": auth_url }),
            &[],
        ),
        Ok(TailscaleEnableOutcome::FunnelNotEnabled { enable_url }) => json_response(
            200,
            &json!({ "success": false, "funnelNotEnabled": true, "enableUrl": enable_url }),
            &[],
        ),
        Ok(TailscaleEnableOutcome::NotConnectedError(msg)) => {
            json_response(200, &json!({ "success": false, "error": msg }), &[])
        }
        Err(e) => {
            tracing::error!(error = %e, "Tailscale enable error");
            json_response(500, &json!({ "error": e }), &[])
        }
    }
}

/// `POST /api/tunnel/tailscale-disable` (reference: `src/app/api/tunnel/tailscale-disable/route.js`).
pub async fn tailscale_disable(State(state): State<AppState>) -> Response {
    if let Ok(mut svc) = TAILSCALE_SVC.lock() {
        svc.cancel_token.store(true, Ordering::Release);
        svc.spawn_in_progress = false;
    }
    stop_tailscale_funnel(&state.config.data_dir).await;
    let sudo_pass = resolve_sudo_password(&state, None).await;
    stop_custom_tailscaled(&state.config.data_dir, sudo_pass.as_deref()).await;

    let mut patch = Map::new();
    patch.insert("tailscaleEnabled".into(), json!(false));
    patch.insert("tailscaleUrl".into(), json!(""));
    let _ = state.db.update_settings(patch).await;
    invalidate_tunnel_status_cache();
    configure_tunnel_monitoring(state).await;
    json_response(200, &json!({ "success": true }), &[])
}

fn format_sse_event(event: &str, data: &Value) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

async fn send_sse_log(tx: &mpsc::Sender<Result<Bytes, std::io::Error>>, msg: &str) {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return;
    }
    let _ = tx
        .send(Ok(format_sse_event(
            "progress",
            &json!({ "type": "log", "message": trimmed }),
        )))
        .await;
}

async fn stream_command_to_sse(
    mut cmd: Command,
    stdin_payload: Option<String>,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<(), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if stdin_payload.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn installer command: {e}"))?;

    if let Some(payload) = stdin_payload {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    }

    let (line_tx, mut line_rx) = mpsc::channel::<(bool, String)>(128);
    if let Some(stdout) = child.stdout.take() {
        let tx_out = line_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_out.send((false, line)).await.is_err() {
                    break;
                }
            }
        });
    }
    if let Some(stderr) = child.stderr.take() {
        let tx_err = line_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if tx_err.send((true, line)).await.is_err() {
                    break;
                }
            }
        });
    }
    drop(line_tx);

    let mut stderr_buf = String::new();
    while let Some((is_err, line)) = line_rx.recv().await {
        if is_err {
            stderr_buf.push_str(&line);
            stderr_buf.push('\n');
        }
        send_sse_log(tx, &line).await;
    }

    let status = child
        .wait()
        .await
        .map_err(|e| format!("Installer command failed: {e}"))?;
    if status.success() {
        Ok(())
    } else if stderr_buf.contains("incorrect password") || stderr_buf.contains("Sorry") {
        Err("Wrong sudo password".to_string())
    } else {
        let tail = tail_chars(stderr_buf.trim(), 400);
        if tail.is_empty() {
            Err(format!("Exit code {}", status.code().unwrap_or(-1)))
        } else {
            Err(tail)
        }
    }
}

async fn download_to_file_with_sse(
    http: &HttpClients,
    url: &str,
    dest: &FsPath,
    tx: &mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<(), String> {
    let client = http.client_for(url, None)?;
    let resp = tokio::time::timeout(Duration::from_secs(60), client.get(url).send())
        .await
        .map_err(|_| "Download timed out".to_string())?
        .map_err(|e| format!("Download request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Download failed with status {}",
            resp.status().as_u16()
        ));
    }
    let total = resp.content_length().unwrap_or(0);
    let mut received: u64 = 0;
    let mut last_pct: u8 = 0;
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("Failed creating temp file: {e}"))?;
    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| format!("Download stream error: {e}"))?;
        file.write_all(&chunk)
            .await
            .map_err(|e| format!("Failed writing download file: {e}"))?;
        received = received.saturating_add(chunk.len() as u64);
        if let Some(pct) = received
            .saturating_mul(100)
            .checked_div(total)
            .map(|p| p.min(100) as u8)
        {
            if pct >= last_pct.saturating_add(5) || pct == 100 {
                last_pct = pct;
                send_sse_log(tx, &format!("Downloading... {pct}%")).await;
            }
        }
    }
    file.flush()
        .await
        .map_err(|e| format!("Failed flushing download file: {e}"))?;
    Ok(())
}

async fn run_tailscale_install_flow(
    state: AppState,
    sudo_password: String,
    short_id: String,
    tx: mpsc::Sender<Result<Bytes, std::io::Error>>,
) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let _ = (&sudo_password, &short_id);
        let arch_suffix = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        };
        let msi_url =
            format!("https://pkgs.tailscale.com/stable/tailscale-setup-latest-{arch_suffix}.msi");
        let msi_path =
            std::env::temp_dir().join(format!("tailscale-setup-{}.msi", uuid::Uuid::new_v4()));

        send_sse_log(&tx, "Downloading Tailscale installer...").await;
        if let Err(e) = download_to_file_with_sse(&state.http, &msi_url, &msi_path, &tx).await {
            let _ = std::fs::remove_file(&msi_path);
            return Err(e);
        }

        send_sse_log(&tx, "Installing Tailscale (UAC prompt may appear)...").await;
        let msi_str = msi_path.to_string_lossy().replace('\'', "''");
        let ps_script = format!(
            "Start-Process msiexec -ArgumentList '/i','{msi_str}','TS_NOLAUNCH=true','/quiet','/norestart' -Verb RunAs -Wait"
        );
        let mut cmd = new_tokio_cmd("powershell");
        cmd.args(["-NoProfile", "-NonInteractive", "-Command", &ps_script]);
        let install_res = stream_command_to_sse(cmd, None, &tx).await;
        let _ = std::fs::remove_file(&msi_path);
        install_res?;

        send_sse_log(&tx, "Verifying installation...").await;
        for _ in 0..10 {
            let dir = state.config.data_dir.clone();
            let found = tokio::task::spawn_blocking(move || get_tailscale_bin(&dir))
                .await
                .ok()
                .flatten();
            if found.is_some() {
                send_sse_log(&tx, "Installation complete.").await;
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err("Installation finished but tailscale.exe not found".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        let has_brew = tokio::task::spawn_blocking(|| which_binary("brew").is_some())
            .await
            .unwrap_or(false);
        if has_brew {
            send_sse_log(&tx, "Installing via Homebrew...").await;
            let mut cmd = new_tokio_cmd("brew");
            cmd.args(["install", "tailscale"])
                .env("PATH", extended_unix_path());
            stream_command_to_sse(cmd, None, &tx).await?;
        } else {
            let pkg_url = "https://pkgs.tailscale.com/stable/tailscale-latest.pkg";
            let pkg_path =
                std::env::temp_dir().join(format!("tailscale-{}.pkg", uuid::Uuid::new_v4()));
            send_sse_log(&tx, "Downloading Tailscale package...").await;
            if let Err(e) = download_to_file_with_sse(&state.http, pkg_url, &pkg_path, &tx).await {
                let _ = std::fs::remove_file(&pkg_path);
                return Err(e);
            }
            send_sse_log(&tx, "Installing package...").await;
            let mut cmd = new_tokio_cmd("sudo");
            cmd.args([
                "-S",
                "installer",
                "-pkg",
                &pkg_path.to_string_lossy(),
                "-target",
                "/",
            ]);
            let install_res =
                stream_command_to_sse(cmd, Some(format!("{sudo_password}\n")), &tx).await;
            let _ = std::fs::remove_file(&pkg_path);
            install_res?;
        }

        send_sse_log(&tx, "Starting daemon...").await;
        start_tailscale_daemon_with_password(&state.config.data_dir, &sudo_password).await?;
        send_sse_log(&tx, "Logging in...").await;
        let auth_url = match start_tailscale_login(&state.config.data_dir, Some(&short_id)).await? {
            TailscaleLoginOutcome::AuthUrl(u) => Some(u),
            TailscaleLoginOutcome::AlreadyLoggedIn => None,
        };
        Ok(auth_url)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if sudo_password.contains('\n') || sudo_password.contains('\r') {
            return Err("Invalid sudo password".to_string());
        }
        send_sse_log(&tx, "Downloading install script...").await;
        let script_path =
            std::env::temp_dir().join(format!("tailscale-install-{}.sh", uuid::Uuid::new_v4()));
        if let Err(e) = download_to_file_with_sse(
            &state.http,
            "https://tailscale.com/install.sh",
            &script_path,
            &tx,
        )
        .await
        {
            let _ = std::fs::remove_file(&script_path);
            return Err(e);
        }
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o700));
        }

        send_sse_log(&tx, "Running install script...").await;
        let mut cmd = new_tokio_cmd("sudo");
        cmd.args(["-S", "sh", &script_path.to_string_lossy()])
            .env("PATH", extended_unix_path());
        let install_res = stream_command_to_sse(cmd, Some(format!("{sudo_password}\n")), &tx).await;
        let _ = std::fs::remove_file(&script_path);
        install_res?;

        send_sse_log(&tx, "Starting daemon...").await;
        start_tailscale_daemon_with_password(&state.config.data_dir, &sudo_password).await?;
        send_sse_log(&tx, "Logging in...").await;
        let auth_url = match start_tailscale_login(&state.config.data_dir, Some(&short_id)).await? {
            TailscaleLoginOutcome::AuthUrl(u) => Some(u),
            TailscaleLoginOutcome::AlreadyLoggedIn => None,
        };
        Ok(auth_url)
    }
}

/// `POST /api/tunnel/tailscale-install` (reference: `src/app/api/tunnel/tailscale-install/route.js`).
pub async fn tailscale_install(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let is_windows = cfg!(windows);
    let is_brew = if cfg!(target_os = "macos") {
        tokio::task::spawn_blocking(|| which_binary("brew").is_some())
            .await
            .unwrap_or(false)
    } else {
        false
    };
    let needs_password = !is_windows && !is_brew;
    let sudo_password =
        resolve_sudo_password(&state, body.get("sudoPassword").and_then(Value::as_str))
            .await
            .unwrap_or_default();

    if needs_password && sudo_password.trim().is_empty() {
        return json_response(400, &json!({ "error": "Sudo password is required" }), &[]);
    }
    if sudo_password.contains('\n') || sudo_password.contains('\r') {
        return json_response(400, &json!({ "error": "Invalid sudo password" }), &[]);
    }

    let short_id = load_tunnel_state_file(&state.config.data_dir)
        .map(|s| s.short_id)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(generate_short_id);

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);
    tokio::spawn(async move {
        let res = run_tailscale_install_flow(state, sudo_password, short_id, tx.clone()).await;
        match res {
            Ok(auth_url) => {
                let _ = tx
                    .send(Ok(format_sse_event(
                        "done",
                        &json!({ "success": true, "authUrl": auth_url }),
                    )))
                    .await;
            }
            Err(err) => {
                let msg = if err.contains("incorrect password") || err.contains("Sorry") {
                    "Wrong sudo password".to_string()
                } else {
                    err
                };
                let _ = tx
                    .send(Ok(format_sse_event("error", &json!({ "error": msg }))))
                    .await;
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

// ── Headroom Proxy Manager (`src/lib/headroom/process.js`) ───────────────────

fn headroom_dir_from_data_dir(data_dir: &FsPath) -> PathBuf {
    data_dir.join("headroom")
}

fn headroom_dir(state: &AppState) -> PathBuf {
    headroom_dir_from_data_dir(&state.config.data_dir)
}

fn headroom_pid_path(data_dir: &FsPath) -> PathBuf {
    headroom_dir_from_data_dir(data_dir).join("proxy.pid")
}

fn headroom_log_path(data_dir: &FsPath) -> PathBuf {
    headroom_dir_from_data_dir(data_dir).join("proxy.log")
}

fn write_headroom_pid(data_dir: &FsPath, pid: u32) -> std::io::Result<()> {
    std::fs::create_dir_all(headroom_dir_from_data_dir(data_dir))?;
    std::fs::write(headroom_pid_path(data_dir), pid.to_string())
}

fn read_headroom_pid(data_dir: &FsPath) -> Option<u32> {
    std::fs::read_to_string(headroom_pid_path(data_dir))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&p| p > 0)
}

fn clear_headroom_pid(data_dir: &FsPath) {
    let _ = std::fs::remove_file(headroom_pid_path(data_dir));
}

fn open_headroom_log_append(data_dir: &FsPath) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(headroom_dir_from_data_dir(data_dir))?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(headroom_log_path(data_dir))
}

async fn get_managed_headroom_pid(data_dir: &FsPath) -> Option<u32> {
    // Check live in-memory child first (and reap if it has already exited)
    let mem_pid = HEADROOM_STATE.lock().ok().and_then(|mut g| {
        if let Some(child) = g.child.as_mut() {
            match child.try_wait() {
                Ok(None) => return g.pid,
                Ok(Some(_)) | Err(_) => {
                    g.child = None;
                    g.pid = None;
                }
            }
        }
        g.pid
    });
    if let Some(pid) = mem_pid {
        let alive = tokio::task::spawn_blocking(move || is_pid_alive(pid))
            .await
            .unwrap_or(false);
        if alive {
            return Some(pid);
        }
        if let Ok(mut g) = HEADROOM_STATE.lock() {
            if g.pid == Some(pid) {
                g.pid = None;
                g.child = None;
            }
        }
    }

    let file_pid = read_headroom_pid(data_dir)?;
    let alive = tokio::task::spawn_blocking(move || is_pid_alive(file_pid))
        .await
        .unwrap_or(false);
    if alive {
        Some(file_pid)
    } else {
        clear_headroom_pid(data_dir);
        None
    }
}

enum HeadroomStopOutcome {
    Stopped(Option<u32>),
    NotRunning,
}

async fn stop_headroom_proxy_internal(data_dir: &FsPath) -> HeadroomStopOutcome {
    let (mut child_opt, mem_pid) = HEADROOM_STATE
        .lock()
        .ok()
        .map(|mut g| (g.child.take(), g.pid.take()))
        .unwrap_or((None, None));

    let file_pid = read_headroom_pid(data_dir);
    let pid = mem_pid
        .or_else(|| child_opt.as_ref().and_then(Child::id))
        .or(file_pid);

    let Some(target_pid) = pid else {
        clear_headroom_pid(data_dir);
        return HeadroomStopOutcome::NotRunning;
    };

    // Check if already dead
    let initially_alive = if let Some(child) = child_opt.as_mut() {
        matches!(child.try_wait(), Ok(None))
    } else {
        tokio::task::spawn_blocking(move || is_pid_alive(target_pid))
            .await
            .unwrap_or(false)
    };
    if !initially_alive {
        clear_headroom_pid(data_dir);
        return HeadroomStopOutcome::NotRunning;
    }

    // Send graceful SIGTERM (Unix) or taskkill /PID (Windows)
    let _ = tokio::task::spawn_blocking(move || terminate_pid(target_pid, false)).await;

    // Wait up to 5s for graceful exit before escalating to SIGKILL / kill()
    let deadline = Instant::now() + Duration::from_millis(HEADROOM_STOP_GRACE_MS);
    let mut exited = false;
    while Instant::now() < deadline {
        if let Some(child) = child_opt.as_mut() {
            if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                exited = true;
                break;
            }
        } else {
            let still_alive = tokio::task::spawn_blocking(move || is_pid_alive(target_pid))
                .await
                .unwrap_or(false);
            if !still_alive {
                exited = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    if !exited {
        if let Some(mut child) = child_opt {
            let _ = child.kill().await;
            let _ = child.wait().await;
        } else {
            let _ = tokio::task::spawn_blocking(move || terminate_pid(target_pid, true)).await;
        }
    }

    clear_headroom_pid(data_dir);
    HeadroomStopOutcome::Stopped(Some(target_pid))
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
            let bin = find_headroom_binary();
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
    let managed_pid = get_managed_headroom_pid(&state.config.data_dir).await;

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

/// `POST /api/headroom/start` (reference: `src/app/api/headroom/start/route.js`, `src/lib/headroom/process.js`).
pub async fn headroom_start(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let settings = state.db.get_settings().await.unwrap_or_default();
    let url_str = settings
        .get("headroomUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_HEADROOM_URL);

    if !is_loopback_url(url_str) {
        return json_response(
            400,
            &json!({
                "error": "External Headroom proxies must be started outside 9Router",
                "code": "EXTERNAL_PROXY"
            }),
            &[],
        );
    }

    let url_port = url::Url::parse(url_str)
        .ok()
        .and_then(|u| u.port())
        .unwrap_or(HEADROOM_DEFAULT_PORT);
    let port = body
        .get("port")
        .and_then(Value::as_u64)
        .filter(|&p| p > 0 && p < 65536)
        .map(|p| p as u16)
        .unwrap_or(url_port);

    if let Some(existing) = get_managed_headroom_pid(&state.config.data_dir).await {
        return json_response(
            200,
            &json!({ "success": true, "pid": existing, "alreadyRunning": true }),
            &[],
        );
    }

    let Some(binary) = tokio::task::spawn_blocking(find_headroom_binary)
        .await
        .ok()
        .flatten()
    else {
        return json_response(
            400,
            &json!({ "error": "Headroom CLI not installed", "code": "NOT_INSTALLED" }),
            &[],
        );
    };

    let code_aware = settings.get("headroomCodeAware") == Some(&Value::Bool(true));
    let kompress = settings.get("headroomKompress") != Some(&Value::Bool(false));

    let mut args = vec!["proxy".to_string(), "--port".to_string(), port.to_string()];
    if code_aware {
        args.push("--code-aware".to_string());
    }
    if !kompress {
        args.push("--disable-kompress".to_string());
    }

    let out_file = match open_headroom_log_append(&state.config.data_dir) {
        Ok(f) => f,
        Err(e) => {
            return json_response(
                500,
                &json!({ "error": format!("Failed to open headroom proxy.log: {e}"), "code": "SPAWN_FAILED" }),
                &[],
            );
        }
    };
    let err_file = match out_file.try_clone() {
        Ok(f) => f,
        Err(e) => {
            return json_response(
                500,
                &json!({ "error": format!("Failed to clone proxy.log handle: {e}"), "code": "SPAWN_FAILED" }),
                &[],
            );
        }
    };

    let mut child = match new_tokio_cmd(&binary)
        .args(&args)
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file))
        .kill_on_drop(true)
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            return json_response(
                500,
                &json!({ "error": format!("Failed to spawn headroom proxy: {e}"), "code": "SPAWN_FAILED" }),
                &[],
            );
        }
    };

    let Some(pid) = child.id() else {
        let _ = child.kill().await;
        return json_response(
            500,
            &json!({ "error": "Failed to spawn headroom proxy", "code": "SPAWN_FAILED" }),
            &[],
        );
    };

    if let Err(e) = write_headroom_pid(&state.config.data_dir, pid) {
        tracing::warn!(error = %e, "Failed to write headroom proxy.pid");
    }

    // 8-second startup crash & /health poll loop (reference: `process.js:89-104`)
    let health_url = format!("http://127.0.0.1:{port}/health");
    let log_path = headroom_log_path(&state.config.data_dir);
    let deadline = Instant::now() + Duration::from_millis(HEADROOM_STARTUP_TIMEOUT_MS);

    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => {
                clear_headroom_pid(&state.config.data_dir);
                let code = status.code().unwrap_or(-1);
                let tail = read_tail_lines(&log_path, 30);
                let msg = if tail.is_empty() {
                    format!("headroom proxy exited early (code={code}) — see proxy.log")
                } else {
                    format!("headroom proxy exited early (code={code}) — {tail}")
                };
                return json_response(
                    500,
                    &json!({ "error": msg, "code": "EARLY_EXIT", "logTail": tail }),
                    &[],
                );
            }
            Err(e) => {
                clear_headroom_pid(&state.config.data_dir);
                return json_response(
                    500,
                    &json!({ "error": format!("headroom proxy status check failed: {e}"), "code": "EARLY_EXIT" }),
                    &[],
                );
            }
            Ok(None) => {}
        }

        if let Ok(client) = state.http.client_for(&health_url, None) {
            let healthy =
                tokio::time::timeout(Duration::from_millis(500), client.get(&health_url).send())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .is_some_and(|r| r.status().is_success());
            if healthy {
                break;
            }
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        tokio::time::sleep(remaining.min(Duration::from_millis(250))).await;
    }

    // Final crash check at the end of the 8s window
    if let Ok(Some(status)) = child.try_wait() {
        clear_headroom_pid(&state.config.data_dir);
        let code = status.code().unwrap_or(-1);
        let tail = read_tail_lines(&log_path, 30);
        let msg = if tail.is_empty() {
            format!("headroom proxy exited early (code={code}) — see proxy.log")
        } else {
            format!("headroom proxy exited early (code={code}) — {tail}")
        };
        return json_response(
            500,
            &json!({ "error": msg, "code": "EARLY_EXIT", "logTail": tail }),
            &[],
        );
    }

    if let Ok(mut g) = HEADROOM_STATE.lock() {
        g.pid = Some(pid);
        g.child = Some(child);
    }

    json_response(
        200,
        &json!({ "success": true, "pid": pid, "alreadyRunning": false }),
        &[],
    )
}

/// `POST /api/headroom/stop` (reference: `src/app/api/headroom/stop/route.js`).
pub async fn headroom_stop(State(state): State<AppState>) -> Response {
    match stop_headroom_proxy_internal(&state.config.data_dir).await {
        HeadroomStopOutcome::Stopped(pid) => {
            json_response(200, &json!({ "stopped": true, "pid": pid }), &[])
        }
        HeadroomStopOutcome::NotRunning => json_response(
            409,
            &json!({ "stopped": false, "reason": "not_running" }),
            &[],
        ),
    }
}

/// `POST /api/headroom/restart` (reference: `src/app/api/headroom/restart/route.js`).
pub async fn headroom_restart(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let _ = stop_headroom_proxy_internal(&state.config.data_dir).await;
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
        &json!({ "error": "No login session for this provider", "provider": provider }),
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
///
/// The reference spawns a detached `npm i -g` updater and exits; a single static binary
/// replaces itself instead, then exits so the relaunched child binds the port.
pub async fn version_update() -> Response {
    let (updated, from, to) = match crate::update::run(false).await {
        Ok(v) => v,
        Err(msg) => return json_response(500, &json!({ "success": false, "message": msg }), &[]),
    };
    if !updated {
        return json_response(
            200,
            &json!({
                "success": false,
                "message": format!("Already up to date (v{from}); latest is {to}"),
            }),
            &[],
        );
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => {
            return json_response(
                500,
                &json!({ "success": false, "message": e.to_string() }),
                &[],
            )
        }
    };
    if let Err(e) = crate::update::relaunch(&exe) {
        return json_response(500, &json!({ "success": false, "message": e }), &[]);
    }
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        std::process::exit(0);
    });
    json_response(
        200,
        &json!({
            "success": true,
            "message": "Updater started. This app will exit shortly.",
            "version": to,
        }),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_cloudflared_quick_tunnel_url_and_ignores_api_host() {
        let stderr = r#"
2026-04-01T10:00:00Z INF Requesting new quick Tunnel on trycloudflare.com...
2026-04-01T10:00:01Z DBG POST https://api.trycloudflare.com/tunnel
2026-04-01T10:00:03Z INF +--------------------------------------------------------------------------------------------+
2026-04-01T10:00:03Z INF |  Your quick Tunnel has been created! Visit it at (it may take some time to be reachable):  |
2026-04-01T10:00:03Z INF |  https://foo-bar-123.trycloudflare.com                                                     |
2026-04-01T10:00:03Z INF +--------------------------------------------------------------------------------------------+
"#;
        assert_eq!(
            parse_quick_tunnel_url(stderr).as_deref(),
            Some("https://foo-bar-123.trycloudflare.com")
        );

        // api.trycloudflare.com alone must be ignored
        assert_eq!(
            parse_quick_tunnel_url("DBG POST https://api.trycloudflare.com/tunnel"),
            None
        );

        // When multiple quick-tunnel URLs appear in one chunk, returns the latest
        let multi =
            "old https://first-one.trycloudflare.com -> new https://Upper-Case-9.trycloudflare.com";
        assert_eq!(
            parse_quick_tunnel_url(multi).as_deref(),
            Some("https://upper-case-9.trycloudflare.com")
        );
    }

    #[test]
    fn parses_tailscale_auth_url_and_funnel_not_enabled_url() {
        let login_stderr =
            "\nTo authenticate, visit:\n\n\thttps://login.tailscale.com/a/1a2b3c4d5e6f\n\n";
        assert_eq!(
            parse_tailscale_auth_url(login_stderr).as_deref(),
            Some("https://login.tailscale.com/a/1a2b3c4d5e6f")
        );
        assert_eq!(parse_tailscale_auth_url("Success."), None);

        let funnel_stderr = r#"
Funnel is not enabled on your tailnet.
To enable, visit:

         https://login.tailscale.com/f/funnel?node=nABC123XYZ

Waiting for Funnel to be enabled...
"#;
        assert_eq!(
            parse_tailscale_funnel_enable_url(funnel_stderr).as_deref(),
            Some("https://login.tailscale.com/f/funnel?node=nABC123XYZ")
        );
        assert_eq!(
            parse_tailscale_funnel_enable_url(
                "Available on the internet: https://abc.tail123.ts.net"
            ),
            None
        );
    }

    #[test]
    fn tunnel_state_json_and_pid_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();

        assert!(load_tunnel_state_file(data_dir).is_none());

        let doc = TunnelStateFile {
            short_id: "k7m9p2".to_string(),
            tunnel_url: Some("https://foo-bar-123.trycloudflare.com".to_string()),
            public_url: Some("https://rk7m9p2.abc-tunnel.us".to_string()),
            pid: Some(42424),
            updated_at: Some("2026-04-01T12:00:00Z".to_string()),
        };
        save_tunnel_state_file(data_dir, &doc).unwrap();
        let loaded = load_tunnel_state_file(data_dir).unwrap();
        assert_eq!(loaded, doc);

        // Verify backward compatibility with minimal JS state.json
        std::fs::write(
            tunnel_state_path(data_dir),
            r#"{"shortId":"abc234","tunnelUrl":null}"#,
        )
        .unwrap();
        let compat = load_tunnel_state_file(data_dir).unwrap();
        assert_eq!(compat.short_id, "abc234");
        assert_eq!(compat.tunnel_url, None);
        assert_eq!(compat.pid, None);

        // cloudflared.pid lifecycle with expected-PID guard
        save_cloudflared_pid(data_dir, 9911);
        assert_eq!(load_cloudflared_pid(data_dir), Some(9911));
        assert!(!clear_cloudflared_pid(data_dir, Some(1234)));
        assert_eq!(load_cloudflared_pid(data_dir), Some(9911));
        assert!(clear_cloudflared_pid(data_dir, Some(9911)));
        assert_eq!(load_cloudflared_pid(data_dir), None);
    }

    #[test]
    fn headroom_proxy_pid_and_log_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path();

        assert_eq!(read_headroom_pid(data_dir), None);
        write_headroom_pid(data_dir, 55123).unwrap();
        assert_eq!(read_headroom_pid(data_dir), Some(55123));

        {
            let mut log = open_headroom_log_append(data_dir).unwrap();
            writeln!(log, "line 1").unwrap();
            writeln!(log, "line 2").unwrap();
        }
        {
            let mut log = open_headroom_log_append(data_dir).unwrap();
            writeln!(log, "line 3").unwrap();
            writeln!(log, "Traceback: ImportError").unwrap();
        }
        let log_path = headroom_log_path(data_dir);
        assert_eq!(
            read_tail_lines(&log_path, 2),
            "line 3\nTraceback: ImportError"
        );
        assert_eq!(
            read_tail_lines(&log_path, 10),
            "line 1\nline 2\nline 3\nTraceback: ImportError"
        );

        clear_headroom_pid(data_dir);
        assert_eq!(read_headroom_pid(data_dir), None);
    }

    #[test]
    fn cloudflared_download_url_mapping_per_os_and_arch() {
        assert_eq!(
            cloudflared_download_url_for("darwin", "x64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-amd64.tgz"
        );
        assert_eq!(
            cloudflared_download_url_for("macos", "aarch64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-arm64.tgz"
        );
        assert_eq!(
            cloudflared_download_url_for("windows", "x86_64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe"
        );
        assert_eq!(
            cloudflared_download_url_for("win32", "ia32").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-386.exe"
        );
        assert_eq!(
            cloudflared_download_url_for("windows", "aarch64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-386.exe"
        );
        assert_eq!(
            cloudflared_download_url_for("linux", "x86_64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64"
        );
        assert_eq!(
            cloudflared_download_url_for("linux", "aarch64").unwrap(),
            "https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64"
        );
        assert!(cloudflared_download_url_for("freebsd", "x86_64").is_err());
    }

    #[test]
    fn short_id_and_dns_query_helpers() {
        let id = generate_short_id();
        assert_eq!(id.len(), SHORT_ID_LENGTH);
        assert!(id.bytes().all(|b| SHORT_ID_CHARS.contains(&b)));
        assert_eq!(
            public_url_for_short_id("abc234"),
            "https://rabc234.abc-tunnel.us"
        );

        let pkt = build_dns_a_query("foo.trycloudflare.com", 0x1234).unwrap();
        assert_eq!(&pkt[0..2], &[0x12, 0x34]);
        assert!(pkt.ends_with(&[0, 0, 1, 0, 1]));
        assert!(build_dns_a_query("", 1).is_none());
    }

    #[test]
    fn mitm_sudo_password_aes_gcm_decrypt_compat() {
        let tmp = tempfile::tempdir().unwrap();
        let machine_id = "test-machine-uuid-1234";
        std::fs::write(tmp.path().join("machine-id"), machine_id).unwrap();

        let mut hasher = Sha256::new();
        hasher.update(machine_id.as_bytes());
        hasher.update(MITM_PWD_ENCRYPT_SALT.as_bytes());
        let key_bytes: [u8; 32] = hasher.finalize().into();

        let iv = [7u8; 12];
        let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).unwrap();
        let key = LessSafeKey::new(unbound);
        let mut buf = b"super-secret-sudo".to_vec();
        let tag = key
            .seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut buf)
            .unwrap();
        let stored = format!(
            "{}:{}:{}",
            hex::encode(iv),
            hex::encode(tag.as_ref()),
            hex::encode(&buf)
        );

        assert_eq!(
            decrypt_mitm_sudo_password(tmp.path(), &stored).as_deref(),
            Some("super-secret-sudo")
        );
        assert_eq!(decrypt_mitm_sudo_password(tmp.path(), "bad:format"), None);
    }
}

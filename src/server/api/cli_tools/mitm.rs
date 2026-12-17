//! Antigravity MITM manager (`antigravity-mitm`) and model alias (`antigravity-mitm/alias`) routes
//! (reference: `src/app/api/cli-tools/antigravity-mitm/route.js`,
//! `src/app/api/cli-tools/antigravity-mitm/alias/route.js`,
//! `src/mitm/manager.js`, `src/mitm/dns/dnsConfig.js`,
//! `src/mitm/cert/install.js`, `src/lib/mitmAliasCache.js`,
//! `src/shared/constants/mitmToolHosts.js`).

use super::common::{is_truthy, non_empty_str, value_to_js_string};
use crate::db::kv::scope;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use base64::Engine as _;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::process::Command;

const DEFAULT_MITM_ROUTER_BASE: &str = "http://localhost:20128";
const ROOT_CA_CN: &str = "9Router MITM Root CA";

/// Per-tool DNS hosts from `src/shared/constants/mitmToolHosts.js` (exact order).
pub const TOOL_HOSTS: &[(&str, &[&str])] = &[
    (
        "antigravity",
        &[
            "daily-cloudcode-pa.googleapis.com",
            "cloudcode-pa.googleapis.com",
        ],
    ),
    ("copilot", &["api.individual.githubcopilot.com"]),
    (
        "kiro",
        &[
            "runtime.us-east-1.kiro.dev",
            "q.us-east-1.amazonaws.com",
            "codewhisperer.us-east-1.amazonaws.com",
        ],
    ),
    ("cursor", &["api2.cursor.sh"]),
];

static CACHED_SUDO_PASSWORD: LazyLock<Mutex<Option<String>>> = LazyLock::new(|| Mutex::new(None));

fn get_cached_password() -> Option<String> {
    CACHED_SUDO_PASSWORD
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .filter(|s| !s.is_empty())
}

fn set_cached_password(pwd: Option<String>) {
    if let Ok(mut g) = CACHED_SUDO_PASSWORD.lock() {
        *g = pwd.filter(|s| !s.is_empty());
    }
}

fn mitm_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("mitm")
}

fn hosts_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| r"C:\Windows".to_string());
        PathBuf::from(root)
            .join("System32")
            .join("drivers")
            .join("etc")
            .join("hosts")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/etc/hosts")
    }
}

fn new_cmd(program: &str) -> Command {
    let mut c = Command::new(program);
    #[cfg(windows)]
    {
        c.creation_flags(0x0800_0000);
    }
    c
}

/// `normalizeMitmRouterBaseUrlInput(input)` from `antigravity-mitm/route.js`.
pub fn normalize_mitm_router_base_url_input(input: Option<&Value>) -> Result<String, &'static str> {
    let Some(val) = input.filter(|v| !v.is_null()) else {
        return Ok(DEFAULT_MITM_ROUTER_BASE.to_string());
    };
    let s = value_to_js_string(val);
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(DEFAULT_MITM_ROUTER_BASE.to_string());
    }
    let stripped = trimmed.trim_end_matches('/');
    let parsed = url::Url::parse(stripped).map_err(|_| "Invalid MITM router URL")?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Err("MITM router URL must use http or https");
    }
    Ok(stripped.to_string())
}

async fn check_is_admin() -> bool {
    #[cfg(windows)]
    {
        let status = tokio::time::timeout(
            Duration::from_secs(3),
            new_cmd("net")
                .arg("session")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        matches!(status, Ok(Ok(s)) if s.success())
    }
    #[cfg(not(windows))]
    {
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            new_cmd("id")
                .arg("-u")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await;
        matches!(out, Ok(Ok(o)) if o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "0")
    }
}

async fn is_sudo_available() -> bool {
    if cfg!(windows) {
        return false;
    }
    let status = tokio::time::timeout(
        Duration::from_secs(3),
        new_cmd("sh")
            .args(["-c", "command -v sudo"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
    matches!(status, Ok(Ok(s)) if s.success())
}

async fn can_run_sudo_without_password() -> bool {
    if cfg!(windows) || !is_sudo_available().await {
        return true;
    }
    let status = tokio::time::timeout(
        Duration::from_secs(3),
        new_cmd("sudo")
            .args(["-n", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
    matches!(status, Ok(Ok(s)) if s.success())
}

async fn is_sudo_password_required() -> bool {
    !cfg!(windows) && is_sudo_available().await && !can_run_sudo_without_password().await
}

async fn is_process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let out = tokio::time::timeout(
            Duration::from_secs(3),
            new_cmd("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await;
        if let Ok(Ok(o)) = out {
            let text = String::from_utf8_lossy(&o.stdout);
            return text.contains(&format!("\"{pid}\""));
        }
        false
    }
    #[cfg(not(windows))]
    {
        let status = tokio::time::timeout(
            Duration::from_secs(3),
            new_cmd("kill")
                .args(["-0", &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        matches!(status, Ok(Ok(s)) if s.success())
    }
}

/// Pure-Rust RFC 3174 SHA-1 (used only for X.509 certificate thumbprint lookup in OS cert stores).
pub fn sha1_hex_upper(data: &[u8]) -> String {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let base = i * 4;
            *slot = u32::from_be_bytes([
                chunk[base],
                chunk[base + 1],
                chunk[base + 2],
                chunk[base + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC_u32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    format!("{h0:08X}{h1:08X}{h2:08X}{h3:08X}{h4:08X}")
}

fn cert_sha1_fingerprint(cert_path: &Path) -> Option<String> {
    let pem = std::fs::read_to_string(cert_path).ok()?;
    let mut b64 = String::new();
    for line in pem.lines() {
        let t = line.trim();
        if t.starts_with("-----") && t.ends_with("-----") {
            continue;
        }
        b64.push_str(t);
    }
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    Some(sha1_hex_upper(&der))
}

async fn check_cert_installed(cert_path: &Path) -> bool {
    #[cfg(windows)]
    {
        let Some(fp) = cert_sha1_fingerprint(cert_path) else {
            return false;
        };
        let status = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("certutil")
                .args(["-store", "Root", &fp])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        matches!(status, Ok(Ok(s)) if s.success())
    }
    #[cfg(target_os = "macos")]
    {
        let Some(fp) = cert_sha1_fingerprint(cert_path) else {
            return false;
        };
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("security")
                .args([
                    "find-certificate",
                    "-a",
                    "-c",
                    ROOT_CA_CN,
                    "-Z",
                    "/Library/Keychains/System.keychain",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await;
        let Ok(Ok(o)) = out else {
            return false;
        };
        if !o.status.success() {
            return false;
        }
        let stdout = String::from_utf8_lossy(&o.stdout).to_ascii_uppercase();
        if !stdout.contains(&fp) {
            return false;
        }
        let verify = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("security")
                .args([
                    "verify-cert",
                    "-c",
                    &cert_path.to_string_lossy(),
                    "-p",
                    "ssl",
                    "-k",
                    "/Library/Keychains/System.keychain",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status(),
        )
        .await;
        matches!(verify, Ok(Ok(s)) if s.success())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = cert_path;
        let dirs = [
            "/usr/local/share/ca-certificates",
            "/etc/ca-certificates/trust-source/anchors",
            "/etc/pki/ca-trust/source/anchors",
            "/etc/pki/trust/anchors",
        ];
        let target_dir = dirs
            .iter()
            .copied()
            .find(|d| Path::new(d).exists())
            .unwrap_or(dirs[0]);
        Path::new(target_dir).join("9router-root-ca.crt").exists()
    }
}

pub fn check_all_dns_status() -> Map<String, Value> {
    let hosts_content = std::fs::read_to_string(hosts_file_path()).unwrap_or_default();
    let mut result = Map::new();
    for &(tool, hosts) in TOOL_HOSTS {
        let active = !hosts_content.is_empty() && hosts.iter().all(|h| hosts_content.contains(h));
        result.insert(tool.to_string(), Value::Bool(active));
    }
    result
}

struct MitmStatus {
    running: bool,
    pid: Option<u32>,
    cert_exists: bool,
    cert_trusted: bool,
    dns_status: Map<String, Value>,
}

async fn get_mitm_status(data_dir: &Path) -> MitmStatus {
    let dir = mitm_dir(data_dir);
    let pid_file = dir.join(".mitm.pid");
    let mut running = false;
    let mut pid: Option<u32> = None;

    if let Ok(raw) = tokio::fs::read_to_string(&pid_file).await {
        if let Ok(saved_pid) = raw.trim().parse::<u32>() {
            if saved_pid > 0 && is_process_alive(saved_pid).await {
                running = true;
                pid = Some(saved_pid);
            } else {
                let _ = tokio::fs::remove_file(&pid_file).await;
            }
        }
    }

    let dns_status = check_all_dns_status();
    let root_ca = dir.join("rootCA.crt");
    let cert_exists = root_ca.exists();
    let cert_trusted = if cert_exists {
        check_cert_installed(&root_ca).await
    } else {
        false
    };

    MitmStatus {
        running,
        pid,
        cert_exists,
        cert_trusted,
        dns_status,
    }
}

#[cfg(not(windows))]
async fn exec_with_password(command: &str, password: &str) -> Result<String, String> {
    use tokio::io::AsyncWriteExt;
    let use_sudo = is_sudo_available().await;
    let mut child = if use_sudo {
        new_cmd("sudo")
            .args(["-S", "sh", "-c", command])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?
    } else {
        new_cmd("sh")
            .args(["-c", command])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?
    };

    if use_sudo {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{password}\n").as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    }

    let output = child.wait_with_output().await.map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err(format!("Exit code {:?}", output.status.code()))
        } else {
            Err(stderr)
        }
    }
}

#[cfg(windows)]
fn atomic_write_hosts_win(target: &Path, original: &str, new_content: &str) -> Result<(), String> {
    let tmp_new = PathBuf::from(format!("{}.9router.new", target.to_string_lossy()));
    let tmp_bak = PathBuf::from(format!("{}.9router.bak", target.to_string_lossy()));
    std::fs::write(&tmp_new, new_content).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&tmp_bak);
    if let Err(e) = std::fs::rename(target, &tmp_bak) {
        let _ = std::fs::remove_file(&tmp_new);
        return Err(e.to_string());
    }
    if let Err(e) = std::fs::rename(&tmp_new, target) {
        if std::fs::rename(&tmp_bak, target).is_err() {
            let _ = std::fs::write(target, original);
        }
        let _ = std::fs::remove_file(&tmp_new);
        return Err(e.to_string());
    }
    let _ = std::fs::remove_file(&tmp_bak);
    Ok(())
}

async fn add_dns_entry(tool: &str, sudo_password: &str) -> Result<(), String> {
    let Some((_, hosts)) = TOOL_HOSTS.iter().find(|&&(t, _)| t == tool) else {
        return Err(format!("Unknown tool: {tool}"));
    };
    let hosts_path = hosts_file_path();
    let current = tokio::fs::read_to_string(&hosts_path)
        .await
        .map_err(|e| format!("Failed to add DNS entry: {e}"))?;
    let to_add: Vec<&&str> = hosts.iter().filter(|&&h| !current.contains(h)).collect();
    if to_add.is_empty() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let _ = sudo_password;
        let trimmed = current.trim_end_matches(['\r', '\n', ' ', '\t']);
        let append = to_add
            .iter()
            .map(|h| format!("127.0.0.1 {h}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        let next = format!("{trimmed}\r\n{append}\r\n");
        atomic_write_hosts_win(&hosts_path, &current, &next)
            .map_err(|e| format!("Failed to add DNS entry: {e}"))?;
        let _ = new_cmd("ipconfig")
            .arg("/flushdns")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let trimmed = current.trim_end_matches(['\r', '\n', ' ', '\t']);
        let append = to_add
            .iter()
            .map(|h| format!("127.0.0.1 {h}"))
            .collect::<Vec<_>>()
            .join("\n");
        let next = format!("{trimmed}\n{append}\n");
        let escaped = next.replace('\'', "'\\''");
        let cmd = format!(
            "printf '%s' '{escaped}' | tee {} > /dev/null",
            hosts_path.to_string_lossy()
        );
        exec_with_password(&cmd, sudo_password).await.map_err(|e| {
            if e.contains("incorrect password") {
                "Wrong sudo password".to_string()
            } else {
                format!("Failed to add DNS entry: {e}")
            }
        })?;
        flush_dns_unix(sudo_password).await;
        Ok(())
    }
}

async fn remove_dns_entry(tool: &str, sudo_password: &str) -> Result<(), String> {
    let Some((_, hosts)) = TOOL_HOSTS.iter().find(|&&(t, _)| t == tool) else {
        return Err(format!("Unknown tool: {tool}"));
    };
    let hosts_path = hosts_file_path();
    let current = match tokio::fs::read_to_string(&hosts_path).await {
        Ok(s) => s,
        Err(_) => return Ok(()),
    };
    let to_remove: Vec<&&str> = hosts.iter().filter(|&&h| current.contains(h)).collect();
    if to_remove.is_empty() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let _ = sudo_password;
        let filtered: Vec<&str> = current
            .lines()
            .filter(|line| !to_remove.iter().any(|&&h| line.contains(h)))
            .collect();
        let next = format!(
            "{}\r\n",
            filtered
                .join("\r\n")
                .trim_end_matches(['\r', '\n', ' ', '\t'])
        );
        atomic_write_hosts_win(&hosts_path, &current, &next)
            .map_err(|e| format!("Failed to remove DNS entry: {e}"))?;
        let _ = new_cmd("ipconfig")
            .arg("/flushdns")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let filtered: Vec<&str> = current
            .lines()
            .filter(|line| !to_remove.iter().any(|&&h| line.contains(h)))
            .collect();
        let next = format!(
            "{}\n",
            filtered
                .join("\n")
                .trim_end_matches(['\r', '\n', ' ', '\t'])
        );
        let escaped = next.replace('\'', "'\\''");
        let cmd = format!(
            "printf '%s' '{escaped}' | tee {} > /dev/null",
            hosts_path.to_string_lossy()
        );
        exec_with_password(&cmd, sudo_password).await.map_err(|e| {
            if e.contains("incorrect password") {
                "Wrong sudo password".to_string()
            } else {
                format!("Failed to remove DNS entry: {e}")
            }
        })?;
        flush_dns_unix(sudo_password).await;
        Ok(())
    }
}

#[cfg(not(windows))]
async fn flush_dns_unix(sudo_password: &str) {
    #[cfg(target_os = "macos")]
    let _ = exec_with_password(
        "dscacheutil -flushcache && killall -HUP mDNSResponder",
        sudo_password,
    )
    .await;
    #[cfg(not(target_os = "macos"))]
    let _ = exec_with_password("resolvectl flush-caches 2>/dev/null || true", sudo_password).await;
}

async fn trust_cert_in_os_store(data_dir: &Path, sudo_password: &str) -> Result<(), String> {
    let cert_path = mitm_dir(data_dir).join("rootCA.crt");
    if !cert_path.exists() {
        return Err("Root CA not found. Start server first to generate it.".to_string());
    }
    if check_cert_installed(&cert_path).await {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let _ = sudo_password;
        let _ = new_cmd("certutil")
            .args(["-delstore", "Root", ROOT_CA_CN])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
        let out = new_cmd("certutil")
            .args(["-addstore", "Root", &cert_path.to_string_lossy()])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .await
            .map_err(|e| format!("Failed to install certificate: {e}"))?;
        if !out.status.success() {
            let err_text = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(format!("Failed to install certificate: {err_text}"));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let cp = cert_path.to_string_lossy();
        let cmd = format!(
            "security delete-certificate -c \"{ROOT_CA_CN}\" /Library/Keychains/System.keychain 2>/dev/null || true && security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain \"{cp}\""
        );
        exec_with_password(&cmd, sudo_password).await.map_err(|e| {
            if e.contains("canceled") {
                "User canceled authorization".to_string()
            } else {
                "Certificate install failed".to_string()
            }
        })?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if !is_sudo_available().await {
            return Ok(());
        }
        let candidates = [
            ("/usr/local/share/ca-certificates", "update-ca-certificates"),
            (
                "/etc/ca-certificates/trust-source/anchors",
                "update-ca-trust",
            ),
            ("/etc/pki/ca-trust/source/anchors", "update-ca-trust"),
            ("/etc/pki/trust/anchors", "update-ca-certificates"),
        ];
        let (dir, update_cmd) = candidates
            .iter()
            .copied()
            .find(|(d, _)| Path::new(d).exists())
            .unwrap_or(candidates[0]);
        let cp = cert_path.to_string_lossy();
        let dest = format!("{dir}/9router-root-ca.crt");
        let cmd = format!("cp \"{cp}\" \"{dest}\" && ({update_cmd} 2>/dev/null || true)");
        exec_with_password(&cmd, sudo_password)
            .await
            .map_err(|e| format!("Certificate install failed: {e}"))?;
        Ok(())
    }
}

async fn get_port_443_owner() -> Option<(u32, String)> {
    #[cfg(windows)]
    {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("powershell")
                .args([
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    "$c = Get-NetTCPConnection -LocalPort 443 -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) { $c.OwningProcess } else { 0 }",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        let pid = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u32>()
            .ok()?;
        if pid <= 4 {
            return None;
        }
        let tl = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        let line = String::from_utf8_lossy(&tl.stdout);
        let name = line
            .split('"')
            .nth(1)
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        Some((pid, name))
    }
    #[cfg(not(windows))]
    {
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("lsof")
                .args(["-nP", "-iTCP:443", "-sTCP:LISTEN", "-t"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let pid = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()?
            .trim()
            .parse::<u32>()
            .ok()?;
        let ps = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd("ps")
                .args(["-p", &pid.to_string(), "-o", "comm="])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .output(),
        )
        .await
        .ok()?
        .ok()?;
        let raw_name = String::from_utf8_lossy(&ps.stdout).trim().to_string();
        let short_name = raw_name
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        Some((pid, short_name))
    }
}

async fn kill_pid(pid: u32, force: bool, sudo_password: &str) {
    #[cfg(windows)]
    {
        let _ = sudo_password;
        let mut args = Vec::new();
        if force {
            args.push("/F".to_string());
        }
        args.push("/PID".to_string());
        args.push(pid.to_string());
        let _ = new_cmd("taskkill")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(windows))]
    {
        let sig = if force { "SIGKILL" } else { "SIGTERM" };
        let cmd = format!("pkill -{sig} -P {pid} 2>/dev/null; kill -{sig} {pid} 2>/dev/null");
        if !sudo_password.is_empty() || is_sudo_available().await {
            let _ = exec_with_password(&cmd, sudo_password).await;
        } else {
            let _ = new_cmd("sh")
                .args(["-c", &cmd])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
    }
}

async fn save_dns_tool_state(state: &AppState, tool: &str, enabled: bool) {
    if let Ok(settings) = state.db.get_settings().await {
        let mut next = settings
            .get("dnsToolEnabled")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        next.insert(tool.to_string(), Value::Bool(enabled));
        let mut updates = Map::new();
        updates.insert("dnsToolEnabled".into(), Value::Object(next));
        let _ = state.db.update_settings(updates).await;
    }
}

/// Write `DATA_DIR/mitm/aliases.json` atomically (`writeAliasForTool` in `mitmAliasCache.js`).
fn write_alias_cache_for_tool(data_dir: &Path, tool: &str, mappings: &Map<String, Value>) {
    let dir = mitm_dir(data_dir);
    let cache_file = dir.join("aliases.json");
    let mut current = std::fs::read_to_string(&cache_file)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    current.insert(tool.to_string(), Value::Object(mappings.clone()));
    if std::fs::create_dir_all(&dir).is_ok() {
        let tmp = dir.join("aliases.json.tmp");
        if let Ok(text) = serde_json::to_string_pretty(&Value::Object(current)) {
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &cache_file);
            }
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// Route handlers: `/api/cli-tools/antigravity-mitm`
// ══════════════════════════════════════════════════════════════════════════════

/// `GET /api/cli-tools/antigravity-mitm`
pub async fn mitm_get(State(state): State<AppState>) -> Response {
    let result: Result<Response, String> = async {
        let status = get_mitm_status(&state.config.data_dir).await;
        let settings = state.db.get_settings().await.unwrap_or_default();
        let has_encrypted = settings
            .str_key("mitmSudoEncrypted")
            .is_some_and(|s| !s.is_empty());
        let has_cached_password = get_cached_password().is_some() || has_encrypted;
        let is_win = cfg!(windows);
        let sudo_req = is_sudo_password_required().await;
        let is_admin = check_is_admin().await;
        let mitm_router_base_url = settings
            .str_key("mitmRouterBaseUrl")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MITM_ROUTER_BASE);

        Ok(json_response(
            200,
            &json!({
                "running": status.running,
                "pid": status.pid,
                "certExists": status.cert_exists,
                "certTrusted": status.cert_trusted,
                "dnsStatus": Value::Object(status.dns_status),
                "hasCachedPassword": has_cached_password,
                "isWin": is_win,
                "needsSudoPassword": !is_win && !has_cached_password && sudo_req,
                "isAdmin": is_admin,
                "mitmRouterBaseUrl": mitm_router_base_url,
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error getting MITM status");
            json_response(500, &json!({ "error": "Failed to get MITM status" }), &[])
        }
    }
}

/// `POST /api/cli-tools/antigravity-mitm`
pub async fn mitm_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let api_key = non_empty_str(body.get("apiKey"));
        let sudo_password = non_empty_str(body.get("sudoPassword"));
        let force_kill_port_443 = is_truthy(body.get("forceKillPort443"));
        let is_win = cfg!(windows);

        let pwd = sudo_password
            .map(str::to_string)
            .or_else(get_cached_password)
            .unwrap_or_default();

        let sudo_req = is_sudo_password_required().await;
        let requires_sudo_pwd = !is_win && pwd.is_empty() && sudo_req;

        if api_key.is_none() || requires_sudo_pwd {
            let msg = if api_key.is_none() {
                "Missing apiKey"
            } else {
                "Missing sudoPassword"
            };
            return Ok(json_response(400, &json!({ "error": msg }), &[]));
        }

        let is_admin = check_is_admin().await;
        let has_privilege = if is_admin {
            true
        } else if is_win {
            false
        } else if !sudo_req {
            true
        } else {
            !pwd.is_empty()
        };
        if !has_privilege {
            let msg = if is_win {
                "Administrator required — restart 9Router as Administrator"
            } else {
                "Root or sudo password required to start MITM"
            };
            return Ok(json_response(403, &json!({ "error": msg }), &[]));
        }

        if let Some(raw_router_url) = body.get("mitmRouterBaseUrl").filter(|v| !v.is_null()) {
            match normalize_mitm_router_base_url_input(Some(raw_router_url)) {
                Ok(normalized) => {
                    let mut updates = Map::new();
                    updates.insert("mitmRouterBaseUrl".into(), json!(normalized));
                    let _ = state.db.update_settings(updates).await;
                }
                Err(msg) => {
                    return Ok(json_response(400, &json!({ "error": msg }), &[]));
                }
            }
        }

        // Reuse an already-running MITM process if PID_FILE points to a live process.
        let status = get_mitm_status(&state.config.data_dir).await;
        if status.running {
            let mut updates = Map::new();
            updates.insert("mitmEnabled".into(), json!(true));
            let _ = state.db.update_settings(updates).await;
            if !is_win {
                set_cached_password(Some(pwd));
            }
            return Ok(json_response(
                200,
                &json!({
                    "success": true,
                    "running": true,
                    "pid": status.pid,
                }),
                &[],
            ));
        }

        // Check port 443 conflict before starting.
        if let Some((owner_pid, owner_name)) = get_port_443_owner().await {
            if force_kill_port_443 {
                kill_pid(owner_pid, true, &pwd).await;
                tokio::time::sleep(Duration::from_millis(800)).await;
            } else {
                return Ok(json_response(
                    409,
                    &json!({
                        "error": format!("Port 443 is already in use by \"{owner_name}\" (PID {owner_pid})."),
                        "code": "PORT_443_BUSY",
                        "portOwner": { "pid": owner_pid, "name": owner_name },
                    }),
                    &[],
                ));
            }
        }

        // Spawn external MITM server script when explicitly configured via MITM_SERVER_PATH.
        let Some(server_path) = std::env::var("MITM_SERVER_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .filter(|p| p.exists())
        else {
            return Err(
                "MITM server.js not found. Set MITM_SERVER_PATH to a 9router MITM server bundle to run the port-443 MITM listener."
                    .to_string(),
            );
        };

        let settings = state.db.get_settings().await.unwrap_or_default();
        let mitm_router_base = settings
            .str_key("mitmRouterBaseUrl")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_MITM_ROUTER_BASE)
            .trim_end_matches('/')
            .to_string();

        let api_key_str = api_key.unwrap_or_default();
        let dir = mitm_dir(&state.config.data_dir);
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| e.to_string())?;

        let child = new_cmd("node")
            .arg(&server_path)
            .current_dir(std::env::temp_dir())
            .env("ROUTER_API_KEY", api_key_str)
            .env("NODE_ENV", "production")
            .env("MITM_ROUTER_BASE", &mitm_router_base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn MITM server: {e}"))?;

        let pid = child.id();
        if let Some(p) = pid {
            let _ = tokio::fs::write(dir.join(".mitm.pid"), p.to_string()).await;
        }
        let mut updates = Map::new();
        updates.insert("mitmEnabled".into(), json!(true));
        let _ = state.db.update_settings(updates).await;
        if !is_win {
            set_cached_password(Some(pwd));
        }

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "running": true,
                "pid": pid,
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error starting MITM server");
            let msg = if e.is_empty() {
                "Failed to start MITM server".to_string()
            } else {
                e
            };
            json_response(500, &json!({ "error": msg }), &[])
        }
    }
}

/// `DELETE /api/cli-tools/antigravity-mitm`
pub async fn mitm_delete(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
        let sudo_password = non_empty_str(body.get("sudoPassword"));
        let is_win = cfg!(windows);
        let pwd = sudo_password
            .map(str::to_string)
            .or_else(get_cached_password)
            .unwrap_or_default();

        if !is_win && pwd.is_empty() && is_sudo_password_required().await {
            return Ok(json_response(
                400,
                &json!({ "error": "Missing sudoPassword" }),
                &[],
            ));
        }

        let dir = mitm_dir(&state.config.data_dir);
        let pid_file = dir.join(".mitm.pid");
        if let Ok(raw) = tokio::fs::read_to_string(&pid_file).await {
            if let Ok(pid) = raw.trim().parse::<u32>() {
                if pid > 0 && is_process_alive(pid).await {
                    kill_pid(pid, false, &pwd).await;
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    if is_process_alive(pid).await {
                        kill_pid(pid, true, &pwd).await;
                    }
                }
            }
        }

        for &(tool, _) in TOOL_HOSTS {
            let _ = remove_dns_entry(tool, &pwd).await;
        }

        let _ = tokio::fs::remove_file(&pid_file).await;
        let _ = tokio::fs::remove_file(dir.join(".mitm.lock")).await;

        let mut updates = Map::new();
        updates.insert("mitmEnabled".into(), json!(false));
        let _ = state.db.update_settings(updates).await;

        if !is_win {
            if let Some(sp) = sudo_password {
                set_cached_password(Some(sp.to_string()));
            }
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "running": false }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error stopping MITM server");
            let msg = if e.is_empty() {
                "Failed to stop MITM server".to_string()
            } else {
                e
            };
            json_response(500, &json!({ "error": msg }), &[])
        }
    }
}

/// `PATCH /api/cli-tools/antigravity-mitm`
pub async fn mitm_patch(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let tool = non_empty_str(body.get("tool"));
        let action = non_empty_str(body.get("action"));
        let sudo_password = non_empty_str(body.get("sudoPassword"));
        let is_win = cfg!(windows);

        let pwd = sudo_password
            .map(str::to_string)
            .or_else(get_cached_password)
            .unwrap_or_default();

        let (Some(tool), Some(action)) = (tool, action) else {
            return Ok(json_response(
                400,
                &json!({ "error": "tool and action required" }),
                &[],
            ));
        };

        let sudo_req = is_sudo_password_required().await;
        if !is_win && pwd.is_empty() && sudo_req {
            return Ok(json_response(
                400,
                &json!({ "error": "Missing sudoPassword" }),
                &[],
            ));
        }

        let is_admin = check_is_admin().await;
        let has_privilege = if is_admin {
            true
        } else if is_win {
            false
        } else if !sudo_req {
            true
        } else {
            !pwd.is_empty()
        };
        if !has_privilege {
            let msg = if is_win {
                "Administrator required — restart 9Router as Administrator"
            } else {
                "Root or sudo password required to modify DNS"
            };
            return Ok(json_response(403, &json!({ "error": msg }), &[]));
        }

        match action {
            "enable" => {
                let status = get_mitm_status(&state.config.data_dir).await;
                if !status.running {
                    return Err("MITM server is not running. Start the server first.".to_string());
                }
                add_dns_entry(tool, &pwd).await?;
                save_dns_tool_state(&state, tool, true).await;
            }
            "disable" => {
                remove_dns_entry(tool, &pwd).await?;
                save_dns_tool_state(&state, tool, false).await;
            }
            "trust-cert" => {
                trust_cert_in_os_store(&state.config.data_dir, &pwd).await?;
                if !is_win {
                    if let Some(sp) = sudo_password {
                        set_cached_password(Some(sp.to_string()));
                    }
                }
                let status = get_mitm_status(&state.config.data_dir).await;
                return Ok(json_response(
                    200,
                    &json!({
                        "success": true,
                        "certTrusted": status.cert_trusted,
                    }),
                    &[],
                ));
            }
            _ => {
                return Ok(json_response(
                    400,
                    &json!({ "error": "action must be enable, disable, or trust-cert" }),
                    &[],
                ));
            }
        }

        if !is_win {
            if let Some(sp) = sudo_password {
                set_cached_password(Some(sp.to_string()));
            }
        }

        let status = get_mitm_status(&state.config.data_dir).await;
        Ok(json_response(
            200,
            &json!({
                "success": true,
                "dnsStatus": Value::Object(status.dns_status),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error toggling DNS");
            let msg = if e.is_empty() {
                "Failed to toggle DNS".to_string()
            } else {
                e
            };
            json_response(500, &json!({ "error": msg }), &[])
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// Route handlers: `/api/cli-tools/antigravity-mitm/alias`
// ══════════════════════════════════════════════════════════════════════════════

/// `GET /api/cli-tools/antigravity-mitm/alias`
pub async fn alias_get(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let tool_name = q.get("tool").filter(|s| !s.is_empty()).map(String::as_str);
    let res = match tool_name {
        Some(tool) => state
            .db
            .kv_get(scope::MITM_ALIAS, tool)
            .await
            .map(|opt| opt.unwrap_or_else(|| json!({}))),
        None => state.db.get_mitm_aliases().await.map(Value::Object),
    };

    match res {
        Ok(aliases) => json_response(200, &json!({ "aliases": aliases }), &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error fetching MITM aliases");
            json_response(500, &json!({ "error": "Failed to fetch aliases" }), &[])
        }
    }
}

/// `PUT /api/cli-tools/antigravity-mitm/alias`
pub async fn alias_put(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let tool = non_empty_str(body.get("tool"));
        let mappings = body.get("mappings").and_then(Value::as_object);

        let (Some(tool), Some(mappings)) = (tool, mappings) else {
            return Ok(json_response(
                400,
                &json!({ "error": "tool and mappings required" }),
                &[],
            ));
        };

        let status = get_mitm_status(&state.config.data_dir).await;
        let dns_enabled = status
            .dns_status
            .get(tool)
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !dns_enabled {
            return Ok(json_response(
                403,
                &json!({
                    "error": format!("DNS must be enabled for {tool} before editing model mappings"),
                }),
                &[],
            ));
        }

        let mut filtered = Map::new();
        for (alias, model_val) in mappings {
            if let Some(model) = model_val.as_str() {
                let trimmed = model.trim();
                if !trimmed.is_empty() {
                    filtered.insert(alias.clone(), json!(trimmed));
                }
            }
        }

        state
            .db
            .set_mitm_alias(tool, Value::Object(filtered.clone()))
            .await
            .map_err(|e| e.to_string())?;

        write_alias_cache_for_tool(&state.config.data_dir, tool, &filtered);

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "aliases": Value::Object(filtered),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error saving MITM aliases");
            json_response(500, &json!({ "error": "Failed to save aliases" }), &[])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_fips_vectors() {
        assert_eq!(
            sha1_hex_upper(b"abc"),
            "A9993E364706816ABA3E25717850C26C9CD0D89D"
        );
        assert_eq!(
            sha1_hex_upper(b""),
            "DA39A3EE5E6B4B0D3255BFEF95601890AFD80709"
        );
        assert_eq!(
            sha1_hex_upper(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983E441C3BD26EBAAE4AA1F95129E5E54670F1"
        );
    }

    #[test]
    fn mitm_router_url_normalization() {
        assert_eq!(
            normalize_mitm_router_base_url_input(None).unwrap(),
            "http://localhost:20128"
        );
        assert_eq!(
            normalize_mitm_router_base_url_input(Some(&json!("  "))).unwrap(),
            "http://localhost:20128"
        );
        assert_eq!(
            normalize_mitm_router_base_url_input(Some(&json!("https://router.example.com///")))
                .unwrap(),
            "https://router.example.com"
        );
        assert_eq!(
            normalize_mitm_router_base_url_input(Some(&json!("not-a-url"))).unwrap_err(),
            "Invalid MITM router URL"
        );
        assert_eq!(
            normalize_mitm_router_base_url_input(Some(&json!("ftp://example.com"))).unwrap_err(),
            "MITM router URL must use http or https"
        );
    }
}

//! Antigravity MITM manager (`antigravity-mitm`) and model alias (`antigravity-mitm/alias`) routes
//! (reference: `src/app/api/cli-tools/antigravity-mitm/route.js`,
//! `src/app/api/cli-tools/antigravity-mitm/alias/route.js`,
//! `src/mitm/manager.js`, `src/mitm/dns/dnsConfig.js`,
//! `src/mitm/cert/install.js`, `src/mitm/winElevated.js`,
//! `src/lib/mitmAliasCache.js`, `src/shared/constants/mitmToolHosts.js`,
//! `src/shared/services/initializeApp.js`).

use super::common::{is_truthy, non_empty_str, value_to_js_string};
use crate::db::kv::scope;
use crate::error::json_response;
use crate::mitm::cert::{
    generate_root_ca, is_cert_expired, load_root_ca, root_ca_paths, ROOT_CA_COMMON_NAME,
};
use crate::mitm::config::{write_mitm_alias_for_tool, write_mitm_aliases_cache};
use crate::mitm::server::{
    probe_mitm_health, start_native_mitm_server, NativeMitmConfig, NativeMitmHandle,
};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use base64::Engine as _;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

const DEFAULT_MITM_ROUTER_BASE: &str = "http://localhost:20128";
const ROOT_CA_CN: &str = ROOT_CA_COMMON_NAME;
const ENCRYPT_SALT: &str = "9router-mitm-pwd";

const MITM_MAX_RESTARTS: u32 = 5;
const MITM_RESTART_DELAYS_MS: [u64; 5] = [5_000, 10_000, 20_000, 30_000, 60_000];
const MITM_RESTART_RESET_MS: u64 = 60_000;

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
static NATIVE_MITM_HANDLE: LazyLock<tokio::sync::Mutex<Option<NativeMitmHandle>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));
static NATIVE_MITM_RUNNING: AtomicBool = AtomicBool::new(false);
static MITM_START_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static MITM_INTENTIONAL_STOP: AtomicBool = AtomicBool::new(false);
static MITM_IS_RESTARTING: AtomicBool = AtomicBool::new(false);
static MITM_RESTART_COUNT: AtomicU32 = AtomicU32::new(0);
static MITM_LAST_START_MS: AtomicU64 = AtomicU64::new(0);

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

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
    #[cfg(windows)]
    {
        let mut c = Command::new(program);
        c.creation_flags(0x0800_0000);
        c
    }
    #[cfg(not(windows))]
    {
        Command::new(program)
    }
}

fn read_machine_id(data_dir: &Path) -> String {
    std::fs::read_to_string(data_dir.join("machine-id"))
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

// ══════════════════════════════════════════════════════════════════════════════
// AES-256-GCM Password Encryption (`manager.js:154-184`)
// ══════════════════════════════════════════════════════════════════════════════

fn derive_mitm_key(machine_id: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(machine_id.as_bytes());
    hasher.update(ENCRYPT_SALT.as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&digest);
    key
}

/// Encrypt `plaintext` with AES-256-GCM keyed by `SHA-256(machine_id + "9router-mitm-pwd")`
/// in wire format `ivHex:tagHex:cipherHex` (reference: `encryptPassword` in `manager.js`).
pub fn encrypt_password_with_machine_id(
    plaintext: &str,
    machine_id: &str,
) -> Result<String, String> {
    let key_bytes = derive_mitm_key(machine_id);
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes)
        .map_err(|_| "failed to construct AES-256-GCM key".to_string())?;
    let sealing_key = LessSafeKey::new(unbound);

    let rng = SystemRandom::new();
    let mut iv = [0u8; 12];
    rng.fill(&mut iv)
        .map_err(|_| "failed to generate AES-GCM nonce".to_string())?;

    let mut in_out = plaintext.as_bytes().to_vec();
    let tag = sealing_key
        .seal_in_place_separate_tag(Nonce::assume_unique_for_key(iv), Aad::empty(), &mut in_out)
        .map_err(|_| "AES-256-GCM encryption failed".to_string())?;

    Ok(format!(
        "{}:{}:{}",
        hex::encode(iv),
        hex::encode(tag.as_ref()),
        hex::encode(&in_out)
    ))
}

/// Decrypt `ivHex:tagHex:cipherHex` using `SHA-256(machine_id + "9router-mitm-pwd")`
/// (reference: `decryptPassword` in `manager.js`).
pub fn decrypt_password_with_machine_id(stored: &str, machine_id: &str) -> Option<String> {
    let mut parts = stored.split(':');
    let iv_hex = parts.next().filter(|s| !s.is_empty())?;
    let tag_hex = parts.next().filter(|s| !s.is_empty())?;
    let cipher_hex = parts.next().filter(|s| !s.is_empty())?;
    if parts.next().is_some() {
        return None;
    }

    let iv_vec = hex::decode(iv_hex).ok()?;
    let tag_vec = hex::decode(tag_hex).ok()?;
    let mut cipher_and_tag = hex::decode(cipher_hex).ok()?;

    let iv: [u8; 12] = iv_vec.try_into().ok()?;
    if tag_vec.len() != 16 {
        return None;
    }
    cipher_and_tag.extend_from_slice(&tag_vec);

    let key_bytes = derive_mitm_key(machine_id);
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).ok()?;
    let opening_key = LessSafeKey::new(unbound);

    let plaintext = opening_key
        .open_in_place(
            Nonce::assume_unique_for_key(iv),
            Aad::empty(),
            &mut cipher_and_tag,
        )
        .ok()?;
    String::from_utf8(plaintext.to_vec()).ok()
}

async fn save_mitm_settings(state: &AppState, enabled: bool, password: Option<&str>) {
    let mut updates = Map::new();
    updates.insert("mitmEnabled".into(), json!(enabled));
    if let Some(pwd) = password.filter(|s| !s.is_empty()) {
        let mid = read_machine_id(&state.config.data_dir);
        if let Ok(enc) = encrypt_password_with_machine_id(pwd, &mid) {
            updates.insert("mitmSudoEncrypted".into(), json!(enc));
        }
    }
    let _ = state.db.update_settings(updates).await;
}

async fn clear_encrypted_password(state: &AppState) {
    let mut updates = Map::new();
    updates.insert("mitmSudoEncrypted".into(), Value::Null);
    let _ = state.db.update_settings(updates).await;
}

async fn load_encrypted_password(state: &AppState) -> Option<String> {
    let settings = state.db.get_settings().await.ok()?;
    let stored = settings
        .str_key("mitmSudoEncrypted")
        .filter(|s| !s.is_empty())?;
    let mid = read_machine_id(&state.config.data_dir);
    decrypt_password_with_machine_id(stored, &mid)
        .or_else(|| decrypt_password_with_machine_id(stored, ""))
}

// ══════════════════════════════════════════════════════════════════════════════
// Windows Elevated PowerShell Helper (`winElevated.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Quote a string safely as a PowerShell single-quoted literal (`quotePs` in `winElevated.js`).
pub fn quote_ps(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Encode a PowerShell script as UTF-16LE Base64 for `-EncodedCommand`.
pub fn encode_powershell_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64::engine::general_purpose::STANDARD.encode(&bytes)
}

#[cfg(windows)]
async fn run_elevated_powershell(script: &str) -> Result<String, String> {
    let encoded = encode_powershell_utf16le_base64(script);

    if check_is_admin().await {
        let out = tokio::time::timeout(
            Duration::from_secs(30),
            new_cmd("powershell")
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-EncodedCommand",
                    &encoded,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output(),
        )
        .await
        .map_err(|_| "PowerShell command timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).to_string());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if stderr.is_empty() {
            format!("PowerShell exited with {:?}", out.status.code())
        } else {
            stderr
        });
    }

    // Not admin — escalate via UAC Start-Process -Verb RunAs
    let wrapper = format!(
        "$proc = Start-Process powershell -ArgumentList @('-NoProfile','-NonInteractive','-ExecutionPolicy','Bypass','-WindowStyle','Hidden','-EncodedCommand','{encoded}') -Verb RunAs -Wait -PassThru -WindowStyle Hidden; if ($proc.ExitCode -ne 0) {{ throw \"Elevated command exited with code $($proc.ExitCode)\" }}"
    );
    let out = tokio::time::timeout(
        Duration::from_secs(60),
        new_cmd("powershell")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                &wrapper,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .map_err(|_| "Elevated PowerShell command timed out".to_string())?
    .map_err(|e| e.to_string())?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        if stderr.contains("canceled by the user") || stderr.contains("operation was canceled") {
            Err("User canceled UAC prompt".to_string())
        } else if stderr.is_empty() {
            Err(format!(
                "Elevated command exited with {:?}",
                out.status.code()
            ))
        } else {
            Err(stderr)
        }
    }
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
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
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
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, data);
    hex::encode_upper(digest.as_ref())
}

#[cfg(any(windows, target_os = "macos"))]
fn cert_sha1_fingerprint(cert_path: &Path) -> Option<String> {
    let pem = std::fs::read_to_string(cert_path).ok()?;
    let der = crate::mitm::cert::pem_to_der(&pem).ok()?;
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
        let (target_dir, _) = get_linux_cert_config();
        Path::new(target_dir).join("9router-root-ca.crt").exists()
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
fn get_linux_cert_config() -> (&'static str, &'static str) {
    const CANDIDATES: [(&str, &str); 4] = [
        ("/usr/local/share/ca-certificates", "update-ca-certificates"),
        (
            "/etc/ca-certificates/trust-source/anchors",
            "update-ca-trust",
        ),
        ("/etc/pki/ca-trust/source/anchors", "update-ca-trust"),
        ("/etc/pki/trust/anchors", "update-ca-certificates"),
    ];
    CANDIDATES
        .iter()
        .copied()
        .find(|(d, _)| Path::new(d).exists())
        .unwrap_or(CANDIDATES[0])
}

#[cfg(not(any(windows, target_os = "macos")))]
async fn update_linux_nss_databases(cert_path: Option<&Path>, action: &str) {
    let cp = cert_path
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    let script = format!(
        r#"
if ! command -v certutil >/dev/null 2>&1; then
  exit 0
fi
DIRS="$HOME/.pki/nssdb $HOME/snap/chromium/current/.pki/nssdb"
if [ -d "$HOME/.mozilla/firefox" ]; then
  for profile in "$HOME"/.mozilla/firefox/*/; do
    if [ -f "${{profile}}cert9.db" ] || [ -f "${{profile}}cert8.db" ]; then
      DIRS="$DIRS $profile"
    fi
  done
fi
if [ -d "$HOME/snap/firefox/common/.mozilla/firefox" ]; then
  for profile in "$HOME"/snap/firefox/common/.mozilla/firefox/*/; do
    if [ -f "${{profile}}cert9.db" ] || [ -f "${{profile}}cert8.db" ]; then
      DIRS="$DIRS $profile"
    fi
  done
fi
for db in $DIRS; do
  if [ -d "$db" ]; then
    if [ "{action}" = "add" ]; then
      certutil -d sql:"$db" -A -t "C,," -n "{ROOT_CA_CN}" -i "{cp}" 2>/dev/null || \
      certutil -d "$db" -A -t "C,," -n "{ROOT_CA_CN}" -i "{cp}" 2>/dev/null || true
    else
      certutil -d sql:"$db" -D -n "{ROOT_CA_CN}" 2>/dev/null || \
      certutil -d "$db" -D -n "{ROOT_CA_CN}" 2>/dev/null || true
    fi
  fi
done
"#
    );
    let _ = tokio::time::timeout(
        Duration::from_secs(15),
        new_cmd("bash")
            .args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status(),
    )
    .await;
}

async fn set_node_extra_ca_certs(cert_path: &Path) {
    if !cert_path.exists() {
        return;
    }
    let cp = cert_path.to_string_lossy().to_string();
    #[cfg(target_os = "macos")]
    {
        let _ = new_cmd("launchctl")
            .args(["setenv", "NODE_EXTRA_CA_CERTS", &cp])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(windows)]
    {
        let _ = new_cmd("setx")
            .args(["NODE_EXTRA_CA_CERTS", &cp])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        tracing::debug!(cert = %cp, "Linux: set NODE_EXTRA_CA_CERTS for Node/Electron apps if needed");
    }
}

async fn unset_node_extra_ca_certs() {
    #[cfg(target_os = "macos")]
    {
        let _ = new_cmd("launchctl")
            .args(["unsetenv", "NODE_EXTRA_CA_CERTS"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
    #[cfg(windows)]
    {
        let _ = new_cmd("reg")
            .args([
                "delete",
                r"HKCU\Environment",
                "/F",
                "/V",
                "NODE_EXTRA_CA_CERTS",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

/// Install Root CA certificate to OS trust store (and Linux NSS browser DBs)
/// (reference: `installCert` in `src/mitm/cert/install.js`).
async fn install_cert_to_os_store(cert_path: &Path, sudo_password: &str) -> Result<(), String> {
    if !cert_path.exists() {
        return Err("Root CA not found. Start server first to generate it.".to_string());
    }
    if check_cert_installed(cert_path).await {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let _ = sudo_password;
        let cp = cert_path.to_string_lossy();
        let script = format!(
            "certutil -delstore Root {} 2>$null | Out-Null\n$out = & certutil -addstore -f Root {} 2>&1\nif ($LASTEXITCODE -ne 0) {{ throw \"certutil exit $LASTEXITCODE: $out\" }}",
            quote_ps(ROOT_CA_CN),
            quote_ps(&cp),
        );
        run_elevated_powershell(&script)
            .await
            .map_err(|e| format!("Failed to install certificate: {e}"))?;
        set_node_extra_ca_certs(cert_path).await;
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
        set_node_extra_ca_certs(cert_path).await;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if !is_sudo_available().await {
            update_linux_nss_databases(Some(cert_path), "add").await;
            return Ok(());
        }
        let (dir, update_cmd) = get_linux_cert_config();
        let cp = cert_path.to_string_lossy();
        let dest = format!("{dir}/9router-root-ca.crt");
        let cmd = format!("cp \"{cp}\" \"{dest}\" && ({update_cmd} 2>/dev/null || true)");
        exec_with_password(&cmd, sudo_password)
            .await
            .map_err(|e| format!("Certificate install failed: {e}"))?;
        update_linux_nss_databases(Some(cert_path), "add").await;
        Ok(())
    }
}

/// Uninstall Root CA certificate from OS trust store (and Linux NSS browser DBs)
/// (reference: `uninstallCert` in `src/mitm/cert/install.js`).
async fn uninstall_cert_from_os_store(cert_path: &Path, sudo_password: &str) -> Result<(), String> {
    if !check_cert_installed(cert_path).await {
        return Ok(());
    }

    #[cfg(windows)]
    {
        let _ = sudo_password;
        let script = format!("certutil -delstore Root {}", quote_ps(ROOT_CA_CN));
        run_elevated_powershell(&script)
            .await
            .map_err(|e| format!("Failed to uninstall certificate: {e}"))?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let Some(fp) = cert_sha1_fingerprint(cert_path) else {
            return Ok(());
        };
        let cmd =
            format!("security delete-certificate -Z \"{fp}\" /Library/Keychains/System.keychain");
        exec_with_password(&cmd, sudo_password)
            .await
            .map_err(|_| "Failed to uninstall certificate".to_string())?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        update_linux_nss_databases(None, "delete").await;
        if !is_sudo_available().await {
            return Ok(());
        }
        let (dir, update_cmd) = get_linux_cert_config();
        let dest = format!("{dir}/9router-root-ca.crt");
        let cmd = format!("rm -f \"{dest}\" && ({update_cmd} 2>/dev/null || true)");
        exec_with_password(&cmd, sudo_password)
            .await
            .map_err(|_| "Failed to uninstall certificate".to_string())?;
        Ok(())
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
    let mut running = NATIVE_MITM_RUNNING.load(Ordering::SeqCst);
    let mut pid: Option<u32> = if running {
        Some(std::process::id())
    } else {
        None
    };

    if !running {
        if let Ok(raw) = tokio::fs::read_to_string(&pid_file).await {
            if let Ok(saved_pid) = raw.trim().parse::<u32>() {
                // Only treat .mitm.pid as a live external process if it is NOT our own PID
                if saved_pid > 0
                    && saved_pid != std::process::id()
                    && is_process_alive(saved_pid).await
                {
                    running = true;
                    pid = Some(saved_pid);
                } else {
                    let _ = tokio::fs::remove_file(&pid_file).await;
                }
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
        let _ = run_elevated_powershell("ipconfig /flushdns | Out-Null").await;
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
        let _ = run_elevated_powershell("ipconfig /flushdns | Out-Null").await;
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

/// Remove all 9Router tool DNS entries from the system hosts file
/// (reference: `removeAllDNSEntries` in `dnsConfig.js`, `stopServer` in `manager.js`).
async fn remove_all_dns_entries(sudo_password: &str) {
    #[cfg(windows)]
    {
        let _ = sudo_password;
        let hosts_path = hosts_file_path();
        let all_hosts: Vec<&str> = TOOL_HOSTS
            .iter()
            .flat_map(|&(_, hosts)| hosts.iter().copied())
            .collect();
        let Ok(current) = tokio::fs::read_to_string(&hosts_path).await else {
            return;
        };
        if !all_hosts.iter().any(|h| current.contains(h)) {
            return;
        }
        if check_is_admin().await {
            let filtered: Vec<&str> = current
                .lines()
                .filter(|line| !all_hosts.iter().any(|h| line.contains(h)))
                .collect();
            let next = format!(
                "{}\r\n",
                filtered
                    .join("\r\n")
                    .trim_end_matches(['\r', '\n', ' ', '\t'])
            );
            if next != current {
                let _ = atomic_write_hosts_win(&hosts_path, &current, &next);
                let _ = new_cmd("ipconfig")
                    .arg("/flushdns")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .await;
            }
        } else {
            let hosts_list = all_hosts
                .iter()
                .map(|h| quote_ps(h))
                .collect::<Vec<_>>()
                .join(",");
            let hp = quote_ps(&hosts_path.to_string_lossy());
            let script = format!(
                "$hosts = @({hosts_list})\n$lines = Get-Content -LiteralPath {hp}\n$filtered = $lines | Where-Object {{ $line = $_; -not ($hosts | Where-Object {{ $line -match [regex]::Escape($_) }}) }}\nSet-Content -LiteralPath {hp} -Value $filtered\nipconfig /flushdns | Out-Null"
            );
            let _ = run_elevated_powershell(&script).await;
        }
    }
    #[cfg(not(windows))]
    {
        for &(tool, _) in TOOL_HOSTS {
            if let Err(e) = remove_dns_entry(tool, sudo_password).await {
                tracing::debug!(tool, error = %e, "Failed to remove MITM DNS entry");
            }
        }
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
        if pid <= 4 || pid == std::process::id() {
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
        let lsof_bin = ["/usr/sbin/lsof", "/usr/bin/lsof", "/sbin/lsof"]
            .into_iter()
            .find(|p| Path::new(p).exists())
            .unwrap_or("lsof");
        let out = tokio::time::timeout(
            Duration::from_secs(5),
            new_cmd(lsof_bin)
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
        if pid == std::process::id() {
            return None;
        }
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
    if pid == 0 || pid == std::process::id() {
        return;
    }
    #[cfg(windows)]
    {
        let _ = sudo_password;
        if force {
            let _ = new_cmd("powershell")
                .args([
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &format!("Stop-Process -Id {pid} -Force -ErrorAction SilentlyContinue"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .await;
        }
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

/// Kill any external process listening on TCP port 443 (`killPort(443)` in `server.js`).
async fn kill_port_443(sudo_password: &str) {
    if let Some((owner_pid, owner_name)) = get_port_443_owner().await {
        tracing::info!(
            pid = owner_pid,
            name = %owner_name,
            "[MITM] Killing process listening on port 443"
        );
        kill_pid(owner_pid, true, sudo_password).await;
        tokio::time::sleep(Duration::from_millis(800)).await;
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

/// Sync entire SQLite `mitmAlias` scope -> `<DATA_DIR>/mitm/aliases.json` (`syncToJson`).
async fn sync_mitm_alias_cache(state: &AppState) {
    match state.db.get_mitm_aliases().await {
        Ok(all) => {
            if let Err(e) = write_mitm_aliases_cache(&state.config.data_dir, &all) {
                tracing::warn!(error = %e, "[MITM] failed to sync aliases.json cache");
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "[MITM] failed to read mitmAlias from DB");
        }
    }
}

/// Restore hosts DNS entries for every tool previously enabled in `settings.dnsToolEnabled`
/// (reference: `restoreToolDNS` in `manager.js:249-260`).
async fn restore_tool_dns(state: &AppState, sudo_password: &str) {
    let Ok(settings) = state.db.get_settings().await else {
        return;
    };
    let Some(map) = settings.get("dnsToolEnabled").and_then(Value::as_object) else {
        return;
    };
    let effective_pwd = if !sudo_password.is_empty() {
        sudo_password.to_string()
    } else {
        get_cached_password()
            .or(load_encrypted_password(state).await)
            .unwrap_or_default()
    };

    for (tool, val) in map {
        if val.as_bool() != Some(true) {
            continue;
        }
        if !TOOL_HOSTS.iter().any(|&(t, _)| t == tool) {
            continue;
        }
        if let Err(e) = add_dns_entry(tool, &effective_pwd).await {
            tracing::warn!(tool, error = %e, "[MITM] DNS restore failed");
        }
    }
}

/// Acquire `<mitm_dir>/.mitm.lock` exclusively (reference: `startServer` lock in `manager.js`).
struct MitmLockGuard {
    lock_file: PathBuf,
}

impl Drop for MitmLockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.lock_file);
    }
}

async fn acquire_mitm_lock(dir: &Path) -> Result<MitmLockGuard, String> {
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| e.to_string())?;
    let lock_file = dir.join(".mitm.lock");
    let pid_text = std::process::id().to_string();

    let try_create = |path: &Path| -> std::io::Result<()> {
        let mut f = OpenOptions::new().write(true).create_new(true).open(path)?;
        f.write_all(pid_text.as_bytes())
    };

    match try_create(&lock_file) {
        Ok(()) => Ok(MitmLockGuard { lock_file }),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            let stale = match tokio::fs::read_to_string(&lock_file).await {
                Ok(raw) => match raw.trim().parse::<u32>() {
                    Ok(pid) if pid > 0 && pid != std::process::id() => !is_process_alive(pid).await,
                    _ => true,
                },
                Err(_) => true,
            };
            if !stale {
                return Err("MITM server is already starting (lock contention)".to_string());
            }
            let _ = tokio::fs::remove_file(&lock_file).await;
            try_create(&lock_file).map_err(|err| format!("Failed to acquire MITM lock: {err}"))?;
            Ok(MitmLockGuard { lock_file })
        }
        Err(e) => Err(format!("Failed to acquire MITM lock: {e}")),
    }
}

enum StartServerError {
    Port443Busy { pid: u32, name: String },
    Other(String),
}

fn resolve_mitm_bind_addr() -> SocketAddr {
    std::env::var("MITM_BIND_ADDR")
        .ok()
        .and_then(|s| s.trim().parse::<SocketAddr>().ok())
        .unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 443)))
}

async fn resolve_mitm_router_base(state: &AppState) -> String {
    let settings = state.db.get_settings().await.unwrap_or_default();
    settings
        .str_key("mitmRouterBaseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_MITM_ROUTER_BASE)
        .trim_end_matches('/')
        .to_string()
}

/// Start one instance of the MITM server, returning `(pid, optional_exit_receiver)`.
async fn start_mitm_server_once(
    state: &AppState,
    api_key: &str,
    sudo_password: &str,
    force_kill_port_443: bool,
) -> Result<(u32, Option<tokio::sync::oneshot::Receiver<bool>>), StartServerError> {
    let dir = mitm_dir(&state.config.data_dir);
    let _lock = acquire_mitm_lock(&dir)
        .await
        .map_err(StartServerError::Other)?;

    // Reuse already-running MITM server
    let status = get_mitm_status(&state.config.data_dir).await;
    if status.running {
        let pid = status.pid.unwrap_or_else(std::process::id);
        save_mitm_settings(
            state,
            true,
            if !cfg!(windows) && !sudo_password.is_empty() {
                Some(sudo_password)
            } else {
                None
            },
        )
        .await;
        if !cfg!(windows) && !sudo_password.is_empty() {
            set_cached_password(Some(sudo_password.to_string()));
        }
        return Ok((pid, None));
    }

    // Check port 443 conflict (only when binding port 443)
    let bind_addr = resolve_mitm_bind_addr();
    if bind_addr.port() == 443 {
        if let Some((owner_pid, owner_name)) = get_port_443_owner().await {
            if force_kill_port_443 {
                kill_port_443(sudo_password).await;
            } else {
                return Err(StartServerError::Port443Busy {
                    pid: owner_pid,
                    name: owner_name,
                });
            }
        }
    }

    // Step 1: Ensure Root CA exists and is not expired / expiring within 30 days
    let ca_paths = root_ca_paths(&dir);
    let cert_exists = ca_paths.cert_path.exists() && ca_paths.key_path.exists();
    if !cert_exists || is_cert_expired(&ca_paths.cert_path) {
        if cert_exists {
            let _ = uninstall_cert_from_os_store(&ca_paths.cert_path, sudo_password).await;
        }
        generate_root_ca(&dir).map_err(|e| StartServerError::Other(e.to_string()))?;
    }

    // Step 1.5: Trust Root CA in OS trust store if not already trusted
    let root_ca_trusted = check_cert_installed(&ca_paths.cert_path).await;
    let linux_no_system_trust =
        !cfg!(windows) && !cfg!(target_os = "macos") && !is_sudo_available().await;
    if !root_ca_trusted {
        if linux_no_system_trust {
            #[cfg(not(any(windows, target_os = "macos")))]
            update_linux_nss_databases(Some(&ca_paths.cert_path), "add").await;
        } else if sudo_password.is_empty() && is_sudo_password_required().await {
            return Err(StartServerError::Other(
                "Sudo password required to install Root CA certificate".to_string(),
            ));
        } else if let Err(e) = install_cert_to_os_store(&ca_paths.cert_path, sudo_password).await {
            return Err(StartServerError::Other(format!(
                "Failed to trust certificate: {e}"
            )));
        }
    }

    // Sync aliases.json before accepting MITM requests
    sync_mitm_alias_cache(state).await;

    let mitm_router_base = resolve_mitm_router_base(state).await;
    MITM_INTENTIONAL_STOP.store(false, Ordering::SeqCst);

    // Optional external override if MITM_SERVER_PATH is explicitly configured and exists
    if let Some(server_path) = std::env::var("MITM_SERVER_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .filter(|p| p.exists())
    {
        let child = new_cmd("node")
            .arg(&server_path)
            .current_dir(std::env::temp_dir())
            .env("ROUTER_API_KEY", api_key)
            .env("NODE_ENV", "production")
            .env("MITM_ROUTER_BASE", &mitm_router_base)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| StartServerError::Other(format!("Failed to spawn MITM server: {e}")))?;

        let pid = child.id().unwrap_or(0);
        if pid > 0 {
            let _ = tokio::fs::write(dir.join(".mitm.pid"), pid.to_string()).await;
        }
        set_node_extra_ca_certs(&ca_paths.cert_path).await;
        let mut updates = Map::new();
        updates.insert("mitmEnabled".into(), json!(true));
        updates.insert("mitmCertInstalled".into(), json!(true));
        let _ = state.db.update_settings(updates).await;
        save_mitm_settings(
            state,
            true,
            if !cfg!(windows) && !sudo_password.is_empty() {
                Some(sudo_password)
            } else {
                None
            },
        )
        .await;
        if !cfg!(windows) && !sudo_password.is_empty() {
            set_cached_password(Some(sudo_password.to_string()));
        }
        return Ok((pid, None));
    }

    // Default: start native in-process Rust HTTPS/HTTP2 TLS SNI MITM server
    let mut handle = start_native_mitm_server(NativeMitmConfig {
        bind_addr,
        data_dir: state.config.data_dir.clone(),
        router_base_url: mitm_router_base,
        api_key: api_key.to_string(),
    })
    .await
    .map_err(|e| StartServerError::Other(format!("MITM server failed to start. {e}")))?;

    let bound_addr = handle.local_addr();
    let probe_addr = SocketAddr::from(([127, 0, 0, 1], bound_addr.port()));
    if let Ok(loaded_ca) = load_root_ca(&dir) {
        if let Err(e) = probe_mitm_health(probe_addr, &loaded_ca.cert_der).await {
            handle.shutdown().await;
            return Err(StartServerError::Other(format!(
                "MITM server health check failed: {e}"
            )));
        }
    }

    let exit_rx = handle.take_exit_receiver();
    {
        let mut guard = NATIVE_MITM_HANDLE.lock().await;
        *guard = Some(handle);
    }
    NATIVE_MITM_RUNNING.store(true, Ordering::SeqCst);
    MITM_LAST_START_MS.store(now_epoch_ms(), Ordering::SeqCst);

    let pid = std::process::id();
    let _ = tokio::fs::write(dir.join(".mitm.pid"), pid.to_string()).await;
    set_node_extra_ca_certs(&ca_paths.cert_path).await;

    let mut updates = Map::new();
    updates.insert("mitmEnabled".into(), json!(true));
    updates.insert("mitmCertInstalled".into(), json!(true));
    let _ = state.db.update_settings(updates).await;
    save_mitm_settings(
        state,
        true,
        if !cfg!(windows) && !sudo_password.is_empty() {
            Some(sudo_password)
        } else {
            None
        },
    )
    .await;
    if !cfg!(windows) && !sudo_password.is_empty() {
        set_cached_password(Some(sudo_password.to_string()));
    }

    Ok((pid, exit_rx))
}

/// Core start implementation shared by `mitm_post` and `auto_start_mitm_if_enabled`
/// (`startServer` + `scheduleMitmRestart` in `manager.js`).
async fn start_mitm_server_core(
    state: &AppState,
    api_key: &str,
    sudo_password: &str,
    force_kill_port_443: bool,
) -> Result<u32, StartServerError> {
    let (pid, exit_rx) =
        start_mitm_server_once(state, api_key, sudo_password, force_kill_port_443).await?;

    if let Some(rx) = exit_rx {
        let watch_state = state.clone();
        let watch_api_key = api_key.to_string();
        tokio::spawn(async move {
            watch_and_restart_mitm(watch_state, watch_api_key, rx).await;
        });
    }

    Ok(pid)
}

/// Non-recursive crash auto-restart watchdog with `[5s, 10s, 20s, 30s, 60s]` backoff
/// (`scheduleMitmRestart` in `manager.js`).
async fn watch_and_restart_mitm(
    state: AppState,
    api_key: String,
    mut current_exit_rx: tokio::sync::oneshot::Receiver<bool>,
) {
    loop {
        let clean_shutdown = current_exit_rx.await.unwrap_or(true);
        NATIVE_MITM_RUNNING.store(false, Ordering::SeqCst);
        let _ = tokio::fs::remove_file(mitm_dir(&state.config.data_dir).join(".mitm.pid")).await;

        if clean_shutdown || MITM_INTENTIONAL_STOP.load(Ordering::SeqCst) {
            return;
        }

        if MITM_IS_RESTARTING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }

        let mut next_rx: Option<tokio::sync::oneshot::Receiver<bool>> = None;
        loop {
            if MITM_INTENTIONAL_STOP.load(Ordering::SeqCst) {
                break;
            }
            let alive_ms = now_epoch_ms().saturating_sub(MITM_LAST_START_MS.load(Ordering::SeqCst));
            if alive_ms >= MITM_RESTART_RESET_MS {
                MITM_RESTART_COUNT.store(0, Ordering::SeqCst);
            }

            let attempt = MITM_RESTART_COUNT.load(Ordering::SeqCst);
            if attempt >= MITM_MAX_RESTARTS {
                tracing::error!(
                    "[MITM] Max restart attempts ({MITM_MAX_RESTARTS}) reached; giving up"
                );
                break;
            }

            let delay_idx = (attempt as usize).min(MITM_RESTART_DELAYS_MS.len() - 1);
            let delay_ms = MITM_RESTART_DELAYS_MS
                .get(delay_idx)
                .copied()
                .unwrap_or(60_000);
            MITM_RESTART_COUNT.store(attempt + 1, Ordering::SeqCst);

            tracing::warn!(
                attempt = attempt + 1,
                max = MITM_MAX_RESTARTS,
                delay_secs = delay_ms / 1000,
                "[MITM] Unexpected exit — scheduling restart"
            );
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;

            if MITM_INTENTIONAL_STOP.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(settings) = state.db.get_settings().await {
                if !settings.bool_key("mitmEnabled") {
                    tracing::info!("[MITM] Disabled in settings; cancelling auto-restart");
                    break;
                }
            }

            let pwd = get_cached_password()
                .or(load_encrypted_password(&state).await)
                .unwrap_or_default();
            if !cfg!(windows) && pwd.is_empty() && is_sudo_password_required().await {
                tracing::warn!("[MITM] No cached sudo password; cannot auto-restart");
                break;
            }

            match start_mitm_server_once(&state, &api_key, &pwd, false).await {
                Ok((pid, maybe_rx)) => {
                    tracing::info!(pid, "[MITM] Auto-restarted successfully");
                    MITM_RESTART_COUNT.store(0, Ordering::SeqCst);
                    next_rx = maybe_rx;
                    break;
                }
                Err(StartServerError::Port443Busy { pid, name }) => {
                    tracing::warn!(pid, name = %name, "[MITM] Auto-restart blocked: port 443 busy");
                }
                Err(StartServerError::Other(e)) => {
                    tracing::warn!(error = %e, "[MITM] Auto-restart attempt failed");
                }
            }
        }

        MITM_IS_RESTARTING.store(false, Ordering::SeqCst);
        match next_rx {
            Some(rx) => current_exit_rx = rx,
            None => return,
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// Public Lifecycle Hooks (called by `src/lifecycle.rs` & `src/main.rs`)
// ══════════════════════════════════════════════════════════════════════════════

struct StartInProgressGuard;

impl Drop for StartInProgressGuard {
    fn drop(&mut self) {
        MITM_START_IN_PROGRESS.store(false, Ordering::SeqCst);
    }
}

/// Auto-start the native MITM server on gateway startup if `settings.mitmEnabled == true`
/// (reference: `initializeApp.js:102-106,132-163`).
pub async fn auto_start_mitm_if_enabled(state: &AppState) {
    if MITM_START_IN_PROGRESS
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let _guard = StartInProgressGuard;

    let Ok(settings) = state.db.get_settings().await else {
        return;
    };
    if !settings.bool_key("mitmEnabled") {
        return;
    }

    // Sync SQLite mitmAlias -> <data_dir>/mitm/aliases.json
    sync_mitm_alias_cache(state).await;

    let status = get_mitm_status(&state.config.data_dir).await;
    if status.running {
        return;
    }

    let password = load_encrypted_password(state).await;
    if password.is_none() && !cfg!(windows) && is_sudo_password_required().await {
        tracing::info!(
            "[InitApp] MITM was enabled but no saved password found, skipping auto-start"
        );
        return;
    }

    let active_key = state
        .db
        .get_api_keys()
        .await
        .ok()
        .and_then(|keys| keys.into_iter().find(|k| k.is_active).map(|k| k.key))
        .unwrap_or_else(|| "sk_9router".to_string());

    let pwd_str = password.as_deref().unwrap_or("");
    tracing::info!("[InitApp] MITM was enabled, auto-starting native MITM server...");
    match start_mitm_server_core(state, &active_key, pwd_str, false).await {
        Ok(pid) => {
            tracing::info!(pid, "[InitApp] MITM auto-started");
            restore_tool_dns(state, pwd_str).await;
        }
        Err(StartServerError::Port443Busy { pid, name }) => {
            tracing::warn!(
                pid,
                name = %name,
                "[InitApp] MITM auto-start skipped: port 443 busy"
            );
        }
        Err(StartServerError::Other(e)) => {
            tracing::warn!(error = %e, "[InitApp] MITM auto-start failed");
        }
    }
}

/// Stop any running native/spawned MITM server handle cleanly and remove all
/// 9Router tool DNS entries from the hosts file on shutdown.
pub async fn stop_mitm_and_cleanup_dns(data_dir: &Path) {
    MITM_INTENTIONAL_STOP.store(true, Ordering::SeqCst);
    MITM_RESTART_COUNT.store(0, Ordering::SeqCst);

    // 1. Shut down native in-process MITM handle
    let handle = {
        let mut guard = NATIVE_MITM_HANDLE.lock().await;
        guard.take()
    };
    if let Some(h) = handle {
        h.shutdown().await;
    }
    NATIVE_MITM_RUNNING.store(false, Ordering::SeqCst);

    // 2. Stop external MITM process if `.mitm.pid` references a different PID
    let dir = mitm_dir(data_dir);
    let pid_file = dir.join(".mitm.pid");
    let pwd = get_cached_password().unwrap_or_default();
    if let Ok(raw) = tokio::fs::read_to_string(&pid_file).await {
        if let Ok(pid) = raw.trim().parse::<u32>() {
            if pid > 0 && pid != std::process::id() && is_process_alive(pid).await {
                kill_pid(pid, false, &pwd).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                if is_process_alive(pid).await {
                    kill_pid(pid, true, &pwd).await;
                }
            }
        }
    }

    // 3. Remove all 9Router tool DNS entries so IDE hosts keep resolving after exit
    remove_all_dns_entries(&pwd).await;
    unset_node_extra_ca_certs().await;

    let _ = tokio::fs::remove_file(&pid_file).await;
    let _ = tokio::fs::remove_file(dir.join(".mitm.lock")).await;
}

// ══════════════════════════════════════════════════════════════════════════════
// Route handlers: `/api/cli-tools/antigravity-mitm`
// ══════════════════════════════════════════════════════════════════════════════

/// `GET /api/cli-tools/antigravity-mitm`
pub async fn mitm_get(State(state): State<AppState>) -> Response {
    let result: Result<Response, String> = async {
        let status = get_mitm_status(&state.config.data_dir).await;
        let settings = state.db.get_settings().await.unwrap_or_default();
        let has_cached_password =
            get_cached_password().is_some() || load_encrypted_password(&state).await.is_some();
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
            .or(load_encrypted_password(&state).await)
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

        let api_key_str = api_key.unwrap_or_default();
        match start_mitm_server_core(&state, api_key_str, &pwd, force_kill_port_443).await {
            Ok(pid) => Ok(json_response(
                200,
                &json!({
                    "success": true,
                    "running": true,
                    "pid": pid,
                }),
                &[],
            )),
            Err(StartServerError::Port443Busy { pid, name }) => Ok(json_response(
                409,
                &json!({
                    "error": format!("Port 443 is already in use by \"{name}\" (PID {pid})."),
                    "code": "PORT_443_BUSY",
                    "portOwner": { "pid": pid, "name": name },
                }),
                &[],
            )),
            Err(StartServerError::Other(msg)) => {
                if !is_win && (msg.contains("incorrect password") || msg.contains("Wrong sudo")) {
                    set_cached_password(None);
                    clear_encrypted_password(&state).await;
                }
                Err(msg)
            }
        }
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
            .or(load_encrypted_password(&state).await)
            .unwrap_or_default();

        if !is_win && pwd.is_empty() && is_sudo_password_required().await {
            return Ok(json_response(
                400,
                &json!({ "error": "Missing sudoPassword" }),
                &[],
            ));
        }

        if !is_win {
            if let Some(sp) = sudo_password {
                set_cached_password(Some(sp.to_string()));
            }
        }

        stop_mitm_and_cleanup_dns(&state.config.data_dir).await;
        save_mitm_settings(&state, false, None).await;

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
            .or(load_encrypted_password(&state).await)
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
                let cert_path = mitm_dir(&state.config.data_dir).join("rootCA.crt");
                install_cert_to_os_store(&cert_path, &pwd).await?;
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

        if let Err(e) = write_mitm_alias_for_tool(&state.config.data_dir, tool, &filtered) {
            tracing::warn!(error = %e, tool, "[MITM] failed write-through of aliases.json");
        }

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
    fn mitm_sudo_encrypted_aes_256_gcm_roundtrip() {
        let machine_id = "test-machine-uuid-1234";
        let secret = "s3cr3t-sud0-p@ssw0rd!";
        let encrypted = encrypt_password_with_machine_id(secret, machine_id).unwrap();

        // Must match ivHex(24):tagHex(32):cipherHex format
        let parts: Vec<&str> = encrypted.split(':').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 24);
        assert_eq!(parts[1].len(), 32);
        assert!(!parts[2].is_empty());

        let decrypted = decrypt_password_with_machine_id(&encrypted, machine_id).unwrap();
        assert_eq!(decrypted, secret);

        // Wrong machine_id or tampered ciphertext fails auth tag verification
        assert!(decrypt_password_with_machine_id(&encrypted, "other-machine").is_none());
        let tampered = format!("{}:{}:ff{}", parts[0], parts[1], &parts[2][2..]);
        assert!(decrypt_password_with_machine_id(&tampered, machine_id).is_none());
    }

    #[test]
    fn ps_quoting_and_utf16le_encoding() {
        assert_eq!(
            quote_ps("C:\\O'Brien\\cert.crt"),
            "'C:\\O''Brien\\cert.crt'"
        );
        let enc = encode_powershell_utf16le_base64("hi");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(enc)
                .unwrap(),
            vec![b'h', 0, b'i', 0]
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

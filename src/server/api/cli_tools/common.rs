//! Shared utilities for host CLI tool configuration routes
//! (reference: `src/app/api/cli-tools/resolveApiKey.js`, `src/shared/utils/ssrfGuard.js`).

use crate::state::AppState;
use regex::Regex;
use serde_json::{Map, Value};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::process::Command;

/// Resolve the user's home directory (`os.homedir()`).
pub fn home_dir() -> Result<PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "Unable to determine home directory".to_string())
}

/// Resolve the API key to write into a CLI tool config
/// (reference: `src/app/api/cli-tools/resolveApiKey.js`).
///
/// Resolution order:
/// 1. Caller-supplied non-empty key that is not the placeholder `"sk_9router"`.
/// 2. First active key in SQLite `apiKeys`.
/// 3. Empty string (never returns `"sk_9router"`).
pub async fn resolve_cli_api_key(state: &AppState, caller_key: Option<&str>) -> String {
    if let Some(raw) = caller_key {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && trimmed != "sk_9router" {
            return trimmed.to_string();
        }
    }
    match state.db.get_api_keys().await {
        Ok(keys) => keys
            .into_iter()
            .find(|k| k.is_active)
            .map(|k| k.key)
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// Ensure `base_url` ends with `/v1` (without duplicating `/v1`).
pub fn ensure_v1(base_url: &str) -> String {
    if base_url.ends_with("/v1") {
        base_url.to_string()
    } else {
        format!("{base_url}/v1")
    }
}

/// Strip a trailing `/v1` suffix if present.
pub fn strip_v1(base_url: &str) -> String {
    base_url.strip_suffix("/v1").unwrap_or(base_url).to_string()
}

/// Strip trailing commas before `}` or `]` to tolerate JSONC files.
pub fn strip_jsonc_trailing_commas(content: &str) -> String {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r",(\s*[}\]])").ok());
    match RE.as_ref() {
        Some(re) => re.replace_all(content, "$1").into_owned(),
        None => content.to_string(),
    }
}

/// Read a JSON file tolerating trailing commas; returns `None` on any read/parse error.
pub async fn read_json_tolerant(path: &Path) -> Option<Value> {
    let content = tokio::fs::read_to_string(path).await.ok()?;
    let stripped = strip_jsonc_trailing_commas(&content);
    serde_json::from_str(&stripped).ok()
}

/// Read a JSON file strictly; returns `Ok(None)` for `ENOENT`, `Err` on other I/O or JSON errors.
pub async fn read_json_strict(path: &Path) -> Result<Option<Value>, std::io::Error> {
    match tokio::fs::read_to_string(path).await {
        Ok(content) => serde_json::from_str(&content)
            .map(Some)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read a JSON object file tolerating trailing commas; returns `None` if missing, invalid, or not an object.
pub async fn read_json_object_tolerant(path: &Path) -> Option<Map<String, Value>> {
    match read_json_tolerant(path).await? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

/// Write pretty-printed JSON (2-space indentation, matching `JSON.stringify(v, null, 2)`).
pub async fn write_json_pretty(path: &Path, value: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|e| e.to_string())?;
    tokio::fs::write(path, text)
        .await
        .map_err(|e| e.to_string())
}

/// Check if a file or directory exists asynchronously (`fs.access`).
pub async fn path_exists(path: &Path) -> bool {
    tokio::fs::metadata(path).await.is_ok()
}

/// Check whether a CLI binary is discoverable on `PATH` via `where` (Windows) or `which` (Unix).
pub async fn check_binary_in_path(binary: &str, prepend_win_npm: bool) -> bool {
    #[cfg(windows)]
    let mut cmd = {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut c = Command::new("where");
        c.arg(binary).creation_flags(CREATE_NO_WINDOW);
        if prepend_win_npm {
            let appdata = std::env::var("APPDATA").unwrap_or_default();
            let path_var = std::env::var("PATH").unwrap_or_default();
            c.env("PATH", format!("{appdata}\\npm;{path_var}"));
        }
        c
    };

    #[cfg(not(windows))]
    let mut cmd = {
        let _ = prepend_win_npm;
        let mut c = Command::new("which");
        c.arg(binary);
        c
    };

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    matches!(
        tokio::time::timeout(Duration::from_secs(5), cmd.status()).await,
        Ok(Ok(status)) if status.success()
    )
}

/// JavaScript-style truthiness check for JSON values.
pub fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Bool(true)) | Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// Extract a non-empty string value (matching JS truthy string check).
pub fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.is_empty())
}

/// Convert a JSON value to its JS `String(val)` representation.
pub fn value_to_js_string(val: &Value) -> String {
    match val {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Synchronous SSRF URL guard matching `assertPublicUrl` in `src/shared/utils/ssrfGuard.js`.
///
/// Rejects invalid URLs, loopback/internal hostnames (even with trailing FQDN dots),
/// private/reserved IPv4 ranges, and private/loopback/IPv4-mapped/NAT64 IPv6 addresses.
pub fn assert_public_url(raw_url: &str) -> Result<(), &'static str> {
    let parsed = url::Url::parse(raw_url).map_err(|_| "Invalid URL")?;
    let host_raw = parsed.host_str().ok_or("Missing host")?;
    let host = host_raw.to_ascii_lowercase();
    let normalized = host.trim_end_matches('.');

    if is_blocked_host(normalized) {
        return Err("Blocked URL: internal host");
    }
    Ok(())
}

fn is_blocked_host(host: &str) -> bool {
    if matches!(host, "localhost" | "ip6-localhost" | "ip6-loopback") {
        return true;
    }
    if host.ends_with(".internal") || host.ends_with(".local") || host.ends_with(".localhost") {
        return true;
    }
    if let Ok(v4) = host.parse::<Ipv4Addr>() {
        return is_blocked_ipv4(u32::from(v4));
    }
    if host.contains(':') {
        let stripped = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(v6) = stripped.parse::<Ipv6Addr>() {
            return is_blocked_ipv6(v6);
        }
    }
    false
}

fn is_blocked_ipv4(ip: u32) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0x0000_0000, 8),  // 0.0.0.0/8
        (0x0A00_0000, 8),  // 10.0.0.0/8
        (0x6440_0000, 10), // 100.64.0.0/10 (CGNAT)
        (0x7F00_0000, 8),  // 127.0.0.0/8
        (0xA9FE_0000, 16), // 169.254.0.0/16 (link-local / cloud metadata)
        (0xAC10_0000, 12), // 172.16.0.0/12
        (0xC0A8_0000, 16), // 192.168.0.0/16
    ];
    RANGES.iter().any(|&(base, bits)| {
        let mask = if bits == 0 {
            0
        } else {
            u32::MAX << (32 - bits)
        };
        (ip & mask) == (base & mask)
    })
}

fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    let g = v6.segments();
    // Loopback ::1
    if g == [0, 0, 0, 0, 0, 0, 0, 1] {
        return true;
    }
    // Unspecified ::
    if g == [0, 0, 0, 0, 0, 0, 0, 0] {
        return true;
    }
    // Link-local fe80::/10
    if (g[0] & 0xFFC0) == 0xFE80 {
        return true;
    }
    // Unique local fc00::/7
    if (g[0] & 0xFE00) == 0xFC00 {
        return true;
    }
    let low32 = ((u32::from(g[6])) << 16) | u32::from(g[7]);
    // IPv4-mapped ::ffff:0:0/96
    if g[0] == 0 && g[1] == 0 && g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0xFFFF {
        return is_blocked_ipv4(low32);
    }
    // NAT64 well-known prefix 64:ff9b::/96
    if g[0] == 0x0064 && g[1] == 0xFF9B && g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0 {
        return is_blocked_ipv4(low32);
    }
    // Deprecated IPv4-compatible ::a.b.c.d/96 (excluding :: and ::1 already handled)
    if g[0] == 0 && g[1] == 0 && g[2] == 0 && g[3] == 0 && g[4] == 0 && g[5] == 0 && low32 > 1 {
        return is_blocked_ipv4(low32);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssrf_guard_blocks_internal_targets() {
        for bad in [
            "http://127.0.0.1:18731/internal-admin",
            "http://10.0.0.5/mcp",
            "http://192.168.1.1/mcp",
            "http://localhost:3000/mcp",
            "http://localhost.:3000/mcp",
            "http://169.254.169.254/latest/meta-data/",
            "http://172.16.0.1/mcp",
            "http://100.64.0.1/mcp",
            "http://[::1]:8080/mcp",
            "http://[::ffff:127.0.0.1]/mcp",
            "http://[::ffff:7f00:1]/mcp",
            "http://foo.internal/mcp",
            "http://printer.local/mcp",
        ] {
            assert!(
                assert_public_url(bad).is_err(),
                "expected SSRF block for {bad}"
            );
        }
        assert!(assert_public_url("https://mcp.exa.ai/mcp").is_ok());
        assert!(assert_public_url("https://8.8.8.8/mcp").is_ok());
    }

    #[test]
    fn jsonc_trailing_comma_stripping() {
        let input = "{\n  \"a\": 1,\n  \"b\": [1, 2,],\n}";
        let stripped = strip_jsonc_trailing_commas(input);
        let parsed: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(parsed["a"], 1);
        assert_eq!(parsed["b"][1], 2);
    }
}

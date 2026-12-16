//! Runtime configuration resolved from CLI flags, environment variables and defaults
//! (reference: `src/lib/dataDir.js`, `open-sse/config/runtimeConfig.js`, `.env.example`,
//! `next.config.mjs`).

use crate::cli::Cli;
use crate::secret::Secret;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 20128;
pub const DEFAULT_HOST: &str = "0.0.0.0";
pub const DEFAULT_PASSWORD: &str = "123456";
pub const DEFAULT_API_KEY_SECRET: &str = "endpoint-proxy-api-key-secret";
pub const DEFAULT_MACHINE_ID_SALT: &str = "endpoint-proxy-salt";
pub const DEFAULT_MAX_BODY_BYTES: usize = 128 * 1024 * 1024;

/// Resolved runtime configuration for the gateway.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub host: String,
    pub port: u16,
    pub data_dir: PathBuf,
    pub static_dir: Option<PathBuf>,
    pub log_level: String,
    pub log_json: bool,

    // Security / auth
    pub jwt_secret: Secret,
    /// Explicitly configured `INITIAL_PASSWORD` env var (`None` means default `"123456"` is active).
    pub initial_password_env: Option<Secret>,
    pub api_key_secret: Secret,
    pub machine_id_salt: String,
    pub auth_cookie_secure: bool,
    pub trust_proxy: bool,
    pub is_dev: bool,
    pub enable_request_logs: bool,

    // Limits & timeouts
    pub max_body_bytes: usize,
    pub fetch_connect_timeout: Duration,
    pub minimax_code_headers_timeout: Duration,
    pub stream_stall_timeout: Duration,
    pub stream_first_chunk_timeout: Duration,
    pub responses_json_idle_timeout: Duration,
    pub empty_peek_deadline: Duration,
    pub fetch_keepalive_timeout: Duration,

    // URLs / outbound proxy
    pub base_url: String,
    pub cloud_url: String,
    pub outbound_http_proxy: Option<String>,
    pub outbound_https_proxy: Option<String>,
    pub outbound_all_proxy: Option<String>,
    pub outbound_no_proxy: Option<String>,
}

impl RuntimeConfig {
    /// Resolve configuration from CLI flags + process environment.
    pub fn from_cli(cli: &Cli) -> Result<Self, std::io::Error> {
        let data_dir = resolve_data_dir(cli.data_dir.as_deref());
        std::fs::create_dir_all(&data_dir)?;

        let jwt_secret = load_or_create_jwt_secret(&data_dir)?;
        let initial_password_env = env_non_empty("INITIAL_PASSWORD").map(Secret::new);
        let api_key_secret = Secret::new(
            env_non_empty("API_KEY_SECRET").unwrap_or_else(|| DEFAULT_API_KEY_SECRET.to_string()),
        );
        let machine_id_salt =
            env_non_empty("MACHINE_ID_SALT").unwrap_or_else(|| DEFAULT_MACHINE_ID_SALT.to_string());

        let fetch_connect_ms = env_ms("FETCH_CONNECT_TIMEOUT_MS", 60_000);
        let minimax_ms = env_ms("MINIMAX_CODE_RESPONSE_HEADERS_TIMEOUT_MS", fetch_connect_ms);

        let log_level = cli
            .log_level
            .clone()
            .or_else(|| env_non_empty("RUST_LOG"))
            .or_else(|| env_non_empty("LOG_LEVEL"))
            .unwrap_or_else(|| "info".to_string());

        let max_body_bytes = env_non_empty("NINEROUTER_PROXY_CLIENT_MAX_BODY_SIZE")
            .and_then(|s| parse_byte_size(&s))
            .unwrap_or(DEFAULT_MAX_BODY_BYTES);

        let base_url = env_non_empty("BASE_URL")
            .or_else(|| env_non_empty("NEXT_PUBLIC_BASE_URL"))
            .unwrap_or_else(|| format!("http://localhost:{}", cli.port));
        let cloud_url = env_non_empty("CLOUD_URL")
            .or_else(|| env_non_empty("NEXT_PUBLIC_CLOUD_URL"))
            .unwrap_or_default();

        Ok(Self {
            host: cli.host.clone(),
            port: cli.port,
            data_dir,
            static_dir: cli.static_dir.clone(),
            log_level,
            log_json: cli.log_json,
            jwt_secret,
            initial_password_env,
            api_key_secret,
            machine_id_salt,
            auth_cookie_secure: env_bool("AUTH_COOKIE_SECURE"),
            trust_proxy: env_bool("TRUST_PROXY"),
            is_dev: env_non_empty("NODE_ENV").as_deref() == Some("development"),
            enable_request_logs: env_bool("ENABLE_REQUEST_LOGS"),
            max_body_bytes,
            fetch_connect_timeout: Duration::from_millis(fetch_connect_ms),
            minimax_code_headers_timeout: Duration::from_millis(minimax_ms),
            stream_stall_timeout: Duration::from_millis(env_ms("STREAM_STALL_TIMEOUT_MS", 360_000)),
            stream_first_chunk_timeout: Duration::from_millis(env_ms(
                "STREAM_FIRST_CHUNK_TIMEOUT_MS",
                200_000,
            )),
            responses_json_idle_timeout: Duration::from_millis(env_ms(
                "RESPONSES_JSON_IDLE_TIMEOUT_MS",
                120_000,
            )),
            empty_peek_deadline: Duration::from_millis(env_ms("EMPTY_PEEK_DEADLINE_MS", 45_000)),
            fetch_keepalive_timeout: Duration::from_millis(env_ms(
                "FETCH_KEEPALIVE_TIMEOUT_MS",
                4_000,
            )),
            base_url,
            cloud_url,
            outbound_http_proxy: env_pair("HTTP_PROXY", "http_proxy"),
            outbound_https_proxy: env_pair("HTTPS_PROXY", "https_proxy"),
            outbound_all_proxy: env_pair("ALL_PROXY", "all_proxy"),
            outbound_no_proxy: env_pair("NO_PROXY", "no_proxy"),
        })
    }

    /// Minimal config for in-process tests (random JWT secret, temp data dir).
    pub fn for_test(data_dir: PathBuf) -> Self {
        Self {
            host: "127.0.0.1".to_string(),
            port: 0,
            data_dir,
            static_dir: None,
            log_level: "warn".to_string(),
            log_json: false,
            jwt_secret: Secret::new("test-jwt-secret-0123456789abcdef0123456789abcdef"),
            initial_password_env: None,
            api_key_secret: Secret::new(DEFAULT_API_KEY_SECRET),
            machine_id_salt: DEFAULT_MACHINE_ID_SALT.to_string(),
            auth_cookie_secure: false,
            trust_proxy: false,
            is_dev: false,
            enable_request_logs: false,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            fetch_connect_timeout: Duration::from_secs(10),
            minimax_code_headers_timeout: Duration::from_secs(10),
            stream_stall_timeout: Duration::from_secs(30),
            stream_first_chunk_timeout: Duration::from_secs(30),
            responses_json_idle_timeout: Duration::from_secs(30),
            empty_peek_deadline: Duration::from_secs(10),
            fetch_keepalive_timeout: Duration::from_secs(4),
            base_url: "http://127.0.0.1:0".to_string(),
            cloud_url: String::new(),
            outbound_http_proxy: None,
            outbound_https_proxy: None,
            outbound_all_proxy: None,
            outbound_no_proxy: None,
        }
    }

    /// Effective initial password (`INITIAL_PASSWORD` env var or `"123456"`).
    pub fn initial_password(&self) -> &str {
        self.initial_password_env
            .as_ref()
            .map(Secret::expose)
            .unwrap_or(DEFAULT_PASSWORD)
    }

    /// True if `INITIAL_PASSWORD` was explicitly supplied via env.
    pub fn has_explicit_initial_password(&self) -> bool {
        self.initial_password_env.is_some()
    }
}

/// Default data dir matching `src/lib/dataDir.js`:
/// Windows → `%APPDATA%\9router`, Unix → `~/.9router`.
pub fn default_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata).join("9router");
            }
        }
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("AppData")
            .join("Roaming")
            .join("9router")
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".9router")
    }
}

/// Resolve `DATA_DIR` matching `getDataDir()` (ignores Unix `/...` paths on Windows).
pub fn resolve_data_dir(configured: Option<&Path>) -> PathBuf {
    let Some(path) = configured else {
        return default_data_dir();
    };
    let s = path.to_string_lossy();
    if s.is_empty() {
        return default_data_dir();
    }
    #[cfg(windows)]
    if s.starts_with('/') {
        tracing::warn!(path = %s, "DATA_DIR is a Unix path on Windows; falling back to default");
        return default_data_dir();
    }
    if std::fs::create_dir_all(path).is_err() {
        tracing::warn!(path = %s, "DATA_DIR not writable; falling back to default");
        return default_data_dir();
    }
    path.to_path_buf()
}

/// Load `JWT_SECRET` from env or `DATA_DIR/jwt-secret` (generating 32 random hex bytes on first boot).
pub fn load_or_create_jwt_secret(data_dir: &Path) -> Result<Secret, std::io::Error> {
    if let Some(env_secret) = env_non_empty("JWT_SECRET") {
        return Ok(Secret::new(env_secret));
    }
    let file = data_dir.join("jwt-secret");
    if let Ok(existing) = std::fs::read_to_string(&file) {
        let trimmed = existing.trim();
        if !trimmed.is_empty() {
            return Ok(Secret::new(trimmed.to_string()));
        }
    }
    std::fs::create_dir_all(data_dir)?;
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    let hex_str = hex::encode(bytes);
    write_secret_file(&file, &hex_str)?;
    Ok(Secret::new(hex_str))
}

/// Write a secret file with 0600 permissions on Unix.
pub fn write_secret_file(path: &Path, contents: &str) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// Parse a positive integer env override in ms (`envMs` in `runtimeConfig.js`).
pub fn env_ms(name: &str, default_ms: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|&n| n > 0)
        .map(|n| n as u64)
        .unwrap_or(default_ms)
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn env_bool(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

fn env_pair(upper: &str, lower: &str) -> Option<String> {
    env_non_empty(upper).or_else(|| env_non_empty(lower))
}

/// Parse human size strings like `"128mb"`, `"64m"`, `"512kb"`, `"1gb"`, `"1048576"`.
pub fn parse_byte_size(raw: &str) -> Option<usize> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let (num, mult): (&str, usize) =
        if let Some(n) = s.strip_suffix("gb").or_else(|| s.strip_suffix('g')) {
            (n, 1024 * 1024 * 1024)
        } else if let Some(n) = s.strip_suffix("mb").or_else(|| s.strip_suffix('m')) {
            (n, 1024 * 1024)
        } else if let Some(n) = s.strip_suffix("kb").or_else(|| s.strip_suffix('k')) {
            (n, 1024)
        } else if let Some(n) = s.strip_suffix('b') {
            (n, 1)
        } else {
            (s.as_str(), 1)
        };
    let n: usize = num.trim().parse().ok()?;
    n.checked_mul(mult).filter(|&v| v > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_byte_sizes() {
        assert_eq!(parse_byte_size("128mb"), Some(128 * 1024 * 1024));
        assert_eq!(parse_byte_size("64M"), Some(64 * 1024 * 1024));
        assert_eq!(parse_byte_size("512kb"), Some(512 * 1024));
        assert_eq!(parse_byte_size("1024"), Some(1024));
        assert_eq!(parse_byte_size("0mb"), None);
        assert_eq!(parse_byte_size("nope"), None);
    }

    #[test]
    fn persists_jwt_secret() {
        let dir = tempfile::tempdir().unwrap();
        let a = load_or_create_jwt_secret(dir.path()).unwrap();
        let b = load_or_create_jwt_secret(dir.path()).unwrap();
        assert_eq!(a.expose().len(), 64);
        assert_eq!(a, b);
    }
}

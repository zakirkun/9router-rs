//! Command-line argument & subcommand definitions, CLI subcommand execution
//! (`connect`, `show`, `xai video`), and root launcher helpers
//! (reference: `cli/cli.js`, `cli/src/cli/commands/{connect,connectTools,show,xaiVideo}.js`,
//! `cli/src/cli/utils/launcherProcess.js`).

use crate::config::{default_data_dir, write_secret_file};
use crate::server::api::cli_tools::{
    apply_connect_tool_in, canonical_connect_tool_id, extract_server_claude_models,
    extract_server_model_for_tool, format_show_table, inspect_cli_tool, inspect_connect_tool_in,
    is_known_connect_tool_token, mask_cli_api_key, reset_connect_tool_in, resolve_connect_tools,
    server_settings_route_for_tool, tool_display_name, tool_needs_model, ClaudeTierModels,
    CliHomeEnv, ConnectToolContext, ToolShowRecord, ALL_CLI_TOOLS, CLAUDE_TIER_MODELS,
    CONNECT_CLI_TOOLS,
};
use base64::Engine;
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const DEFAULT_CONNECT_URL: &str = "http://localhost:20128";
pub const DEFAULT_XAI_VIDEO_MODEL: &str = "xai/grok-imagine-video";
pub const DEFAULT_XAI_VIDEO_TIMEOUT_SEC: u64 = 600;
pub const DEFAULT_XAI_VIDEO_POLL_INTERVAL_MS: u64 = 5000;

/// 9router.rs — local AI routing gateway with format translation, combo & account fallback.
#[derive(Debug, Clone, Parser)]
#[command(name = "9router.rs", version, about, disable_version_flag = true)]
pub struct Cli {
    /// Print version information (`-v` / `-V` / `--version`).
    #[arg(short = 'v', short_alias = 'V', long = "version", action = clap::ArgAction::Version)]
    pub version: Option<bool>,

    /// Port to listen on (default: 20128, env: PORT).
    #[arg(short = 'p', long, env = "PORT", default_value_t = 20128)]
    pub port: u16,

    /// Host/interface to bind (default: 0.0.0.0, env: HOST).
    #[arg(short = 'H', long, env = "HOST", default_value = "0.0.0.0")]
    pub host: String,

    /// Persistent data directory (env: DATA_DIR, default: ~/.9router or %APPDATA%\9router).
    #[arg(long, env = "DATA_DIR")]
    pub data_dir: Option<PathBuf>,

    /// Optional directory of static web UI assets to serve with SPA fallback.
    #[arg(long, env = "NINEROUTER_STATIC_DIR")]
    pub static_dir: Option<PathBuf>,

    /// Log level filter (env: LOG_LEVEL / RUST_LOG, default: info).
    #[arg(long, env = "LOG_LEVEL")]
    pub log_level: Option<String>,

    /// Emit structured JSON logs (env: LOG_JSON).
    #[arg(long, env = "LOG_JSON", default_value_t = false)]
    pub log_json: bool,

    /// Do not open the dashboard URL in a browser automatically.
    #[arg(short = 'n', long, default_value_t = false)]
    pub no_browser: bool,

    /// Enable verbose server logs and mirror log output to `<data_dir>/server.log`.
    #[arg(short = 'l', long, default_value_t = false)]
    pub log: bool,

    /// Skip the startup update check (reference: `cli/cli.js --skip-update`).
    #[arg(long, default_value_t = false)]
    pub skip_update: bool,

    /// Accepted for parity with `9router` CLI (tray UI is not embedded in headless mode).
    #[arg(short = 't', long, default_value_t = false)]
    pub tray: bool,

    /// Optional CLI utility subcommand (`connect`, `show`, `xai`).
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Configure local CLI tools (claude, codex, opencode, droid, crush, kilo, cline, pi, omp, jcode)
    /// to point at a 9Router server.
    Connect {
        /// Target 9Router server URL (default: `http://localhost:20128`).
        #[arg(long = "url")]
        url_flag: Option<String>,
        /// Positional target URL and/or tool names (e.g. `http://host:20128` or `claude codex`).
        #[arg(value_name = "URL_OR_TOOL")]
        positionals: Vec<String>,
        /// Tool(s) to configure (comma-separated or repeated, including `all`).
        #[arg(long, value_delimiter = ',')]
        tools: Vec<String>,
        /// Use this API key directly (skips dashboard login and API key lookup/creation).
        #[arg(long)]
        api_key: Option<String>,
        /// Dashboard password for remote login (env: `NINE_ROUTER_PASSWORD`).
        #[arg(long, env = "NINE_ROUTER_PASSWORD")]
        password: Option<String>,
        /// After login, save server URL and password to `<data_dir>/connect.env` (mode 0600).
        #[arg(long, default_value_t = false)]
        save: bool,
        /// API key name to reuse or create on the server (default: `cli-<hostname>`).
        #[arg(long)]
        key_name: Option<String>,
        /// Model for non-Claude tools (overrides server-configured model).
        #[arg(long)]
        model: Option<String>,
        /// Override Claude Code `ANTHROPIC_DEFAULT_FABLE_MODEL`.
        #[arg(long)]
        fable: Option<String>,
        /// Override Claude Code `ANTHROPIC_DEFAULT_OPUS_MODEL`.
        #[arg(long)]
        opus: Option<String>,
        /// Override Claude Code `ANTHROPIC_DEFAULT_SONNET_MODEL`.
        #[arg(long)]
        sonnet: Option<String>,
        /// Override Claude Code `ANTHROPIC_DEFAULT_HAIKU_MODEL`.
        #[arg(long)]
        haiku: Option<String>,
        /// Print shell environment exports instead of writing local tool config files.
        #[arg(long, default_value_t = false)]
        print_env: bool,
        /// Restore `.bak-9router` backups or remove 9Router settings from the selected tools.
        #[arg(long, default_value_t = false)]
        reset: bool,
        /// Output machine-readable JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Inspect local CLI tool configurations and whether they point to 9Router.
    Show {
        /// Specific tool name(s) to inspect (defaults to all supported CLI tools).
        tools: Vec<String>,
        /// Comma-separated or repeated tool names to inspect (including `all`).
        #[arg(long = "tools", value_delimiter = ',')]
        tools_flag: Vec<String>,
        /// Output machine-readable JSON (API keys remain masked).
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// xAI utilities (`9router.rs xai video ...`).
    Xai {
        #[command(subcommand)]
        action: XaiCommand,
    },
    /// Interactive terminal UI for a server running on this machine (providers, keys, combos,
    /// CLI tool setup, settings).
    Tui {
        /// Server URL to manage (default: `http://localhost:<port>`).
        #[arg(long = "url")]
        url: Option<String>,
        /// Server host (env: `HOST`, default: `localhost`).
        #[arg(short = 'H', long, env = "HOST", default_value = "localhost")]
        host: String,
        /// Server port (env: `PORT`, default: `20128`).
        #[arg(short = 'p', long, env = "PORT", default_value_t = 20128)]
        port: u16,
    },
    /// Download, verify and install the latest GitHub release, replacing this binary.
    Update {
        /// Install even when the published release is not newer than this build.
        #[arg(long, default_value_t = false)]
        force: bool,
        /// Print machine-readable JSON.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum XaiCommand {
    /// Generate a Grok Imagine video via `/v1/videos/generations`, poll until complete, and download MP4.
    Video {
        /// Video generation prompt (`--prompt <text>`).
        #[arg(long = "prompt")]
        prompt_flag: Option<String>,
        /// Positional video generation prompt fallback.
        #[arg(value_name = "PROMPT")]
        prompt_pos: Option<String>,
        /// Output MP4 path (default: `video.mp4`).
        #[arg(short = 'o', long, default_value = "video.mp4")]
        output: PathBuf,
        /// Target video model (default: `xai/grok-imagine-video`).
        #[arg(long, default_value = DEFAULT_XAI_VIDEO_MODEL)]
        model: String,
        /// Video duration in seconds.
        #[arg(long)]
        duration: Option<u32>,
        /// Aspect ratio (e.g. `16:9`, `9:16`, `1:1`).
        #[arg(long)]
        aspect_ratio: Option<String>,
        /// Video resolution (`480p`, `720p`, `1080p`).
        #[arg(long)]
        resolution: Option<String>,
        /// Image input for image-to-video (local file path or http(s)/data URL).
        #[arg(long)]
        image: Option<String>,
        /// Maximum wait time in seconds for the video job (default: 600).
        #[arg(long, default_value_t = DEFAULT_XAI_VIDEO_TIMEOUT_SEC)]
        timeout: u64,
        /// Polling interval in milliseconds (default: 5000).
        #[arg(long, default_value_t = DEFAULT_XAI_VIDEO_POLL_INTERVAL_MS)]
        poll_interval_ms: u64,
        /// Target 9Router gateway base URL (overrides `--host`/`--port` when specified).
        #[arg(long)]
        url: Option<String>,
        /// Gateway port when `--url` is not specified (default: 20128).
        #[arg(short = 'p', long, default_value_t = 20128)]
        port: u16,
        /// Gateway host when `--url` is not specified (default: `127.0.0.1`).
        #[arg(short = 'H', long, default_value = "127.0.0.1")]
        host: String,
        /// Optional 9Router API key (env: `NINE_ROUTER_API_KEY`).
        #[arg(long, env = "NINE_ROUTER_API_KEY")]
        api_key: Option<String>,
        /// Output machine-readable JSON result.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

// ══════════════════════════════════════════════════════════════════════════════
// Shared CLI Helpers & Connect Subcommand (`connect.js` + `connectTools.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Structured arguments extracted from [`Command::Connect`].
#[derive(Debug, Clone, Default)]
pub struct ConnectArgs {
    pub url_flag: Option<String>,
    pub positionals: Vec<String>,
    pub tools: Vec<String>,
    pub api_key: Option<String>,
    pub password: Option<String>,
    pub save: bool,
    pub key_name: Option<String>,
    pub model: Option<String>,
    pub fable: Option<String>,
    pub opus: Option<String>,
    pub sonnet: Option<String>,
    pub haiku: Option<String>,
    pub print_env: bool,
    pub reset: bool,
    pub json: bool,
}

/// Structured result of executing `9router.rs connect`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectOutcome {
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_masked: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_created: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_env_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub connected: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reset: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub env: IndexMap<String, String>,
}

/// Normalize a user-supplied server URL to its origin (`scheme://host[:port]`)
/// (reference: `normalizeServerUrl` in `connect.js`).
pub fn normalize_server_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Server URL cannot be empty".to_string());
    }
    let with_scheme = if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = url::Url::parse(&with_scheme)
        .map_err(|e| format!("Invalid server URL \"{input}\": {e}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "Unsupported server URL scheme \"{scheme}\"; expected http or https"
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("Server URL \"{input}\" is missing a host"))?;
    let origin = match parsed.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    };
    Ok(origin)
}

fn is_remote_plain_http(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    if parsed.scheme() != "http" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    !matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "::1" | "[::1]"
    )
}

fn looks_like_url_arg(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || is_known_connect_tool_token(s) {
        return false;
    }
    s.contains("://")
        || s.contains(':')
        || s.contains('/')
        || s.contains('.')
        || s.eq_ignore_ascii_case("localhost")
}

/// Separate `--url` / positional URL / `--tools` / positional tools cleanly.
pub fn resolve_connect_url_and_tools(
    url_flag: Option<&str>,
    positionals: &[String],
    tools_flag: &[String],
) -> (String, Vec<String>) {
    let mut url: Option<String> = url_flag
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut raw_tools: Vec<String> = tools_flag.to_vec();

    for pos in positionals {
        if url.is_none() && looks_like_url_arg(pos) {
            url = Some(pos.clone());
        } else {
            raw_tools.push(pos.clone());
        }
    }

    (
        url.unwrap_or_else(|| DEFAULT_CONNECT_URL.to_string()),
        raw_tools,
    )
}

/// System hostname used for default `--key-name` (`cli-<hostname>`, max 64 chars).
pub fn default_connect_key_name() -> String {
    let env_host = ["HOSTNAME", "COMPUTERNAME"].into_iter().find_map(|k| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    });
    let host = match env_host {
        Some(h) => h,
        None => {
            #[cfg(unix)]
            {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| "local".to_string())
            }
            #[cfg(not(unix))]
            {
                "local".to_string()
            }
        }
    };
    format!("cli-{host}").chars().take(64).collect()
}

/// Resolve `<data_dir>/connect.env` for `--save` password persistence.
pub fn saved_connect_env_path(data_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = data_dir {
        return dir.join("connect.env");
    }
    if let Ok(env_dir) = std::env::var("DATA_DIR") {
        if !env_dir.trim().is_empty() {
            return PathBuf::from(env_dir).join("connect.env");
        }
    }
    default_data_dir().join("connect.env")
}

/// Load a saved password from `connect.env` only when bound to the exact same `server` origin.
pub fn load_saved_connect_password(env_path: &Path, server: &str) -> Option<String> {
    let text = std::fs::read_to_string(env_path).ok()?;
    let mut values: HashMap<String, String> = HashMap::new();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_uppercase() || b == b'_') {
            continue;
        }
        let raw_v = v.trim();
        let parsed = serde_json::from_str::<String>(raw_v).unwrap_or_else(|_| raw_v.to_string());
        values.insert(key.to_string(), parsed);
    }
    let saved_server = values.get("NINE_ROUTER_SERVER")?;
    let saved_pw = values.get("NINE_ROUTER_PASSWORD")?;
    if saved_server == server && !saved_pw.is_empty() {
        Some(saved_pw.clone())
    } else {
        None
    }
}

/// Persist `NINE_ROUTER_SERVER` and `NINE_ROUTER_PASSWORD` into `connect.env` (mode `0o600` on Unix).
pub fn save_connect_password(
    env_path: &Path,
    server: &str,
    password: &str,
) -> Result<PathBuf, String> {
    let server_json = serde_json::to_string(server).map_err(|e| e.to_string())?;
    let pw_json = serde_json::to_string(password).map_err(|e| e.to_string())?;
    let body = format!("NINE_ROUTER_SERVER={server_json}\nNINE_ROUTER_PASSWORD={pw_json}\n");
    write_secret_file(env_path, &body)
        .map_err(|e| format!("Failed to save {}: {e}", env_path.display()))?;
    Ok(env_path.to_path_buf())
}

/// Extract `auth_token=<value>` from HTTP `Set-Cookie` headers
/// (reference: `extractAuthCookie` in `connect.js`).
pub fn extract_auth_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        for part in raw.split(',') {
            let trimmed = part.trim();
            if let Some(rest) = trimmed.strip_prefix("auth_token=") {
                let token = rest.split(';').next().unwrap_or_default().trim();
                if !token.is_empty() {
                    return Some(format!("auth_token={token}"));
                }
            }
        }
    }
    None
}

fn strip_control_chars(s: &str) -> String {
    s.chars()
        .filter(|&c| !c.is_control() || c == '\n' || c == '\t')
        .collect()
}

fn shell_quote_double(val: &str) -> String {
    let mut out = String::with_capacity(val.len() + 2);
    out.push('"');
    for ch in val.chars() {
        match ch {
            '"' | '\\' | '$' | '`' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

async fn connect_http_json(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    body: Option<&Value>,
    cookie: Option<&str>,
    api_key: Option<&str>,
) -> Result<
    (
        reqwest::StatusCode,
        reqwest::header::HeaderMap,
        Option<Value>,
    ),
    String,
> {
    let mut req = client
        .request(method, url)
        .header(reqwest::header::ACCEPT, "application/json");
    if let Some(b) = body {
        req = req.json(b);
    }
    if let Some(c) = cookie {
        req = req.header(reqwest::header::COOKIE, c);
    }
    if let Some(k) = api_key.filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {k}"));
    }
    let resp = req
        .send()
        .await
        .map_err(|e| format!("Cannot reach {url}: {e}"))?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.bytes().await.unwrap_or_default();
    let mut data: Option<Value> = serde_json::from_slice(&bytes).ok();
    if let Some(Value::Object(ref mut obj)) = data {
        if let Some(Value::String(err_msg)) = obj.get("error").cloned() {
            obj.insert("error".into(), json!(strip_control_chars(&err_msg)));
        }
    }
    Ok((status, headers, data))
}

fn error_field_message(data: Option<&Value>) -> String {
    let Some(val) = data else {
        return "unknown error".to_string();
    };
    if let Some(s) = val.get("error").and_then(Value::as_str) {
        return strip_control_chars(s);
    }
    if let Some(s) = val
        .get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
    {
        return strip_control_chars(s);
    }
    "unknown error".to_string()
}

fn prompt_password_tty() -> Result<String, String> {
    if !std::io::stdin().is_terminal() {
        return Err(
            "Password required: pass --password or set NINE_ROUTER_PASSWORD (or pass --api-key)"
                .to_string(),
        );
    }
    use std::io::Write as _;
    eprint!("9router dashboard password: ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| format!("Failed to read password: {e}"))?;
    let pw = line.trim_end_matches(['\r', '\n']).to_string();
    if pw.is_empty() {
        return Err("Cancelled (empty password)".to_string());
    }
    Ok(pw)
}

struct ServerInheritedModels {
    claude: ClaudeTierModels,
    by_tool: HashMap<String, String>,
    shared: Option<String>,
}

async fn fetch_server_models(
    client: &reqwest::Client,
    server: &str,
    cookie: Option<&str>,
    tools: &[&str],
) -> ServerInheritedModels {
    let mut out = ServerInheritedModels {
        claude: ClaudeTierModels::default(),
        by_tool: HashMap::new(),
        shared: None,
    };
    let Some(cookie) = cookie else {
        return out;
    };

    if tools.contains(&"claude") {
        let url = format!("{server}/api/cli-tools/claude-settings");
        if let Ok((st, _, Some(data))) =
            connect_http_json(client, reqwest::Method::GET, &url, None, Some(cookie), None).await
        {
            if st.is_success() {
                out.claude = extract_server_claude_models(&data);
            }
        }
    }

    let mut routes: Vec<&str> = Vec::new();
    for &tool in tools {
        if tool != "claude" && server_settings_route_for_tool(tool).is_some() {
            routes.push(tool);
        }
    }
    let any_needs_model = tools.iter().any(|t| tool_needs_model(t));
    if any_needs_model && !routes.contains(&"opencode") {
        routes.push("opencode");
    }

    for tool in routes {
        let Some(route) = server_settings_route_for_tool(tool) else {
            continue;
        };
        let url = format!("{server}/api/cli-tools/{route}");
        if let Ok((st, _, Some(data))) =
            connect_http_json(client, reqwest::Method::GET, &url, None, Some(cookie), None).await
        {
            if st.is_success() {
                if let Some(m) = extract_server_model_for_tool(tool, &data) {
                    out.by_tool.insert(tool.to_string(), m);
                }
            }
        }
    }
    out.shared = out.by_tool.get("opencode").cloned();
    out
}

/// Core testable implementation of `9router.rs connect`.
pub async fn execute_connect_in(
    args: &ConnectArgs,
    env: &CliHomeEnv,
    data_dir: &Path,
) -> Result<ConnectOutcome, String> {
    let (raw_url, raw_tools) =
        resolve_connect_url_and_tools(args.url_flag.as_deref(), &args.positionals, &args.tools);
    let selected_tools: Vec<&'static str> = if raw_tools.is_empty() {
        vec!["claude"]
    } else {
        resolve_connect_tools(&raw_tools)?
    };

    if args.reset {
        let mut reset_items = Vec::new();
        let mut failed = Vec::new();
        for &tool in &selected_tools {
            match reset_connect_tool_in(env, tool).await {
                Ok(files) => {
                    let file_strs: Vec<String> = files
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    reset_items.push(json!({
                        "tool": tool,
                        "name": tool_display_name(tool),
                        "files": file_strs,
                        "changed": !file_strs.is_empty(),
                    }));
                }
                Err(err) => {
                    failed.push(json!({ "tool": tool, "error": err }));
                }
            }
        }
        return Ok(ConnectOutcome {
            mode: "reset".to_string(),
            server: None,
            base_url: None,
            api_key_masked: None,
            key_name: None,
            key_created: None,
            saved_env_path: None,
            connected: Vec::new(),
            reset: reset_items,
            skipped: Vec::new(),
            failed,
            warnings: Vec::new(),
            env: IndexMap::new(),
        });
    }

    let server = normalize_server_url(&raw_url)?;
    let base_v1 = format!("{server}/v1");
    let mut warnings = Vec::new();
    if is_remote_plain_http(&server) {
        warnings.push(
            "Plain HTTP: password and API key travel unencrypted. Use only on a trusted LAN/VPN."
                .to_string(),
        );
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;

    let mut cookie: Option<String> = None;
    let mut key_name_used: Option<String> = None;
    let mut key_created: Option<bool> = None;
    let mut saved_env_out: Option<String> = None;

    let api_key = if let Some(provided) = args.api_key.as_deref().filter(|s| !s.is_empty()) {
        provided.to_string()
    } else {
        let env_path = saved_connect_env_path(Some(data_dir));
        let saved_pw = if args.password.is_some() {
            None
        } else {
            load_saved_connect_password(&env_path, &server)
        };
        let used_saved = saved_pw.is_some();
        let password = match args.password.clone().or(saved_pw) {
            Some(pw) if !pw.is_empty() => pw,
            _ => prompt_password_tty()?,
        };

        let login_url = format!("{server}/api/auth/login");
        let (st, headers, data) = connect_http_json(
            &client,
            reqwest::Method::POST,
            &login_url,
            Some(&json!({ "password": password })),
            None,
            None,
        )
        .await?;
        let success = data
            .as_ref()
            .and_then(|d| d.get("success"))
            .and_then(Value::as_bool)
            == Some(true);
        if st != reqwest::StatusCode::OK || !success {
            let mut msg = format!(
                "Login failed ({}): {}",
                st.as_u16(),
                error_field_message(data.as_ref())
            );
            if used_saved {
                msg.push_str(&format!(
                    " — saved password may be stale; delete {} or pass --password",
                    env_path.display()
                ));
            }
            return Err(msg);
        }
        let extracted_cookie = extract_auth_cookie(&headers)
            .ok_or_else(|| "Login succeeded but server returned no session cookie".to_string())?;
        if args.save && !used_saved {
            let saved_path = save_connect_password(&env_path, &server, &password)?;
            saved_env_out = Some(saved_path.to_string_lossy().into_owned());
        }

        let key_name = args
            .key_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(default_connect_key_name);
        let keys_url = format!("{server}/api/keys");
        let (kst, _, kdata) = connect_http_json(
            &client,
            reqwest::Method::GET,
            &keys_url,
            None,
            Some(&extracted_cookie),
            None,
        )
        .await?;
        if kst == reqwest::StatusCode::UNAUTHORIZED {
            return Err(
                "Unauthorized listing API keys — wrong password or session rejected".to_string(),
            );
        }
        if kst != reqwest::StatusCode::OK {
            return Err(format!(
                "Failed to list API keys ({}): {}",
                kst.as_u16(),
                error_field_message(kdata.as_ref())
            ));
        }

        let existing_key = kdata
            .as_ref()
            .and_then(|d| d.get("keys"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|k| {
                    let active = k.get("isActive").and_then(Value::as_bool).unwrap_or(true);
                    let name = k.get("name").and_then(Value::as_str);
                    let secret = k
                        .get("key")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    if active && name == Some(key_name.as_str()) {
                        secret.map(str::to_string)
                    } else {
                        None
                    }
                })
            });

        let resolved_key = if let Some(existing) = existing_key {
            key_created = Some(false);
            existing
        } else {
            let (cst, _, cdata) = connect_http_json(
                &client,
                reqwest::Method::POST,
                &keys_url,
                Some(&json!({ "name": key_name })),
                Some(&extracted_cookie),
                None,
            )
            .await?;
            let new_key = cdata
                .as_ref()
                .and_then(|d| d.get("key"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if !(cst == reqwest::StatusCode::CREATED || cst == reqwest::StatusCode::OK)
                || new_key.is_none()
            {
                return Err(format!(
                    "Failed to create API key ({}): {}",
                    cst.as_u16(),
                    error_field_message(cdata.as_ref())
                ));
            }
            key_created = Some(true);
            new_key.unwrap_or_default()
        };

        key_name_used = Some(key_name);
        cookie = Some(extracted_cookie);
        resolved_key
    };

    let server_models =
        fetch_server_models(&client, &server, cookie.as_deref(), &selected_tools).await;

    // Validate API key and discover listed models via `/v1/models`.
    let available_models: Option<HashSet<String>> = {
        let models_url = format!("{server}/v1/models");
        match connect_http_json(
            &client,
            reqwest::Method::GET,
            &models_url,
            None,
            None,
            Some(&api_key),
        )
        .await
        {
            Ok((st, _, data)) => {
                if st == reqwest::StatusCode::UNAUTHORIZED {
                    return Err("API key rejected by server (/v1/models returned 401)".to_string());
                }
                if st.is_success() {
                    let set = data
                        .as_ref()
                        .and_then(|d| d.get("data"))
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|m| m.get("id").and_then(Value::as_str))
                                .map(str::to_string)
                                .collect::<HashSet<String>>()
                        })
                        .unwrap_or_default();
                    Some(set)
                } else {
                    None
                }
            }
            Err(_) if cookie.is_none() => {
                warnings.push(format!(
                    "Could not reach {models_url} to validate models; continuing with provided --api-key"
                ));
                None
            }
            Err(err) => return Err(err),
        }
    };

    let mut claude_models = ClaudeTierModels::default();
    if selected_tools.contains(&"claude") || args.print_env {
        let flag_values = [
            ("fable", args.fable.as_deref()),
            ("opus", args.opus.as_deref()),
            ("sonnet", args.sonnet.as_deref()),
            ("haiku", args.haiku.as_deref()),
        ];
        for (flag, cli_val) in flag_values {
            let effective = cli_val
                .filter(|s| !s.is_empty())
                .or_else(|| server_models.claude.get(flag))
                .map(str::to_string);
            if let (Some(ref m), Some(ref avail)) = (&effective, &available_models) {
                let check_id = m.strip_suffix("[1m]").unwrap_or(m.as_str());
                if !avail.contains(check_id) {
                    warnings.push(format!(
                        "claude {flag}: \"{m}\" not listed by server — override with --{flag} <model>"
                    ));
                }
            }
            claude_models.set(flag, effective);
        }
    }

    let mut tool_models: HashMap<String, Option<String>> = HashMap::new();
    let mut seen_checked: HashSet<String> = HashSet::new();
    for &tool in &selected_tools {
        if !tool_needs_model(tool) {
            continue;
        }
        let chosen = args
            .model
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| server_models.by_tool.get(tool).cloned())
            .or_else(|| server_models.shared.clone());
        if let (Some(ref m), Some(ref avail)) = (&chosen, &available_models) {
            if seen_checked.insert(m.clone()) && !avail.contains(m.as_str()) {
                warnings.push(format!(
                    "model: \"{m}\" not listed by server — override with --model <model>"
                ));
            }
        }
        tool_models.insert(tool.to_string(), chosen);
    }

    if args.print_env {
        let mut env_exports = IndexMap::new();
        env_exports.insert("OPENAI_BASE_URL".to_string(), base_v1.clone());
        env_exports.insert("OPENAI_API_KEY".to_string(), api_key.clone());
        env_exports.insert("ANTHROPIC_BASE_URL".to_string(), base_v1.clone());
        env_exports.insert("ANTHROPIC_AUTH_TOKEN".to_string(), api_key.clone());
        for &(flag, env_key) in CLAUDE_TIER_MODELS {
            if let Some(m) = claude_models.get(flag) {
                env_exports.insert(env_key.to_string(), m.to_string());
            }
        }
        return Ok(ConnectOutcome {
            mode: "print-env".to_string(),
            server: Some(server),
            base_url: Some(base_v1),
            api_key_masked: Some(mask_cli_api_key(&api_key)),
            key_name: key_name_used,
            key_created,
            saved_env_path: saved_env_out,
            connected: Vec::new(),
            reset: Vec::new(),
            skipped: Vec::new(),
            failed: Vec::new(),
            warnings,
            env: env_exports,
        });
    }

    let mut connected = Vec::new();
    let mut skipped = Vec::new();
    let mut failed = Vec::new();
    for &tool in &selected_tools {
        let model_opt = tool_models.get(tool).cloned().flatten();
        if tool_needs_model(tool) && model_opt.is_none() {
            skipped.push(tool.to_string());
            continue;
        }
        let ctx = ConnectToolContext {
            base_url: server.clone(),
            api_key: api_key.clone(),
            model: model_opt.clone(),
            claude_models: claude_models.clone(),
        };
        match apply_connect_tool_in(env, tool, &ctx).await {
            Ok(files) => {
                let file_strs: Vec<String> = files
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                connected.push(json!({
                    "tool": tool,
                    "name": tool_display_name(tool),
                    "files": file_strs,
                    "model": model_opt,
                }));
            }
            Err(err) => {
                failed.push(json!({
                    "tool": tool,
                    "name": tool_display_name(tool),
                    "error": err,
                }));
            }
        }
    }

    Ok(ConnectOutcome {
        mode: "connect".to_string(),
        server: Some(server),
        base_url: Some(base_v1),
        api_key_masked: Some(mask_cli_api_key(&api_key)),
        key_name: key_name_used,
        key_created,
        saved_env_path: saved_env_out,
        connected,
        reset: Vec::new(),
        skipped,
        failed,
        warnings,
        env: IndexMap::new(),
    })
}

/// Format shell `export` lines for `9router.rs connect --print-env`.
pub fn format_print_env_exports(env: &IndexMap<String, String>) -> String {
    let mut out = String::new();
    for (k, v) in env {
        out.push_str(&format!("export {k}={}\n", shell_quote_double(v)));
    }
    out
}

/// CLI entrypoint for `9router.rs connect`.
pub async fn run_connect(args: ConnectArgs, data_dir: Option<&Path>) -> anyhow::Result<()> {
    let env = CliHomeEnv::current().map_err(anyhow::Error::msg)?;
    let dir = data_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(default_data_dir);
    let outcome = execute_connect_in(&args, &env, &dir)
        .await
        .map_err(anyhow::Error::msg)?;

    if args.json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else if outcome.mode == "print-env" {
        for w in &outcome.warnings {
            eprintln!("Warning: {w}");
        }
        print!("{}", format_print_env_exports(&outcome.env));
    } else if outcome.mode == "reset" {
        for item in &outcome.reset {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
            let files: Vec<&str> = item
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if files.is_empty() {
                println!("• {name}: nothing to reset");
            } else {
                println!(
                    "OK {name}: restored/removed 9router settings ({})",
                    files.join(", ")
                );
            }
        }
        for fail in &outcome.failed {
            let tool = fail.get("tool").and_then(Value::as_str).unwrap_or("tool");
            let err = fail
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            eprintln!("ERR {tool}: {err}");
        }
    } else {
        for w in &outcome.warnings {
            eprintln!("Warning: {w}");
        }
        if let (Some(name), Some(created), Some(masked)) = (
            outcome.key_name.as_deref(),
            outcome.key_created,
            outcome.api_key_masked.as_deref(),
        ) {
            let verb = if created { "Created" } else { "Reusing" };
            println!("• {verb} API key \"{name}\" ({masked})");
        }
        if let Some(ref saved) = outcome.saved_env_path {
            println!("• Saved password to {saved} (mode 0600)");
        }
        for item in &outcome.connected {
            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
            let files: Vec<&str> = item
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            println!("OK {name} -> {}", files.join(", "));
        }
        for tool in &outcome.skipped {
            println!(
                "SKIP {}: no model configured on the server — pass --model <model>",
                tool_display_name(tool)
            );
        }
        for fail in &outcome.failed {
            let name = fail.get("name").and_then(Value::as_str).unwrap_or("tool");
            let err = fail
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            eprintln!("ERR {name}: {err}");
        }
        if let Some(ref base) = outcome.base_url {
            println!("   Base URL: {base}");
        }
    }

    if !outcome.failed.is_empty() || !outcome.skipped.is_empty() {
        anyhow::bail!(
            "connect finished with {} failed and {} skipped tool(s)",
            outcome.failed.len(),
            outcome.skipped.len()
        );
    }
    Ok(())
}

// ══════════════════════════════════════════════════════════════════════════════
// Show Subcommand (`show.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Resolve requested tool tokens for `9router.rs show` (supports `--tools`, positionals, `all`,
/// aliases, and all extra tools in [`ALL_CLI_TOOLS`]).
pub fn resolve_show_tools(positional: &[String], flag: &[String]) -> Result<Vec<String>, String> {
    let mut combined: Vec<String> = Vec::new();
    for s in positional.iter().chain(flag.iter()) {
        for part in s.split(',') {
            let tok = part.trim();
            if !tok.is_empty() {
                combined.push(tok.to_string());
            }
        }
    }
    if combined.is_empty() {
        return Ok(CONNECT_CLI_TOOLS.iter().map(|s| (*s).to_string()).collect());
    }

    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for tok in combined {
        if tok.eq_ignore_ascii_case("all") {
            for &id in CONNECT_CLI_TOOLS {
                if seen.insert(id.to_string()) {
                    out.push(id.to_string());
                }
            }
            continue;
        }
        if let Some(canonical) = canonical_connect_tool_id(&tok) {
            if seen.insert(canonical.to_string()) {
                out.push(canonical.to_string());
            }
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if ALL_CLI_TOOLS.contains(&lower.as_str()) {
            if seen.insert(lower.clone()) {
                out.push(lower);
            }
            continue;
        }
        return Err(format!(
            "Unknown tool \"{tok}\". Supported: {}, all",
            CONNECT_CLI_TOOLS.join(", ")
        ));
    }
    Ok(out)
}

/// Inspect tools inside `env` for `9router.rs show`.
pub async fn execute_show_in(
    env: &CliHomeEnv,
    positional: &[String],
    flag: &[String],
) -> Result<Vec<ToolShowRecord>, String> {
    let targets = resolve_show_tools(positional, flag)?;
    let mut records = Vec::with_capacity(targets.len());
    for t in targets {
        if canonical_connect_tool_id(&t).is_some() {
            records.push(inspect_connect_tool_in(env, &t).await);
        } else {
            let raw = inspect_cli_tool(&t).await;
            let configured = raw
                .get("configured")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let cfg_path = raw
                .get("configPath")
                .or_else(|| raw.get("settingsPath"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let err = raw.get("error").and_then(Value::as_str).map(str::to_string);
            let files = if cfg_path.is_empty() {
                Vec::new()
            } else {
                vec![cfg_path.clone()]
            };
            records.push(ToolShowRecord {
                id: t.clone(),
                tool: t.clone(),
                name: t,
                files,
                config_path: cfg_path,
                configured,
                base_url: None,
                api_key: None,
                models: IndexMap::new(),
                active: None,
                error: err,
            });
        }
    }
    Ok(records)
}

/// CLI entrypoint for `9router.rs show`.
pub async fn run_show(
    tools: Vec<String>,
    tools_flag: Vec<String>,
    json_out: bool,
) -> anyhow::Result<()> {
    let env = CliHomeEnv::current().map_err(anyhow::Error::msg)?;
    let records = execute_show_in(&env, &tools, &tools_flag)
        .await
        .map_err(anyhow::Error::msg)?;
    if json_out {
        println!("{}", serde_json::to_string_pretty(&records)?);
    } else {
        print!("{}", format_show_table(&records));
    }
    if records.iter().any(|r| r.error.is_some()) {
        anyhow::bail!("one or more CLI tool configurations could not be parsed");
    }
    Ok(())
}

// ══════════════════════════════════════════════════════════════════════════════
// xAI Video Subcommand (`xaiVideo.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Structured arguments for `9router.rs xai video`.
#[derive(Debug, Clone)]
pub struct XaiVideoArgs {
    pub prompt: String,
    pub output: PathBuf,
    pub model: String,
    pub duration: Option<u32>,
    pub aspect_ratio: Option<String>,
    pub resolution: Option<String>,
    pub image: Option<String>,
    pub timeout_sec: u64,
    pub poll_interval_ms: u64,
    pub base_url: String,
    pub api_key: Option<String>,
    pub json: bool,
}

/// Structured output returned on successful `9router.rs xai video` completion.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct XaiVideoResult {
    pub ok: bool,
    pub request_id: String,
    pub status: String,
    pub output: String,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_url: Option<String>,
}

/// Redact any `Bearer <token>` substrings from error text (reference: `sanitizeText` in `xaiVideo.js`).
pub fn sanitize_bearer_text(text: &str) -> String {
    static BEARER_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)Bearer\s+[A-Za-z0-9._~+/=-]{8,}").ok());
    match BEARER_RE.as_ref() {
        Some(re) => re.replace_all(text, "Bearer [redacted]").into_owned(),
        None => text.to_string(),
    }
}

/// Convert a local image file path into a `data:<mime>;base64,...` URL,
/// leaving `http(s):` and `data:` URLs untouched (reference: `imageInputToUrl` in `xaiVideo.js`).
pub fn image_input_to_url(input: &str) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Image input cannot be empty".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("data:") {
        return Ok(trimmed.to_string());
    }
    let path = Path::new(trimmed);
    let bytes = std::fs::read(path)
        .map_err(|e| format!("Failed to read image file {}: {e}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => "image/jpeg",
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(format!("data:{mime};base64,{encoded}"))
}

/// Resolve gateway base URL for `xai video` (`--url` overrides `--host`/`--port`).
pub fn resolve_video_base_url(url: Option<&str>, host: &str, port: u16) -> String {
    if let Some(raw) = url.map(str::trim).filter(|s| !s.is_empty()) {
        let with_scheme = if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else {
            format!("http://{raw}")
        };
        with_scheme.trim_end_matches('/').to_string()
    } else {
        format!("http://{host}:{port}")
    }
}

fn encode_uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

enum VideoPayloadSource {
    Url(String),
    Base64(String),
}

fn extract_video_source(result: &Value) -> Option<VideoPayloadSource> {
    let url_candidates = [
        result.get("video").and_then(|v| v.get("url")),
        result
            .get("video")
            .and_then(|v| v.get("file_output"))
            .and_then(|f| f.get("public_url")),
        result
            .get("videos")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("url")),
        result
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("url")),
        result.get("url"),
    ];
    for candidate in url_candidates.into_iter().flatten() {
        if let Some(u) = candidate.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((_, b64)) = u.split_once(";base64,") {
                if u.to_ascii_lowercase().starts_with("data:") {
                    return Some(VideoPayloadSource::Base64(b64.to_string()));
                }
            }
            return Some(VideoPayloadSource::Url(u.to_string()));
        }
    }

    let b64_candidates = [
        result.get("video").and_then(|v| v.get("b64_json")),
        result
            .get("videos")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("b64_json")),
        result
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|v| v.get("b64_json")),
        result.get("b64_json"),
    ];
    for candidate in b64_candidates.into_iter().flatten() {
        if let Some(b64) = candidate.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(VideoPayloadSource::Base64(b64.to_string()));
        }
    }
    None
}

fn part_path_for(output: &Path) -> PathBuf {
    let mut os = output.as_os_str().to_os_string();
    os.push(".part");
    PathBuf::from(os)
}

async fn atomic_replace_part(part: &Path, output: &Path) -> Result<(), String> {
    match tokio::fs::rename(part, output).await {
        Ok(()) => Ok(()),
        Err(first_err) => {
            #[cfg(windows)]
            {
                if output.exists() {
                    let _ = tokio::fs::remove_file(output).await;
                    if tokio::fs::rename(part, output).await.is_ok() {
                        return Ok(());
                    }
                }
            }
            let _ = tokio::fs::remove_file(part).await;
            Err(format!(
                "Failed to move {} to {}: {first_err}",
                part.display(),
                output.display()
            ))
        }
    }
}

async fn save_video_atomically(
    client: &reqwest::Client,
    source: &VideoPayloadSource,
    output: &Path,
) -> Result<u64, String> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
        }
    }
    let part = part_path_for(output);

    let write_res: Result<u64, String> = match source {
        VideoPayloadSource::Base64(b64) => {
            let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(cleaned.as_bytes())
                .map_err(|e| format!("Failed to decode base64 video payload: {e}"))?;
            tokio::fs::write(&part, &decoded)
                .await
                .map_err(|e| format!("Failed to write {}: {e}", part.display()))?;
            Ok(decoded.len() as u64)
        }
        VideoPayloadSource::Url(url) => {
            let resp = client.get(url).send().await.map_err(|e| {
                format!("Download failed: {}", sanitize_bearer_text(&e.to_string()))
            })?;
            if !resp.status().is_success() {
                return Err(format!("Download failed: HTTP {}", resp.status().as_u16()));
            }
            let mut file = tokio::fs::File::create(&part)
                .await
                .map_err(|e| format!("Failed to create {}: {e}", part.display()))?;
            let mut stream = resp.bytes_stream();
            let mut written: u64 = 0;
            while let Some(chunk_res) = stream.next().await {
                let chunk = chunk_res.map_err(|e| {
                    format!(
                        "Download interrupted: {}",
                        sanitize_bearer_text(&e.to_string())
                    )
                })?;
                use tokio::io::AsyncWriteExt as _;
                file.write_all(&chunk)
                    .await
                    .map_err(|e| format!("Failed to write {}: {e}", part.display()))?;
                written = written.saturating_add(chunk.len() as u64);
            }
            use tokio::io::AsyncWriteExt as _;
            file.flush()
                .await
                .map_err(|e| format!("Failed to flush {}: {e}", part.display()))?;
            Ok(written)
        }
    };

    match write_res {
        Ok(bytes) => {
            atomic_replace_part(&part, output).await?;
            Ok(bytes)
        }
        Err(err) => {
            let _ = tokio::fs::remove_file(&part).await;
            Err(err)
        }
    }
}

fn is_failed_video_status(status: &str) -> bool {
    matches!(
        status,
        "failed" | "error" | "expired" | "cancelled" | "canceled"
    )
}

fn is_success_video_status(status: &str) -> bool {
    matches!(status, "done" | "completed" | "succeeded")
}

/// Core testable implementation of `9router.rs xai video`:
/// `POST /v1/videos/generations` -> poll `GET /v1/videos/{id}` -> atomic MP4 download/decode.
pub async fn execute_xai_video(args: &XaiVideoArgs) -> Result<XaiVideoResult, String> {
    let prompt = args.prompt.trim();
    if prompt.is_empty() {
        return Err("--prompt is required".to_string());
    }

    let mut body = serde_json::Map::new();
    body.insert("model".into(), json!(args.model));
    body.insert("prompt".into(), json!(prompt));
    if let Some(dur) = args.duration {
        body.insert("duration".into(), json!(dur));
    }
    if let Some(ref ratio) = args.aspect_ratio {
        if !ratio.trim().is_empty() {
            body.insert("aspect_ratio".into(), json!(ratio.trim()));
        }
    }
    if let Some(ref res) = args.resolution {
        if !res.trim().is_empty() {
            body.insert("resolution".into(), json!(res.trim()));
        }
    }
    if let Some(ref img) = args.image {
        let img_url = image_input_to_url(img)?;
        body.insert("image".into(), json!({ "url": img_url }));
    }

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|e| format!("Failed to initialize HTTP client: {e}"))?;

    let base = args.base_url.trim_end_matches('/');
    let create_url = format!("{base}/v1/videos/generations");
    let mut create_req = client
        .post(&create_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .json(&Value::Object(body));
    if let Some(ref key) = args.api_key {
        if !key.is_empty() {
            create_req = create_req.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
        }
    }
    let create_resp = create_req.send().await.map_err(|e| {
        format!(
            "Failed to contact {create_url}: {}",
            sanitize_bearer_text(&e.to_string())
        )
    })?;
    let create_status = create_resp.status();
    let connection_id = create_resp
        .headers()
        .get("x-9router-connection-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let create_raw = create_resp.text().await.unwrap_or_default();
    let create_json: Option<Value> = serde_json::from_str(&create_raw).ok();

    let request_id = create_json
        .as_ref()
        .and_then(|v| {
            v.get("request_id")
                .or_else(|| v.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string);

    // Handle synchronous completion if the server already returned a terminal video payload.
    let immediate_status = create_json
        .as_ref()
        .and_then(|v| v.get("status"))
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase);
    if create_status.is_success() {
        if let Some(ref val) = create_json {
            if immediate_status
                .as_deref()
                .is_some_and(is_success_video_status)
                && extract_video_source(val).is_some()
            {
                let source = extract_video_source(val).ok_or_else(|| {
                    "Job finished but no video URL or payload was returned".to_string()
                })?;
                let video_url = match &source {
                    VideoPayloadSource::Url(u) => Some(u.clone()),
                    VideoPayloadSource::Base64(_) => None,
                };
                let bytes = save_video_atomically(&client, &source, &args.output).await?;
                return Ok(XaiVideoResult {
                    ok: true,
                    request_id: request_id.unwrap_or_else(|| "immediate".to_string()),
                    status: immediate_status.unwrap_or_else(|| "completed".to_string()),
                    output: args.output.to_string_lossy().into_owned(),
                    bytes,
                    video_url,
                });
            }
        }
    }

    let Some(request_id) = request_id.filter(|_| create_status.is_success()) else {
        let detail = create_json
            .as_ref()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| v.get("error").and_then(Value::as_str))
            })
            .unwrap_or(if create_raw.is_empty() {
                "video generation create failed"
            } else {
                create_raw.as_str()
            });
        let sanitized: String = sanitize_bearer_text(detail).chars().take(500).collect();
        let mut msg = format!(
            "Create failed (HTTP {}): {sanitized}",
            create_status.as_u16()
        );
        if create_status == reqwest::StatusCode::BAD_REQUEST
            && detail.to_ascii_lowercase().contains("no credentials")
        {
            msg.push_str(
                "\n   Connect an xAI account first: dashboard -> Providers -> xAI (Grok).",
            );
        }
        return Err(msg);
    };

    if !args.json {
        eprintln!("Job accepted: {request_id}");
    }

    let deadline = Instant::now() + Duration::from_secs(args.timeout_sec.max(1));
    let poll_interval = Duration::from_millis(args.poll_interval_ms.max(1));
    let poll_url = format!("{base}/v1/videos/{}", encode_uri_component(&request_id));
    let mut last_progress_line = String::new();

    let (final_status, final_body) = loop {
        if Instant::now() > deadline {
            return Err(format!(
                "Timed out after {}s waiting for video job {request_id}",
                args.timeout_sec
            ));
        }

        let mut poll_req = client
            .get(&poll_url)
            .header(reqwest::header::ACCEPT, "application/json");
        if let Some(ref key) = args.api_key {
            if !key.is_empty() {
                poll_req = poll_req.header(reqwest::header::AUTHORIZATION, format!("Bearer {key}"));
            }
        }
        if let Some(ref cid) = connection_id {
            poll_req = poll_req.header("x-connection-id", cid);
        }

        let poll_resp = poll_req
            .send()
            .await
            .map_err(|e| format!("Polling failed: {}", sanitize_bearer_text(&e.to_string())))?;
        let st = poll_resp.status();
        let raw = poll_resp.text().await.unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&raw).ok();

        if st == reqwest::StatusCode::OK {
            if let Some(body) = parsed {
                let status_str = body
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("pending")
                    .to_ascii_lowercase();
                if !args.json {
                    let progress_suffix = body
                        .get("progress")
                        .and_then(Value::as_f64)
                        .filter(|p| p.is_finite())
                        .map(|p| format!(" {p:.0}%"))
                        .unwrap_or_default();
                    let line = format!("Status: {status_str}{progress_suffix}");
                    if line != last_progress_line {
                        last_progress_line = line.clone();
                        eprintln!("{line}");
                    }
                }
                if is_failed_video_status(&status_str) {
                    let err_msg = body
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .or_else(|| body.get("error").and_then(Value::as_str))
                        .unwrap_or("video generation failed");
                    return Err(format!(
                        "Job {request_id} failed: {}",
                        sanitize_bearer_text(err_msg)
                    ));
                }
                if is_success_video_status(&status_str) {
                    break (status_str, body);
                }
            }
        } else if st.as_u16() >= 400
            && st != reqwest::StatusCode::TOO_MANY_REQUESTS
            && st != reqwest::StatusCode::SERVICE_UNAVAILABLE
        {
            let snippet: String = sanitize_bearer_text(&raw).chars().take(300).collect();
            return Err(format!("Polling failed (HTTP {}): {snippet}", st.as_u16()));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "Timed out after {}s waiting for video job {request_id}",
                args.timeout_sec
            ));
        }
        tokio::time::sleep(poll_interval.min(remaining)).await;
    };

    let source = extract_video_source(&final_body)
        .ok_or_else(|| "Job finished but no video URL or payload was returned".to_string())?;
    let video_url = match &source {
        VideoPayloadSource::Url(u) => Some(u.clone()),
        VideoPayloadSource::Base64(_) => None,
    };

    let bytes = save_video_atomically(&client, &source, &args.output).await?;
    Ok(XaiVideoResult {
        ok: true,
        request_id,
        status: final_status,
        output: args.output.to_string_lossy().into_owned(),
        bytes,
        video_url,
    })
}

/// CLI entrypoint for `9router.rs xai video`.
pub async fn run_xai_video(args: XaiVideoArgs) -> anyhow::Result<()> {
    let part = part_path_for(&args.output);
    let fut = execute_xai_video(&args);
    let res = tokio::select! {
        r = fut => r,
        _ = tokio::signal::ctrl_c() => {
            let _ = tokio::fs::remove_file(&part).await;
            anyhow::bail!("Cancelled");
        }
    };
    let outcome = res.map_err(anyhow::Error::msg)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&outcome)?);
    } else {
        println!("Saved {} ({} bytes)", outcome.output, outcome.bytes);
    }
    Ok(())
}

// ══════════════════════════════════════════════════════════════════════════════
// Root Launcher Helpers (`cli.js` + `launcherProcess.js`)
// ══════════════════════════════════════════════════════════════════════════════

/// Launcher PID record persisted at `<data_dir>/launcher.pid`
/// (reference: `cli/src/cli/utils/launcherProcess.js`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PidRecord {
    pub cli_pid: u32,
    pub server_pid: Option<u32>,
    pub port: u16,
    pub exe: String,
}

/// Normalize an executable name (`trim`, lowercase, strip `.exe` suffix).
pub fn normalize_exe_name(name: &str) -> String {
    let trimmed = name.trim().to_ascii_lowercase();
    trimmed.strip_suffix(".exe").unwrap_or(&trimmed).to_string()
}

/// Strict allowlist of 9Router binary names so stale PID files NEVER kill unrelated or test processes.
pub fn is_allowed_launcher_exe(exe_name: &str) -> bool {
    let basename = Path::new(exe_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(exe_name);
    matches!(
        normalize_exe_name(basename).as_str(),
        "ninerouter" | "9router" | "9router.rs" | "9router-rs"
    )
}

/// Read `<data_dir>/launcher.pid` (supports JSON `PidRecord` format).
pub fn read_pid_record(pid_file: &Path) -> Option<PidRecord> {
    let text = std::fs::read_to_string(pid_file).ok()?;
    let rec: PidRecord = serde_json::from_str(text.trim()).ok()?;
    if rec.cli_pid == 0 || rec.exe.trim().is_empty() {
        return None;
    }
    Some(rec)
}

/// Atomically write `<data_dir>/launcher.pid` via a temp file + rename.
pub fn write_pid_record(pid_file: &Path, port: u16) -> Result<PidRecord, std::io::Error> {
    if let Some(parent) = pid_file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let pid = std::process::id();
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "ninerouter".to_string());
    let record = PidRecord {
        cli_pid: pid,
        server_pid: Some(pid),
        port,
        exe,
    };
    let tmp = pid_file.with_extension(format!("pid.{pid}.tmp"));
    let body = serde_json::to_string(&record)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(&tmp, body)?;
    if std::fs::rename(&tmp, pid_file).is_err() {
        #[cfg(windows)]
        {
            if pid_file.exists() {
                let _ = std::fs::remove_file(pid_file);
            }
            if std::fs::rename(&tmp, pid_file).is_err() {
                let _ = std::fs::copy(&tmp, pid_file);
                let _ = std::fs::remove_file(&tmp);
            }
        }
        #[cfg(not(windows))]
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    Ok(record)
}

/// Remove `<data_dir>/launcher.pid` only when it still belongs to `owner_pid`.
pub fn remove_pid_record_if_owner(pid_file: &Path, owner_pid: u32) {
    let Some(rec) = read_pid_record(pid_file) else {
        return;
    };
    if rec.cli_pid == owner_pid {
        let _ = std::fs::remove_file(pid_file);
    }
}

/// Testable core of `stop_previous_instance`: validates same port, PID hygiene, and matching
/// allowed 9Router executable before signaling.
pub fn stop_recorded_instance_with<FA, FL, FS>(
    record: &PidRecord,
    target_port: u16,
    self_pid: u32,
    mut is_alive: FA,
    mut lookup_exe: FL,
    mut signal_pid: FS,
) -> Vec<u32>
where
    FA: FnMut(u32) -> bool,
    FL: FnMut(u32) -> Option<String>,
    FS: FnMut(u32, bool) -> bool,
{
    if record.port != target_port || !is_allowed_launcher_exe(&record.exe) {
        return Vec::new();
    }
    let expected = normalize_exe_name(
        Path::new(&record.exe)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&record.exe),
    );
    let mut candidates: Vec<u32> = Vec::new();
    for pid in [record.server_pid, Some(record.cli_pid)]
        .into_iter()
        .flatten()
    {
        if pid > 1 && pid != self_pid && !candidates.contains(&pid) {
            candidates.push(pid);
        }
    }

    let mut signaled = Vec::new();
    for pid in candidates {
        if !is_alive(pid) {
            continue;
        }
        let Some(actual_exe) = lookup_exe(pid) else {
            continue;
        };
        let actual_base = Path::new(&actual_exe)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&actual_exe);
        if normalize_exe_name(actual_base) != expected || !is_allowed_launcher_exe(actual_base) {
            continue;
        }
        if signal_pid(pid, false) {
            signaled.push(pid);
        }
    }
    signaled
}

fn os_lookup_exe_name(pid: u32) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let out = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('"') {
                continue;
            }
            let parts: Vec<&str> = trimmed.split("\",\"").collect();
            if let (Some(img), Some(pid_col)) = (parts.first(), parts.get(1)) {
                let parsed_pid = pid_col.trim_matches('"').parse::<u32>().ok();
                if parsed_pid == Some(pid) {
                    return Some(img.trim_matches('"').to_string());
                }
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        if let Ok(target) = std::fs::read_link(format!("/proc/{pid}/exe")) {
            if let Some(name) = target.file_name().and_then(|n| n.to_str()) {
                return Some(name.to_string());
            }
        }
        let out = std::process::Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "comm="])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

fn os_is_pid_alive(pid: u32) -> bool {
    if pid <= 1 {
        return false;
    }
    #[cfg(windows)]
    {
        os_lookup_exe_name(pid).is_some()
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

fn os_signal_pid(pid: u32, force: bool) -> bool {
    if pid <= 1 || pid == std::process::id() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new("taskkill");
        if force {
            cmd.args(["/F", "/T", "/PID", &pid.to_string()]);
        } else {
            cmd.args(["/PID", &pid.to_string()]);
        }
        cmd.creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
    #[cfg(not(windows))]
    {
        let sig = if force { "-KILL" } else { "-TERM" };
        std::process::Command::new("kill")
            .args([sig, &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }
}

/// Safely stop a previous `9router.rs` / `ninerouter` instance recorded in `<data_dir>/launcher.pid`
/// if it is still running on the same `port` with a matching allowed executable name.
pub async fn stop_previous_instance(pid_file: &Path, port: u16) -> Vec<u32> {
    let Some(record) = read_pid_record(pid_file) else {
        return Vec::new();
    };
    let pid_file_owned = pid_file.to_path_buf();
    let self_pid = std::process::id();
    let rec_clone = record.clone();

    let signaled = tokio::task::spawn_blocking(move || {
        stop_recorded_instance_with(
            &rec_clone,
            port,
            self_pid,
            os_is_pid_alive,
            os_lookup_exe_name,
            os_signal_pid,
        )
    })
    .await
    .unwrap_or_default();

    if !signaled.is_empty() {
        // Wait up to 1500ms for graceful shutdown before escalating to force-kill.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let pids_check = signaled.clone();
            let all_gone = tokio::task::spawn_blocking(move || {
                pids_check.into_iter().all(|p| !os_is_pid_alive(p))
            })
            .await
            .unwrap_or(true);
            if all_gone {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let remaining = signaled.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for pid in remaining {
                if os_is_pid_alive(pid) {
                    let _ = os_signal_pid(pid, true);
                }
            }
        })
        .await;

        // Wait briefly for the TCP port to be released.
        let port_deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < port_deadline {
            let probe = tokio::time::timeout(
                Duration::from_millis(150),
                tokio::net::TcpStream::connect(("127.0.0.1", port)),
            )
            .await;
            if !matches!(probe, Ok(Ok(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    remove_pid_record_if_owner(&pid_file_owned, record.cli_pid);
    signaled
}

/// Resolve the effective tracing log level when `-l`/`--log` is specified.
/// Explicit `--log-level`, `RUST_LOG`, or `LOG_LEVEL` always take precedence.
pub fn effective_log_level(cli: &Cli, configured_level: &str) -> String {
    if !cli.log {
        return configured_level.to_string();
    }
    let has_explicit = cli.log_level.is_some()
        || std::env::var("RUST_LOG")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
        || std::env::var("LOG_LEVEL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    if !has_explicit && configured_level.eq_ignore_ascii_case("info") {
        "debug".to_string()
    } else {
        configured_level.to_string()
    }
}

fn env_is_truthy(val: Option<&str>) -> bool {
    val.map(str::trim)
        .is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

/// Pure decision helper determining whether the launcher should auto-open a browser.
pub fn should_open_browser_with_env<F>(
    no_browser_flag: bool,
    tray_mode: bool,
    is_interactive_tty: bool,
    has_dockerenv: bool,
    is_linux: bool,
    mut get_env: F,
) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    if no_browser_flag || tray_mode || !is_interactive_tty || has_dockerenv {
        return false;
    }
    if env_is_truthy(get_env("NINE_ROUTER_NO_BROWSER").as_deref()) {
        return false;
    }
    if get_env("CI").is_some_and(|v| !v.trim().is_empty()) {
        return false;
    }
    if env_is_truthy(get_env("CODESPACES").as_deref())
        || get_env("GITHUB_CODESPACES_PORT_FORWARDING_DOMAIN").is_some_and(|v| !v.trim().is_empty())
    {
        return false;
    }
    if get_env("SSH_CONNECTION").is_some_and(|v| !v.trim().is_empty())
        || get_env("SSH_TTY").is_some_and(|v| !v.trim().is_empty())
    {
        return false;
    }
    if is_linux {
        let has_display = get_env("DISPLAY").is_some_and(|v| !v.trim().is_empty())
            || get_env("WAYLAND_DISPLAY").is_some_and(|v| !v.trim().is_empty());
        if !has_display {
            return false;
        }
    }
    true
}

/// Check whether auto-opening the browser is safe and enabled in the current process environment.
pub fn should_open_browser(no_browser_flag: bool, tray_mode: bool) -> bool {
    if cfg!(test) {
        return false;
    }
    let is_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let has_dockerenv = Path::new("/.dockerenv").exists();
    let is_linux = cfg!(target_os = "linux");
    should_open_browser_with_env(
        no_browser_flag,
        tray_mode,
        is_tty,
        has_dockerenv,
        is_linux,
        |k| std::env::var(k).ok(),
    )
}

/// Spawn the OS default browser non-blockingly for `url` (never called in tests/CI/non-TTY).
pub fn open_browser_detached(url: &str) {
    #[cfg(test)]
    {
        let _ = url;
    }
    #[cfg(not(test))]
    {
        let res = {
            #[cfg(target_os = "macos")]
            {
                std::process::Command::new("open")
                    .arg(url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                std::process::Command::new("cmd")
                    .args(["/C", "start", "", url])
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                std::process::Command::new("xdg-open")
                    .arg(url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            }
        };
        if let Err(err) = res {
            tracing::info!(url = %url, error = %err, "Open dashboard manually in your browser");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // unit tests
mod tests {
    use super::*;
    use axum::extract::{Path as AxumPath, State as AxumState};
    use axum::http::{HeaderMap, HeaderValue, StatusCode};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn parses_defaults_flags_and_subcommands() {
        let cli = Cli::try_parse_from(["ninerouter"]).unwrap();
        assert_eq!(cli.port, 20128);
        assert_eq!(cli.host, "0.0.0.0");
        assert!(cli.command.is_none());

        let cli = Cli::try_parse_from([
            "ninerouter",
            "-p",
            "8080",
            "-H",
            "127.0.0.1",
            "--no-browser",
            "--skip-update",
            "--log-json",
        ])
        .unwrap();
        assert_eq!(cli.port, 8080);
        assert_eq!(cli.host, "127.0.0.1");
        assert!(cli.no_browser);
        assert!(cli.skip_update);
        assert!(cli.log_json);

        let cli_short = Cli::try_parse_from(["ninerouter", "-n", "-l", "-t"]).unwrap();
        assert!(cli_short.no_browser);
        assert!(cli_short.log);
        assert!(cli_short.tray);

        let show = Cli::try_parse_from(["ninerouter", "show", "--json", "claude"]).unwrap();
        assert!(matches!(
            show.command,
            Some(Command::Show { json: true, .. })
        ));

        let show_flags = Cli::try_parse_from([
            "ninerouter",
            "show",
            "--tools",
            "claude,codex",
            "--tools",
            "all",
        ])
        .unwrap();
        match show_flags.command {
            Some(Command::Show {
                tools_flag, json, ..
            }) => {
                assert!(!json);
                assert_eq!(tools_flag, vec!["claude", "codex", "all"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let conn =
            Cli::try_parse_from(["ninerouter", "connect", "http://127.0.0.1:20128/v1"]).unwrap();
        assert!(matches!(conn.command, Some(Command::Connect { .. })));

        let conn_full = Cli::try_parse_from([
            "ninerouter",
            "connect",
            "--url",
            "http://10.0.0.5:20128",
            "--tools",
            "claude,droid",
            "--tools",
            "omp",
            "--password",
            "secret-pw",
            "--save",
            "--key-name",
            "laptop-cli",
            "--model",
            "cc/claude-sonnet-4-6",
            "--fable",
            "cc/fable",
            "--opus",
            "cc/opus",
            "--sonnet",
            "cc/sonnet",
            "--haiku",
            "cc/haiku",
            "--print-env",
            "--json",
        ])
        .unwrap();
        match conn_full.command {
            Some(Command::Connect {
                url_flag,
                tools,
                password,
                save,
                key_name,
                model,
                fable,
                opus,
                sonnet,
                haiku,
                print_env,
                reset,
                json,
                ..
            }) => {
                assert_eq!(url_flag.as_deref(), Some("http://10.0.0.5:20128"));
                assert_eq!(tools, vec!["claude", "droid", "omp"]);
                assert_eq!(password.as_deref(), Some("secret-pw"));
                assert!(save);
                assert_eq!(key_name.as_deref(), Some("laptop-cli"));
                assert_eq!(model.as_deref(), Some("cc/claude-sonnet-4-6"));
                assert_eq!(fable.as_deref(), Some("cc/fable"));
                assert_eq!(opus.as_deref(), Some("cc/opus"));
                assert_eq!(sonnet.as_deref(), Some("cc/sonnet"));
                assert_eq!(haiku.as_deref(), Some("cc/haiku"));
                assert!(print_env);
                assert!(!reset);
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let conn_reset = Cli::try_parse_from(["ninerouter", "connect", "--reset", "all"]).unwrap();
        match conn_reset.command {
            Some(Command::Connect {
                reset, positionals, ..
            }) => {
                assert!(reset);
                assert_eq!(positionals, vec!["all"]);
                let (url, raw_tools) = resolve_connect_url_and_tools(None, &positionals, &[]);
                assert_eq!(url, DEFAULT_CONNECT_URL);
                assert_eq!(raw_tools, vec!["all"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let vid =
            Cli::try_parse_from(["ninerouter", "xai", "video", "a sunset over ocean"]).unwrap();
        assert!(matches!(
            vid.command,
            Some(Command::Xai {
                action: XaiCommand::Video { .. }
            })
        ));

        let vid_full = Cli::try_parse_from([
            "ninerouter",
            "xai",
            "video",
            "--prompt",
            "neon city rain",
            "--model",
            "xai/grok-imagine-video",
            "-o",
            "out.mp4",
            "--duration",
            "8",
            "--aspect-ratio",
            "16:9",
            "--resolution",
            "1080p",
            "--image",
            "https://example.com/frame.png",
            "--timeout",
            "120",
            "--poll-interval-ms",
            "250",
            "--host",
            "127.0.0.1",
            "--port",
            "20999",
            "--api-key",
            "sk_test_video",
            "--json",
        ])
        .unwrap();
        match vid_full.command {
            Some(Command::Xai {
                action:
                    XaiCommand::Video {
                        prompt_flag,
                        output,
                        model,
                        duration,
                        aspect_ratio,
                        resolution,
                        image,
                        timeout,
                        poll_interval_ms,
                        host,
                        port,
                        api_key,
                        json,
                        ..
                    },
            }) => {
                assert_eq!(prompt_flag.as_deref(), Some("neon city rain"));
                assert_eq!(output, PathBuf::from("out.mp4"));
                assert_eq!(model, "xai/grok-imagine-video");
                assert_eq!(duration, Some(8));
                assert_eq!(aspect_ratio.as_deref(), Some("16:9"));
                assert_eq!(resolution.as_deref(), Some("1080p"));
                assert_eq!(image.as_deref(), Some("https://example.com/frame.png"));
                assert_eq!(timeout, 120);
                assert_eq!(poll_interval_ms, 250);
                assert_eq!(host, "127.0.0.1");
                assert_eq!(port, 20999);
                assert_eq!(api_key.as_deref(), Some("sk_test_video"));
                assert!(json);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn launcher_guards_browser_and_pid_safety() {
        // Browser auto-open guards
        assert!(!should_open_browser_with_env(
            true,
            false,
            true,
            false,
            false,
            |_| None
        ));
        assert!(!should_open_browser_with_env(
            false,
            true,
            true,
            false,
            false,
            |_| None
        ));
        assert!(!should_open_browser_with_env(
            false,
            false,
            false,
            false,
            false,
            |_| None
        ));
        assert!(!should_open_browser_with_env(
            false,
            false,
            true,
            true,
            false,
            |_| None
        ));
        assert!(!should_open_browser_with_env(
            false,
            false,
            true,
            false,
            true,
            |_| None
        ));
        assert!(!should_open_browser_with_env(
            false,
            false,
            true,
            false,
            false,
            |k| { (k == "CI").then(|| "true".to_string()) }
        ));
        assert!(!should_open_browser_with_env(
            false,
            false,
            true,
            false,
            false,
            |k| { (k == "NINE_ROUTER_NO_BROWSER").then(|| "1".to_string()) }
        ));
        assert!(should_open_browser_with_env(
            false,
            false,
            true,
            false,
            false,
            |_| None
        ));
        assert!(should_open_browser_with_env(
            false,
            false,
            true,
            false,
            true,
            |k| { (k == "DISPLAY").then(|| ":0".to_string()) }
        ));

        // PID record roundtrip, exe allowlist, port match & PID-reuse guards
        assert!(is_allowed_launcher_exe("ninerouter"));
        assert!(is_allowed_launcher_exe("ninerouter.exe"));
        assert!(is_allowed_launcher_exe("9router.rs"));
        assert!(!is_allowed_launcher_exe("cargo.exe"));
        assert!(!is_allowed_launcher_exe("ninerouter-abcdef1234.exe"));
        assert!(!is_allowed_launcher_exe("bash"));

        let rec = PidRecord {
            cli_pid: 4242,
            server_pid: Some(4242),
            port: 20128,
            exe: "ninerouter.exe".to_string(),
        };
        // Different port -> never signaled
        let killed = stop_recorded_instance_with(
            &rec,
            20129,
            9999,
            |_| true,
            |_| Some("ninerouter.exe".to_string()),
            |_, _| true,
        );
        assert!(killed.is_empty());

        // Reused PID running unrelated binary -> never signaled
        let killed = stop_recorded_instance_with(
            &rec,
            20128,
            9999,
            |_| true,
            |_| Some("notepad.exe".to_string()),
            |_, _| true,
        );
        assert!(killed.is_empty());

        // Self PID -> never signaled
        let killed = stop_recorded_instance_with(
            &rec,
            20128,
            4242,
            |_| true,
            |_| Some("ninerouter.exe".to_string()),
            |_, _| true,
        );
        assert!(killed.is_empty());

        // Same port + live + matching allowed binary -> cleanly signaled
        let mut signaled_args = Vec::new();
        let killed = stop_recorded_instance_with(
            &rec,
            20128,
            9999,
            |p| p == 4242,
            |_| Some("ninerouter.exe".to_string()),
            |p, force| {
                signaled_args.push((p, force));
                true
            },
        );
        assert_eq!(killed, vec![4242]);
        assert_eq!(signaled_args, vec![(4242, false)]);

        // Owner-checked PID file write & remove
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("launcher.pid");
        let written = write_pid_record(&pid_file, 20128).unwrap();
        assert_eq!(read_pid_record(&pid_file), Some(written.clone()));
        remove_pid_record_if_owner(&pid_file, written.cli_pid + 1);
        assert!(pid_file.exists());
        remove_pid_record_if_owner(&pid_file, written.cli_pid);
        assert!(!pid_file.exists());
    }

    #[tokio::test]
    async fn xai_video_submits_polls_and_downloads_mp4_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let img_path = dir.path().join("seed.png");
        std::fs::write(&img_path, b"\x89PNG\r\n\x1a\nfake-png").unwrap();
        let output_mp4 = dir.path().join("out").join("result.mp4");
        let fake_mp4 = b"\x00\x00\x00\x18ftypmp42mock-video-bytes".to_vec();

        let poll_hits = Arc::new(AtomicUsize::new(0));
        let received_body = Arc::new(std::sync::Mutex::new(Value::Null));
        let received_conn_hdr = Arc::new(std::sync::Mutex::new(Option::<String>::None));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let download_url = format!("{base_url}/files/vid-42.mp4");

        #[derive(Clone)]
        struct MockVideoState {
            poll_hits: Arc<AtomicUsize>,
            received_body: Arc<std::sync::Mutex<Value>>,
            received_conn_hdr: Arc<std::sync::Mutex<Option<String>>>,
            download_url: String,
            fake_mp4: Vec<u8>,
        }

        let state = MockVideoState {
            poll_hits: Arc::clone(&poll_hits),
            received_body: Arc::clone(&received_body),
            received_conn_hdr: Arc::clone(&received_conn_hdr),
            download_url,
            fake_mp4: fake_mp4.clone(),
        };

        let app = Router::new()
            .route(
                "/v1/videos/generations",
                post(
                    |AxumState(st): AxumState<MockVideoState>, Json(body): Json<Value>| async move {
                        *st.received_body.lock().unwrap() = body;
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            "x-9router-connection-id",
                            HeaderValue::from_static("conn-xai-1"),
                        );
                        (
                            StatusCode::OK,
                            headers,
                            Json(json!({ "request_id": "job-42", "status": "queued" })),
                        )
                    },
                ),
            )
            .route(
                "/v1/videos/{id}",
                get(
                    |AxumState(st): AxumState<MockVideoState>,
                     AxumPath(id): AxumPath<String>,
                     headers: HeaderMap| async move {
                        assert_eq!(id, "job-42");
                        if let Some(cid) =
                            headers.get("x-connection-id").and_then(|v| v.to_str().ok())
                        {
                            *st.received_conn_hdr.lock().unwrap() = Some(cid.to_string());
                        }
                        let n = st.poll_hits.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            Json(json!({ "request_id": id, "status": "queued", "progress": 25 }))
                        } else {
                            Json(json!({
                                "request_id": id,
                                "status": "completed",
                                "progress": 100,
                                "video": { "url": st.download_url }
                            }))
                        }
                    },
                ),
            )
            .route(
                "/files/vid-42.mp4",
                get(|AxumState(st): AxumState<MockVideoState>| async move { st.fake_mp4 }),
            )
            .with_state(state);

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let args = XaiVideoArgs {
            prompt: "a glowing fox in snow".to_string(),
            output: output_mp4.clone(),
            model: DEFAULT_XAI_VIDEO_MODEL.to_string(),
            duration: Some(6),
            aspect_ratio: Some("16:9".to_string()),
            resolution: Some("720p".to_string()),
            image: Some(img_path.to_string_lossy().into_owned()),
            timeout_sec: 10,
            poll_interval_ms: 15,
            base_url,
            api_key: Some("sk_test_video_key_9999".to_string()),
            json: true,
        };

        let result = execute_xai_video(&args).await.unwrap();
        server_task.abort();

        assert!(result.ok);
        assert_eq!(result.request_id, "job-42");
        assert_eq!(result.status, "completed");
        assert_eq!(result.bytes, fake_mp4.len() as u64);
        assert!(poll_hits.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            received_conn_hdr.lock().unwrap().as_deref(),
            Some("conn-xai-1")
        );

        let sent = received_body.lock().unwrap().clone();
        assert_eq!(sent["prompt"], "a glowing fox in snow");
        assert_eq!(sent["duration"], 6);
        assert_eq!(sent["aspect_ratio"], "16:9");
        assert_eq!(sent["resolution"], "720p");
        assert!(sent["image"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));

        assert!(output_mp4.exists());
        assert!(!part_path_for(&output_mp4).exists());
        assert_eq!(std::fs::read(&output_mp4).unwrap(), fake_mp4);
    }

    #[tokio::test]
    async fn remote_connect_login_key_create_model_inheritance_save_and_print_env() {
        let dir = tempfile::tempdir().unwrap();
        let home_env = CliHomeEnv::from_root(dir.path().join("home").as_path());
        let data_dir = dir.path().join("data");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_url = format!("http://{addr}");

        let app = Router::new()
            .route(
                "/api/auth/login",
                post(|Json(body): Json<Value>| async move {
                    if body.get("password").and_then(Value::as_str) == Some("dash-pass") {
                        let mut headers = HeaderMap::new();
                        headers.insert(
                            axum::http::header::SET_COOKIE,
                            HeaderValue::from_static("auth_token=sess_tok_123; HttpOnly; Path=/"),
                        );
                        (StatusCode::OK, headers, Json(json!({ "success": true })))
                    } else {
                        (
                            StatusCode::UNAUTHORIZED,
                            HeaderMap::new(),
                            Json(json!({ "error": "Invalid password" })),
                        )
                    }
                }),
            )
            .route(
                "/api/keys",
                get(|headers: HeaderMap| async move {
                    let ok = headers
                        .get(axum::http::header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|c| c.contains("auth_token=sess_tok_123"));
                    if !ok {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "Unauthorized" })),
                        );
                    }
                    (StatusCode::OK, Json(json!({ "keys": [] })))
                })
                .post(|Json(body): Json<Value>| async move {
                    let name = body
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("cli-test");
                    (
                        StatusCode::CREATED,
                        Json(json!({ "key": "sk_9router_created_7788", "name": name })),
                    )
                }),
            )
            .route(
                "/api/cli-tools/claude-settings",
                get(|| async {
                    Json(json!({
                        "settings": {
                            "env": {
                                "ANTHROPIC_DEFAULT_OPUS_MODEL": "cc/claude-opus-4-6",
                                "ANTHROPIC_DEFAULT_SONNET_MODEL": "cc/claude-sonnet-4-6"
                            }
                        }
                    }))
                }),
            )
            .route(
                "/api/cli-tools/opencode-settings",
                get(|| async {
                    Json(json!({
                        "config": { "model": "9router/oc/deepseek-v3" }
                    }))
                }),
            )
            .route(
                "/v1/models",
                get(|headers: HeaderMap| async move {
                    let ok = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        == Some("Bearer sk_9router_created_7788");
                    if !ok {
                        return (
                            StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "Unauthorized" })),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({
                            "data": [
                                { "id": "cc/claude-opus-4-6" },
                                { "id": "cc/claude-sonnet-4-6" },
                                { "id": "oc/deepseek-v3" }
                            ]
                        })),
                    )
                }),
            );

        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // 1. `--print-env` logs in, saves password, creates key, inherits server Claude tiers,
        //    and prints exports WITHOUT writing local tool config files!
        let print_args = ConnectArgs {
            url_flag: Some(server_url.clone()),
            tools: vec!["claude".to_string(), "omp".to_string()],
            password: Some("dash-pass".to_string()),
            save: true,
            key_name: Some("dev-laptop".to_string()),
            print_env: true,
            ..Default::default()
        };
        let env_out = execute_connect_in(&print_args, &home_env, &data_dir)
            .await
            .unwrap();
        assert_eq!(env_out.mode, "print-env");
        assert_eq!(env_out.key_created, Some(true));
        assert_eq!(
            env_out.env.get("OPENAI_API_KEY").map(String::as_str),
            Some("sk_9router_created_7788")
        );
        assert_eq!(
            env_out
                .env
                .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
                .map(String::as_str),
            Some("cc/claude-opus-4-6")
        );
        assert!(!home_env.home.join(".claude").join("settings.json").exists());
        assert_eq!(
            load_saved_connect_password(&saved_connect_env_path(Some(&data_dir)), &server_url)
                .as_deref(),
            Some("dash-pass")
        );

        // 2. Second run WITHOUT `--password` uses saved `connect.env`, inherits OpenCode shared
        //    model for `droid` and `crush`, and configures `claude`, `droid`, `crush`, `omp`.
        let apply_args = ConnectArgs {
            positionals: vec![server_url.clone()],
            tools: vec!["claude,droid,crush,omp".to_string()],
            haiku: Some("cc/claude-haiku-4-5".to_string()),
            ..Default::default()
        };
        let apply_out = execute_connect_in(&apply_args, &home_env, &data_dir)
            .await
            .unwrap();
        server_task.abort();

        assert_eq!(apply_out.mode, "connect");
        assert_eq!(apply_out.connected.len(), 4);
        assert!(apply_out.failed.is_empty());
        assert!(apply_out.skipped.is_empty());
        // haiku was not in /v1/models so a warning should be recorded
        assert!(apply_out
            .warnings
            .iter()
            .any(|w| w.contains("cc/claude-haiku-4-5")));

        let shown = execute_show_in(&home_env, &[], &["claude,droid,crush,omp".to_string()])
            .await
            .unwrap();
        assert_eq!(shown.len(), 4);
        assert!(shown.iter().all(|r| r.configured));
        assert_eq!(
            shown[0].models.get("opus").map(String::as_str),
            Some("cc/claude-opus-4-6")
        );
        assert_eq!(
            shown[1].models.get("main").map(String::as_str),
            Some("oc/deepseek-v3")
        );
    }
}

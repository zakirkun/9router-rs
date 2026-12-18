//! Host CLI tool configuration readers/writers, profiles, Cowork MCP registry/tools,
//! and Antigravity MITM manager/aliases
//! (reference: `src/app/api/cli-tools/**/route.js`).

pub mod claude;
pub mod codex;
pub mod common;
pub mod cowork;
pub mod grok_build;
pub mod hermes;
pub mod mitm;
pub mod opencode;
pub mod toml_codec;
pub mod tools_misc;

use crate::error::json_response;
use axum::response::Response;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// All 19 CLI tools tracked by `GET /api/cli-tools/all-statuses` and `9router show`.
pub const ALL_CLI_TOOLS: &[&str] = &[
    "claude",
    "codex",
    "opencode",
    "droid",
    "openclaw",
    "hermes",
    "cowork",
    "cline",
    "kilo",
    "deepseek-tui",
    "jcode",
    "grok-build",
    "devin",
    "pi",
    "omp",
    "crush",
    "forge",
    "smelt",
    "codewhale",
];

/// All CLI tools supported by `9router.rs connect` / `9router.rs show` / `--reset`
/// (reference: `cli/src/cli/commands/connectTools.js` + `jcode`).
pub const CONNECT_CLI_TOOLS: &[&str] = &[
    "claude", "codex", "opencode", "droid", "crush", "kilo", "cline", "pi", "omp", "jcode",
];

/// Claude Code tier model CLI flags mapped to their `settings.json` env keys
/// (reference: `CLAUDE_MODELS` in `connectTools.js`).
pub const CLAUDE_TIER_MODELS: &[(&str, &str)] = &[
    ("fable", "ANTHROPIC_DEFAULT_FABLE_MODEL"),
    ("opus", "ANTHROPIC_DEFAULT_OPUS_MODEL"),
    ("sonnet", "ANTHROPIC_DEFAULT_SONNET_MODEL"),
    ("haiku", "ANTHROPIC_DEFAULT_HAIKU_MODEL"),
];

/// Resolved home & XDG config directories for local CLI tool configuration
/// (parameterized so unit tests run hermetically against temporary directories).
#[derive(Debug, Clone)]
pub struct CliHomeEnv {
    pub home: PathBuf,
    pub xdg_config_home: PathBuf,
}

impl CliHomeEnv {
    /// Resolve from the current OS user home and `XDG_CONFIG_HOME`.
    pub fn current() -> Result<Self, String> {
        let home = common::home_dir()?;
        let xdg_config_home = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(Self {
            home,
            xdg_config_home,
        })
    }

    /// Construct an isolated environment rooted at `root` (for hermetic tests).
    pub fn from_root(root: &Path) -> Self {
        Self {
            home: root.to_path_buf(),
            xdg_config_home: root.join(".config"),
        }
    }
}

/// Tier model overrides for Claude Code (`--fable`, `--opus`, `--sonnet`, `--haiku`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeTierModels {
    pub fable: Option<String>,
    pub opus: Option<String>,
    pub sonnet: Option<String>,
    pub haiku: Option<String>,
}

impl ClaudeTierModels {
    pub fn get(&self, flag: &str) -> Option<&str> {
        match flag {
            "fable" => self.fable.as_deref(),
            "opus" => self.opus.as_deref(),
            "sonnet" => self.sonnet.as_deref(),
            "haiku" => self.haiku.as_deref(),
            _ => None,
        }
        .filter(|s| !s.is_empty())
    }

    pub fn set(&mut self, flag: &str, value: Option<String>) {
        let cleaned = value.filter(|s| !s.is_empty());
        match flag {
            "fable" => self.fable = cleaned,
            "opus" => self.opus = cleaned,
            "sonnet" => self.sonnet = cleaned,
            "haiku" => self.haiku = cleaned,
            _ => {}
        }
    }
}

/// Parameters passed to a CLI tool's `apply` handler during `9router.rs connect`.
#[derive(Debug, Clone, Default)]
pub struct ConnectToolContext {
    /// Target 9Router base URL (origin without `/v1`, or with `/v1` which is normalized per tool).
    pub base_url: String,
    /// API key written into the tool's config file.
    pub api_key: String,
    /// Model id for non-Claude tools that require a model.
    pub model: Option<String>,
    /// Claude Code tier model overrides.
    pub claude_models: ClaudeTierModels,
}

/// Normalized, API-key-safe inspection output for `9router.rs show`
/// (reference: `cli/src/cli/commands/show.js`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ToolShowRecord {
    pub id: String,
    pub tool: String,
    pub name: String,
    pub files: Vec<String>,
    pub config_path: String,
    pub configured: bool,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub models: IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Mask an API key for display so raw secrets are never printed
/// (reference: `maskKey` in `connect.js`, safe for arbitrary Unicode).
pub fn mask_cli_api_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 12 {
        return "****".to_string();
    }
    let head: String = chars.iter().take(6).collect();
    let tail: String = chars.iter().skip(chars.len().saturating_sub(4)).collect();
    format!("{head}...{tail}")
}

/// Canonicalize a connect tool name or alias (`claude-code` -> `claude`, `factory` -> `droid`, etc.).
pub fn canonical_connect_tool_id(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-code" | "claudecode" => Some("claude"),
        "codex" => Some("codex"),
        "opencode" => Some("opencode"),
        "droid" | "factory" => Some("droid"),
        "crush" => Some("crush"),
        "kilo" | "kilocode" => Some("kilo"),
        "cline" => Some("cline"),
        "pi" | "pi-coding-agent" => Some("pi"),
        "omp" | "oh-my-pi" => Some("omp"),
        "jcode" => Some("jcode"),
        _ => None,
    }
}

/// Return true if `raw` is a known connect tool name, alias, or `"all"`.
pub fn is_known_connect_tool_token(raw: &str) -> bool {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    lower.split(',').all(|part| {
        let p = part.trim();
        !p.is_empty() && (p == "all" || canonical_connect_tool_id(p).is_some())
    })
}

/// Expand comma-separated / repeated tool arguments (supporting aliases and `all`)
/// into deduplicated canonical IDs in deterministic order.
pub fn resolve_connect_tools(list: &[String]) -> Result<Vec<&'static str>, String> {
    let mut ids: HashSet<&'static str> = HashSet::new();
    for raw in list {
        for part in raw.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            if token.eq_ignore_ascii_case("all") {
                for &id in CONNECT_CLI_TOOLS {
                    ids.insert(id);
                }
                continue;
            }
            let Some(canonical) = canonical_connect_tool_id(token) else {
                return Err(format!(
                    "Unknown tool \"{token}\". Supported: {}, all",
                    CONNECT_CLI_TOOLS.join(", ")
                ));
            };
            ids.insert(canonical);
        }
    }
    Ok(CONNECT_CLI_TOOLS
        .iter()
        .copied()
        .filter(|id| ids.contains(id))
        .collect())
}

/// Human-friendly display name for a CLI tool (mirrors `connectTools.js`).
pub fn tool_display_name(tool: &str) -> &'static str {
    match tool {
        "claude" => "Claude Code",
        "codex" => "OpenAI Codex CLI",
        "opencode" => "OpenCode",
        "droid" => "Factory Droid",
        "crush" => "Crush",
        "kilo" => "Kilo Code CLI",
        "cline" => "Cline CLI",
        "pi" => "Pi",
        "omp" => "Oh My Pi",
        "jcode" => "jcode",
        _ => "Unknown Tool",
    }
}

/// Whether a non-Claude tool requires a model ID when configuring (`omp` discovers models itself).
pub fn tool_needs_model(tool: &str) -> bool {
    !matches!(tool, "claude" | "omp")
}

/// Server `/api/cli-tools/<route>` endpoint for inheriting the server's configured model.
pub fn server_settings_route_for_tool(tool: &str) -> Option<&'static str> {
    match tool {
        "claude" => Some("claude-settings"),
        "codex" => Some("codex-settings"),
        "opencode" => Some("opencode-settings"),
        "droid" => Some("droid-settings"),
        "crush" => Some("crush-settings"),
        "cline" => Some("cline-settings"),
        "pi" => Some("pi-settings"),
        "jcode" => Some("jcode-settings"),
        _ => None,
    }
}

/// Extract Claude Code tier models from a server's `GET /api/cli-tools/claude-settings` payload.
pub fn extract_server_claude_models(data: &Value) -> ClaudeTierModels {
    let mut out = ClaudeTierModels::default();
    let Some(env) = data
        .get("settings")
        .and_then(|s| s.get("env"))
        .and_then(Value::as_object)
    else {
        return out;
    };
    for &(flag, env_key) in CLAUDE_TIER_MODELS {
        if let Some(m) = env
            .get(env_key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            out.set(flag, Some(m.to_string()));
        }
    }
    out
}

/// Extract the configured 9Router model from a server's `GET /api/cli-tools/<route>` payload
/// (reference: `serverModel(data)` in `connectTools.js`).
pub fn extract_server_model_for_tool(tool: &str, data: &Value) -> Option<String> {
    match tool {
        "codex" => {
            let raw = data.get("config").and_then(Value::as_str)?;
            let parsed = toml_codec::parse_toml(raw).ok()?;
            if parsed.get("model_provider").and_then(Value::as_str) == Some("9router") {
                parsed
                    .get("model")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        }
        "opencode" => data
            .get("config")
            .and_then(|c| c.get("model"))
            .and_then(Value::as_str)
            .and_then(|m| m.strip_prefix("9router/"))
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "droid" => data
            .get("settings")
            .and_then(|s| s.get("customModels"))
            .and_then(Value::as_array)?
            .iter()
            .find(|m| {
                m.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("custom:9Router"))
            })
            .and_then(|m| m.get("model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "crush" => data
            .get("config")
            .and_then(|c| c.get("providers"))
            .and_then(|p| p.get("9router"))
            .and_then(|r| r.get("models"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        "cline" => {
            let st = data.get("settings")?;
            if st.get("actModeApiProvider").and_then(Value::as_str) == Some("openai") {
                st.get("openAiModelId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            } else {
                None
            }
        }
        "pi" => {
            let first = data
                .get("config")
                .and_then(|c| c.get("providers"))
                .and_then(|p| p.get("9router"))
                .and_then(|r| r.get("models"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())?;
            let id = match first {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("id").and_then(Value::as_str),
                _ => None,
            };
            id.filter(|s| !s.is_empty()).map(str::to_string)
        }
        "jcode" => data
            .get("config")
            .and_then(|c| c.get("providers"))
            .and_then(|p| p.get("9router"))
            .and_then(|r| r.get("default_model"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        _ => None,
    }
}

/// Compute the one-time backup path (`<file>.bak-9router`).
pub fn backup_path_for(file: &Path) -> PathBuf {
    let mut os = file.as_os_str().to_os_string();
    os.push(".bak-9router");
    PathBuf::from(os)
}

fn set_secret_file_mode(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

/// String-aware JSONC trailing-comma stripper (preserves values like `"a,}"` inside strings;
/// reference: `stripTrailingCommas` in `connectTools.js`).
pub fn strip_jsonc_trailing_commas_safe(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    while let Some(&ch) = chars.get(i) {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            let mut look = i + 1;
            while let Some(&ws) = chars.get(look) {
                if ws.is_whitespace() {
                    look += 1;
                } else {
                    break;
                }
            }
            if matches!(chars.get(look), Some('}') | Some(']')) {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

async fn read_connect_json_object(file: &Path) -> Result<Option<Map<String, Value>>, String> {
    let text = match tokio::fs::read_to_string(file).await {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
    };
    let stripped = strip_jsonc_trailing_commas_safe(&text);
    let parsed: Value = serde_json::from_str(&stripped)
        .map_err(|e| format!("Cannot parse {}: {e}", file.display()))?;
    match parsed {
        Value::Object(map) => Ok(Some(map)),
        _ => Err(format!(
            "Cannot parse {}: expected JSON object",
            file.display()
        )),
    }
}

/// Write a config file with one-time `.bak-9router` backup of pre-existing content
/// and owner-only (`0o600`) permissions on Unix.
async fn write_secret_with_backup(file: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    let backup = backup_path_for(file);
    if common::path_exists(file).await && !common::path_exists(&backup).await {
        tokio::fs::copy(file, &backup)
            .await
            .map_err(|e| format!("Failed to create backup {}: {e}", backup.display()))?;
        set_secret_file_mode(&backup);
    }
    tokio::fs::write(file, content)
        .await
        .map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
    set_secret_file_mode(file);
    Ok(())
}

/// Rewrite an existing config file during reset (no backup, enforces `0o600` on Unix).
async fn rewrite_secret_file(file: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    tokio::fs::write(file, content)
        .await
        .map_err(|e| format!("Failed to write {}: {e}", file.display()))?;
    set_secret_file_mode(file);
    Ok(())
}

async fn write_json_with_backup(file: &Path, map: &Map<String, Value>) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(&Value::Object(map.clone())).map_err(|e| e.to_string())?;
    write_secret_with_backup(file, &text).await
}

async fn rewrite_json_file(file: &Path, map: &Map<String, Value>) -> Result<(), String> {
    let text =
        serde_json::to_string_pretty(&Value::Object(map.clone())).map_err(|e| e.to_string())?;
    rewrite_secret_file(file, &text).await
}

/// Restore `<file>.bak-9router` onto `<file>` and remove the backup if present.
async fn restore_backup_if_present(file: &Path) -> Result<bool, String> {
    let backup = backup_path_for(file);
    if !common::path_exists(&backup).await {
        return Ok(false);
    }
    if let Some(parent) = file.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("Failed to create {}: {e}", parent.display()))?;
    }
    tokio::fs::copy(&backup, file)
        .await
        .map_err(|e| format!("Failed to restore backup {}: {e}", backup.display()))?;
    set_secret_file_mode(file);
    tokio::fs::remove_file(&backup)
        .await
        .map_err(|e| format!("Failed to clean up backup {}: {e}", backup.display()))?;
    Ok(true)
}

fn normalized_v1(base_url: &str) -> String {
    common::ensure_v1(base_url.trim().trim_end_matches('/'))
}

fn normalized_origin_no_v1(base_url: &str) -> String {
    common::strip_v1(base_url.trim().trim_end_matches('/'))
}

fn strip_bearer_prefix(auth: &str) -> &str {
    let trimmed = auth.trim();
    if trimmed.len() >= 6
        && trimmed
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("bearer"))
    {
        let rest = trimmed.get(6..).unwrap_or_default();
        if rest.starts_with(char::is_whitespace) {
            return rest.trim_start();
        }
    }
    trimmed
}

async fn resolve_pi_path_in(env: &CliHomeEnv) -> PathBuf {
    let agent = env.home.join(".pi").join("agent").join("models.json");
    let root = env.home.join(".pi").join("models.json");
    if !common::path_exists(&agent).await && common::path_exists(&root).await {
        root
    } else {
        agent
    }
}

/// Return config file path(s) for a connect tool inside `env`.
pub async fn connect_tool_paths_in(env: &CliHomeEnv, tool: &str) -> Vec<PathBuf> {
    match tool {
        "claude" => vec![env.home.join(".claude").join("settings.json")],
        "codex" => vec![env.home.join(".codex").join("config.toml")],
        "opencode" => vec![env
            .home
            .join(".config")
            .join("opencode")
            .join("opencode.json")],
        "droid" => vec![env.home.join(".factory").join("settings.json")],
        "crush" => vec![env.xdg_config_home.join("crush").join("crush.json")],
        "kilo" => vec![env
            .home
            .join(".local")
            .join("share")
            .join("kilo")
            .join("auth.json")],
        "cline" => vec![
            env.home
                .join(".cline")
                .join("data")
                .join("globalState.json"),
            env.home.join(".cline").join("data").join("secrets.json"),
        ],
        "pi" => vec![resolve_pi_path_in(env).await],
        "omp" => vec![env.home.join(".omp").join("agent").join("models.yml")],
        "jcode" => vec![
            env.home.join(".jcode").join("config.toml"),
            env.xdg_config_home
                .join("jcode")
                .join("provider-9router.env"),
        ],
        _ => Vec::new(),
    }
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 {
        if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            return serde_json::from_str::<String>(trimmed).unwrap_or_else(|_| inner.to_string());
        }
        if let Some(inner) = trimmed
            .strip_prefix('\'')
            .and_then(|s| s.strip_suffix('\''))
        {
            return inner.replace("''", "'");
        }
    }
    trimmed.to_string()
}

fn format_yaml_scalar(val: &str) -> String {
    let needs_quote = val.is_empty()
        || val.starts_with(char::is_whitespace)
        || val.ends_with(char::is_whitespace)
        || val.contains('\n')
        || val.contains('\r')
        || val.contains('#')
        || val.contains('"')
        || val.contains('\'')
        || val.contains(": ");
    if needs_quote {
        serde_json::to_string(val).unwrap_or_else(|_| format!("\"{val}\""))
    } else {
        val.to_string()
    }
}

#[derive(Default)]
struct OmpParsed {
    found: bool,
    base_url: Option<String>,
    api_key: Option<String>,
    discovery_type: Option<String>,
}

fn parse_omp_9router_block(content: &str) -> OmpParsed {
    let mut out = OmpParsed::default();
    let mut block_indent: Option<usize> = None;
    let mut discovery_indent: Option<usize> = None;

    for raw_line in content.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = line
            .len()
            .saturating_sub(line.trim_start_matches([' ', '\t']).len());

        if let Some(r_indent) = block_indent {
            if indent <= r_indent {
                break;
            }
            if let Some(d_indent) = discovery_indent {
                if indent <= d_indent {
                    discovery_indent = None;
                } else if let Some(rest) = trimmed.strip_prefix("type:") {
                    let v = unquote_yaml_scalar(rest);
                    if !v.is_empty() {
                        out.discovery_type = Some(v);
                    }
                    continue;
                }
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                let key = k.trim().trim_matches(['"', '\'']);
                let val = unquote_yaml_scalar(v);
                match key {
                    "baseUrl" if !val.is_empty() => out.base_url = Some(val),
                    "apiKey" if !val.is_empty() => out.api_key = Some(val),
                    "discovery" => discovery_indent = Some(indent),
                    _ => {}
                }
            }
            continue;
        }

        let clean_key = trimmed.trim_end_matches(':').trim_matches(['"', '\'']);
        if trimmed.ends_with(':') && clean_key == "9router" {
            block_indent = Some(indent);
            out.found = true;
        }
    }
    out
}

fn read_simple_env_map(content: &str) -> IndexMap<String, String> {
    let mut map = IndexMap::new();
    for raw_line in content.split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((raw_k, raw_v)) = trimmed.split_once('=') {
            let key = raw_k.trim();
            if key.is_empty() {
                continue;
            }
            let val_trimmed = raw_v.trim();
            let val = if let Some(inner) = val_trimmed
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
            {
                serde_json::from_str::<String>(val_trimmed).unwrap_or_else(|_| inner.to_string())
            } else if let Some(inner) = val_trimmed
                .strip_prefix('\'')
                .and_then(|s| s.strip_suffix('\''))
            {
                inner.to_string()
            } else {
                val_trimmed.to_string()
            };
            map.insert(key.to_string(), val);
        }
    }
    map
}

fn format_jcode_env_map(map: &IndexMap<String, String>) -> String {
    let mut out = String::from("# jcode provider environment variables\n");
    for (k, v) in map {
        let quoted = serde_json::to_string(v).unwrap_or_else(|_| format!("\"{v}\""));
        out.push_str(&format!("{k}={quoted}\n"));
    }
    out
}

/// Apply 9Router configuration for any of the 10 supported CLI tools inside `env`
/// (with `.bak-9router` backup and `0o600` Unix permissions).
pub async fn apply_connect_tool_in(
    env: &CliHomeEnv,
    tool: &str,
    ctx: &ConnectToolContext,
) -> Result<Vec<PathBuf>, String> {
    let Some(canonical) = canonical_connect_tool_id(tool) else {
        return Err(format!(
            "Unsupported CLI tool \"{tool}\". Supported: {}",
            CONNECT_CLI_TOOLS.join(", ")
        ));
    };
    let v1_url = normalized_v1(&ctx.base_url);
    let origin_url = normalized_origin_no_v1(&ctx.base_url);
    let model = ctx
        .model
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("default");

    match canonical {
        "claude" => {
            let file = env.home.join(".claude").join("settings.json");
            let mut cur = read_connect_json_object(&file).await?.unwrap_or_default();
            cur.insert("hasCompletedOnboarding".into(), json!(true));
            let mut env_map = cur
                .get("env")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            env_map.insert("ANTHROPIC_BASE_URL".into(), json!(v1_url));
            if !ctx.api_key.is_empty() {
                env_map.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(ctx.api_key));
            }
            for &(flag, env_key) in CLAUDE_TIER_MODELS {
                if let Some(m) = ctx.claude_models.get(flag) {
                    env_map.insert(env_key.to_string(), json!(m));
                } else {
                    env_map.remove(env_key);
                }
            }
            cur.insert("env".into(), Value::Object(env_map));
            write_json_with_backup(&file, &cur).await?;
            Ok(vec![file])
        }
        "codex" => {
            let file = env.home.join(".codex").join("config.toml");
            let mut cfg = match tokio::fs::read_to_string(&file).await {
                Ok(text) => toml_codec::parse_toml(&text)
                    .map_err(|e| format!("Cannot parse {}: {e}", file.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
                Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
            };
            cfg.insert("model".into(), json!(model));
            cfg.insert("model_provider".into(), json!("9router"));
            toml_codec::set_nested_section(
                &mut cfg,
                "model_providers.9router",
                json!({
                    "name": "9Router",
                    "base_url": v1_url,
                    "wire_api": "responses",
                    "http_headers": {
                        "Authorization": format!("Bearer {}", ctx.api_key),
                    },
                }),
            );
            toml_codec::delete_nested_section(&mut cfg, "agents.subagent");
            toml_codec::set_nested_section(&mut cfg, "agents.default_subagent_model", json!(model));
            let serialized = toml_codec::stringify_toml(&cfg);
            write_secret_with_backup(&file, &serialized).await?;
            Ok(vec![file])
        }
        "opencode" => {
            let file = env
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json");
            let mut cfg = read_connect_json_object(&file).await?.unwrap_or_default();
            let providers = cfg
                .entry("provider".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !providers.is_object() {
                *providers = Value::Object(Map::new());
            }
            let mut provider_9r = providers
                .get("9router")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(|| {
                    let mut m = Map::new();
                    m.insert("npm".into(), json!("@ai-sdk/openai-compatible"));
                    m.insert("options".into(), json!({}));
                    m.insert("models".into(), json!({}));
                    m
                });
            let mut options = provider_9r
                .get("options")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            options.insert("baseURL".into(), json!(v1_url));
            options.insert("apiKey".into(), json!(ctx.api_key));
            provider_9r.insert("options".into(), Value::Object(options));

            let mut models_obj = provider_9r
                .get("models")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            models_obj.insert(
                model.to_string(),
                json!({
                    "name": model,
                    "modalities": { "input": ["text", "image"], "output": ["text"] },
                }),
            );
            provider_9r.insert("models".into(), Value::Object(models_obj));

            if let Some(p_obj) = providers.as_object_mut() {
                p_obj.insert("9router".into(), Value::Object(provider_9r));
            }
            cfg.insert("model".into(), json!(format!("9router/{model}")));

            let agent = cfg
                .entry("agent".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !agent.is_object() {
                *agent = Value::Object(Map::new());
            }
            if let Some(agent_obj) = agent.as_object_mut() {
                agent_obj.insert(
                    "explorer".into(),
                    json!({
                        "description": "Fast explorer subagent for codebase exploration",
                        "mode": "subagent",
                        "model": format!("9router/{model}"),
                    }),
                );
            }
            write_json_with_backup(&file, &cfg).await?;
            Ok(vec![file])
        }
        "droid" => {
            let file = env.home.join(".factory").join("settings.json");
            let mut cfg = read_connect_json_object(&file).await?.unwrap_or_default();
            let mut others: Vec<Value> = cfg
                .get("customModels")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|m| {
                    !m.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("custom:9Router"))
                })
                .collect();
            let mut models = Vec::with_capacity(others.len() + 1);
            models.push(json!({
                "model": model,
                "id": "custom:9Router-0",
                "index": 0,
                "baseUrl": v1_url,
                "apiKey": ctx.api_key,
                "displayName": model,
                "maxOutputTokens": 131072,
                "noImageSupport": false,
                "provider": "openai",
            }));
            models.append(&mut others);
            for (i, item) in models.iter_mut().enumerate() {
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("index".into(), json!(i));
                }
            }
            cfg.insert("customModels".into(), Value::Array(models));
            write_json_with_backup(&file, &cfg).await?;
            Ok(vec![file])
        }
        "crush" => {
            let file = env.xdg_config_home.join("crush").join("crush.json");
            let mut cfg = read_connect_json_object(&file).await?.unwrap_or_default();
            let providers = cfg
                .entry("providers".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !providers.is_object() {
                *providers = Value::Object(Map::new());
            }
            if let Some(p_obj) = providers.as_object_mut() {
                p_obj.insert(
                    "9router".into(),
                    json!({
                        "type": "openai-compat",
                        "base_url": v1_url,
                        "api_key": ctx.api_key,
                        "models": [{ "id": model, "name": model, "context_window": 128000 }],
                    }),
                );
            }
            write_json_with_backup(&file, &cfg).await?;
            Ok(vec![file])
        }
        "kilo" => {
            let file = env
                .home
                .join(".local")
                .join("share")
                .join("kilo")
                .join("auth.json");
            let mut auth = read_connect_json_object(&file).await?.unwrap_or_default();
            auth.insert(
                "openai-compatible".into(),
                json!({
                    "type": "api-key",
                    "apiKey": ctx.api_key,
                    "baseUrl": v1_url,
                    "model": model,
                }),
            );
            write_json_with_backup(&file, &auth).await?;
            Ok(vec![file])
        }
        "cline" => {
            let data_dir = env.home.join(".cline").join("data");
            let state_file = data_dir.join("globalState.json");
            let secrets_file = data_dir.join("secrets.json");

            let mut state = read_connect_json_object(&state_file)
                .await?
                .unwrap_or_default();
            state.insert("actModeApiProvider".into(), json!("openai"));
            state.insert("planModeApiProvider".into(), json!("openai"));
            state.insert("openAiBaseUrl".into(), json!(origin_url));
            state.insert("openAiModelId".into(), json!(model));
            state.insert("planModeOpenAiModelId".into(), json!(model));
            write_json_with_backup(&state_file, &state).await?;

            let mut secrets = read_connect_json_object(&secrets_file)
                .await?
                .unwrap_or_default();
            secrets.insert("openAiApiKey".into(), json!(ctx.api_key));
            write_json_with_backup(&secrets_file, &secrets).await?;

            Ok(vec![state_file, secrets_file])
        }
        "pi" => {
            let file = resolve_pi_path_in(env).await;
            let mut cfg = read_connect_json_object(&file).await?.unwrap_or_default();
            let providers = cfg
                .entry("providers".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !providers.is_object() {
                *providers = Value::Object(Map::new());
            }
            let mut provider_9r = providers
                .get("9router")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            provider_9r.insert("baseUrl".into(), json!(v1_url));
            provider_9r.insert("apiKey".into(), json!(ctx.api_key));
            provider_9r.insert("api".into(), json!("openai-completions"));
            provider_9r.insert(
                "models".into(),
                json!([{
                    "id": model,
                    "name": model,
                    "contextWindow": 128000,
                    "maxTokens": 16384,
                }]),
            );
            if let Some(p_obj) = providers.as_object_mut() {
                p_obj.insert("9router".into(), Value::Object(provider_9r));
            }
            write_json_with_backup(&file, &cfg).await?;
            Ok(vec![file])
        }
        "omp" => {
            let file = env.home.join(".omp").join("agent").join("models.yml");
            let existing = match tokio::fs::read_to_string(&file).await {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
            };
            let cleaned = tools_misc::remove_omp_9router_block(&existing);
            let block = format!(
                "  9router:\n    baseUrl: {}\n    apiKey: {}\n    api: openai-completions\n    authHeader: true\n    disableStrictTools: true\n    discovery:\n      type: proxy",
                format_yaml_scalar(&v1_url),
                format_yaml_scalar(&ctx.api_key),
            );
            let next_yml = if cleaned.trim().is_empty() {
                format!("providers:\n{block}\n")
            } else if cleaned.contains("providers:") {
                cleaned.replacen("providers:", &format!("providers:\n{block}"), 1)
            } else {
                format!("{}\n\nproviders:\n{block}\n", cleaned.trim())
            };
            write_secret_with_backup(&file, &next_yml).await?;
            Ok(vec![file])
        }
        "jcode" => {
            let cfg_file = env.home.join(".jcode").join("config.toml");
            let env_file = env
                .xdg_config_home
                .join("jcode")
                .join("provider-9router.env");
            let mut cfg = match tokio::fs::read_to_string(&cfg_file).await {
                Ok(text) => toml_codec::parse_toml(&text)
                    .map_err(|e| format!("Cannot parse {}: {e}", cfg_file.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
                Err(e) => return Err(format!("Cannot read {}: {e}", cfg_file.display())),
            };
            toml_codec::set_nested_section(
                &mut cfg,
                "providers.9router",
                json!({
                    "type": "openai-compatible",
                    "base_url": v1_url,
                    "auth": "bearer",
                    "api_key_env": "JCODE_9ROUTER_API_KEY",
                    "env_file": "provider-9router.env",
                    "default_model": model,
                    "requires_api_key": true,
                }),
            );
            write_secret_with_backup(&cfg_file, &toml_codec::stringify_toml(&cfg)).await?;

            let mut env_map = match tokio::fs::read_to_string(&env_file).await {
                Ok(text) => read_simple_env_map(&text),
                Err(_) => IndexMap::new(),
            };
            env_map.insert("JCODE_9ROUTER_API_KEY".to_string(), ctx.api_key.clone());
            write_secret_with_backup(&env_file, &format_jcode_env_map(&env_map)).await?;
            Ok(vec![cfg_file, env_file])
        }
        other => Err(format!("Unsupported CLI tool \"{other}\"")),
    }
}

/// Inspect a connect tool's local config inside `env`, masking any API key.
pub async fn inspect_connect_tool_in(env: &CliHomeEnv, tool: &str) -> ToolShowRecord {
    let canonical = canonical_connect_tool_id(tool).unwrap_or(tool);
    let paths = connect_tool_paths_in(env, canonical).await;
    let files: Vec<String> = paths
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let config_path = files.first().cloned().unwrap_or_default();
    let mut record = ToolShowRecord {
        id: canonical.to_string(),
        tool: canonical.to_string(),
        name: tool_display_name(canonical).to_string(),
        files,
        config_path,
        configured: false,
        base_url: None,
        api_key: None,
        models: IndexMap::new(),
        active: None,
        error: None,
    };

    type RawToolInspection = (
        Option<String>,
        Option<String>,
        IndexMap<String, String>,
        Option<bool>,
    );

    let inspect_res: Result<RawToolInspection, String> = match canonical {
        "claude" => {
            async {
                let file = env.home.join(".claude").join("settings.json");
                let Some(cfg) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let env_obj = cfg.get("env").and_then(Value::as_object);
                let base_url = env_obj
                    .and_then(|e| common::non_empty_str(e.get("ANTHROPIC_BASE_URL")))
                    .map(str::to_string);
                let api_key = env_obj
                    .and_then(|e| common::non_empty_str(e.get("ANTHROPIC_AUTH_TOKEN")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(e) = env_obj {
                    if let Some(m) = common::non_empty_str(e.get("ANTHROPIC_MODEL")) {
                        models.insert("main".to_string(), m.to_string());
                    }
                    for &(flag, env_key) in CLAUDE_TIER_MODELS {
                        if let Some(m) = common::non_empty_str(e.get(env_key)) {
                            models.insert(flag.to_string(), m.to_string());
                        }
                    }
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        "codex" => {
            async {
                let file = env.home.join(".codex").join("config.toml");
                let text = match tokio::fs::read_to_string(&file).await {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Ok((None, None, IndexMap::new(), None));
                    }
                    Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
                };
                let cfg = toml_codec::parse_toml(&text)
                    .map_err(|e| format!("Cannot parse {}: {e}", file.display()))?;
                let p = cfg
                    .get("model_providers")
                    .and_then(|mp| mp.get("9router"))
                    .and_then(Value::as_object);
                let base_url = p
                    .and_then(|o| common::non_empty_str(o.get("base_url")))
                    .map(str::to_string);
                let api_key = p
                    .and_then(|o| o.get("http_headers"))
                    .and_then(|h| common::non_empty_str(h.get("Authorization")))
                    .map(strip_bearer_prefix)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(m) = common::non_empty_str(cfg.get("model")) {
                    models.insert("main".to_string(), m.to_string());
                }
                if let Some(m) = cfg
                    .get("agents")
                    .and_then(|a| common::non_empty_str(a.get("default_subagent_model")))
                {
                    models.insert("subagent".to_string(), m.to_string());
                }
                let active =
                    Some(cfg.get("model_provider").and_then(Value::as_str) == Some("9router"));
                Ok((base_url, api_key, models, active))
            }
            .await
        }
        "opencode" => {
            async {
                let file = env
                    .home
                    .join(".config")
                    .join("opencode")
                    .join("opencode.json");
                let Some(cfg) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let p = cfg
                    .get("provider")
                    .and_then(|pr| pr.get("9router"))
                    .and_then(Value::as_object);
                let base_url = p
                    .and_then(|o| o.get("options"))
                    .and_then(|opts| common::non_empty_str(opts.get("baseURL")))
                    .map(str::to_string);
                let api_key = p
                    .and_then(|o| o.get("options"))
                    .and_then(|opts| common::non_empty_str(opts.get("apiKey")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(m) = common::non_empty_str(cfg.get("model")) {
                    models.insert("main".to_string(), m.to_string());
                }
                if let Some(m) = cfg
                    .get("agent")
                    .and_then(|a| a.get("explorer"))
                    .and_then(|e| common::non_empty_str(e.get("model")))
                {
                    models.insert("explorer".to_string(), m.to_string());
                }
                if let Some(listed) = p.and_then(|o| o.get("models")).and_then(Value::as_object) {
                    if !listed.is_empty() {
                        let names: Vec<&str> = listed.keys().map(String::as_str).collect();
                        models.insert("available".to_string(), names.join(", "));
                    }
                }
                let active = Some(
                    cfg.get("model")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.starts_with("9router/")),
                );
                Ok((base_url, api_key, models, active))
            }
            .await
        }
        "droid" => {
            async {
                let file = env.home.join(".factory").join("settings.json");
                let Some(cfg) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let ours: Vec<&Map<String, Value>> = cfg
                    .get("customModels")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_object)
                            .filter(|m| {
                                m.get("id")
                                    .and_then(Value::as_str)
                                    .is_some_and(|id| id.starts_with("custom:9Router"))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let first = ours.first().copied();
                let base_url = first
                    .and_then(|m| common::non_empty_str(m.get("baseUrl")))
                    .map(str::to_string);
                let api_key = first
                    .and_then(|m| common::non_empty_str(m.get("apiKey")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(f) = first {
                    if let Some(m) = common::non_empty_str(f.get("model")) {
                        models.insert("main".to_string(), m.to_string());
                    }
                    if ours.len() > 1 {
                        let all: Vec<&str> = ours
                            .iter()
                            .filter_map(|m| common::non_empty_str(m.get("model")))
                            .collect();
                        if !all.is_empty() {
                            models.insert("available".to_string(), all.join(", "));
                        }
                    }
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        "crush" => {
            async {
                let file = env.xdg_config_home.join("crush").join("crush.json");
                let Some(cfg) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let p = cfg
                    .get("providers")
                    .and_then(|pr| pr.get("9router"))
                    .and_then(Value::as_object);
                let base_url = p
                    .and_then(|o| common::non_empty_str(o.get("base_url")))
                    .map(str::to_string);
                let api_key = p
                    .and_then(|o| common::non_empty_str(o.get("api_key")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(first_id) = p
                    .and_then(|o| o.get("models"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.iter().find_map(|m| common::non_empty_str(m.get("id"))))
                {
                    models.insert("main".to_string(), first_id.to_string());
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        "kilo" => {
            async {
                let file = env
                    .home
                    .join(".local")
                    .join("share")
                    .join("kilo")
                    .join("auth.json");
                let Some(auth) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let entry = auth
                    .get("openai-compatible")
                    .or_else(|| auth.get("9router"))
                    .and_then(Value::as_object);
                let base_url = entry
                    .and_then(|e| {
                        common::non_empty_str(e.get("baseUrl"))
                            .or_else(|| common::non_empty_str(e.get("baseURL")))
                    })
                    .map(str::to_string);
                let api_key = entry
                    .and_then(|e| common::non_empty_str(e.get("apiKey")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(m) = entry.and_then(|e| common::non_empty_str(e.get("model"))) {
                    models.insert("main".to_string(), m.to_string());
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        "cline" => {
            async {
                let data_dir = env.home.join(".cline").join("data");
                let state = read_connect_json_object(&data_dir.join("globalState.json")).await?;
                let secrets = read_connect_json_object(&data_dir.join("secrets.json")).await?;
                let base_url = state
                    .as_ref()
                    .and_then(|s| common::non_empty_str(s.get("openAiBaseUrl")))
                    .map(str::to_string);
                let api_key = secrets
                    .as_ref()
                    .and_then(|s| common::non_empty_str(s.get("openAiApiKey")))
                    .map(str::to_string);
                let mut models = IndexMap::new();
                if let Some(st) = state.as_ref() {
                    if let Some(m) = common::non_empty_str(st.get("openAiModelId")) {
                        models.insert("act".to_string(), m.to_string());
                    }
                    if let Some(m) = common::non_empty_str(st.get("planModeOpenAiModelId")) {
                        models.insert("plan".to_string(), m.to_string());
                    }
                }
                let active = state.as_ref().map(|st| {
                    st.get("actModeApiProvider").and_then(Value::as_str) == Some("openai")
                });
                Ok((base_url, api_key, models, active))
            }
            .await
        }
        "pi" => {
            async {
                let file = resolve_pi_path_in(env).await;
                let Some(cfg) = read_connect_json_object(&file).await? else {
                    return Ok((None, None, IndexMap::new(), None));
                };
                let p = cfg
                    .get("providers")
                    .and_then(|pr| pr.get("9router"))
                    .and_then(Value::as_object);
                let base_url = p
                    .and_then(|o| common::non_empty_str(o.get("baseUrl")))
                    .map(str::to_string);
                let api_key = p
                    .and_then(|o| common::non_empty_str(o.get("apiKey")))
                    .map(str::to_string);
                let ids: Vec<String> = p
                    .and_then(|o| o.get("models"))
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|m| match m {
                                Value::String(s) if !s.is_empty() => Some(s.clone()),
                                Value::Object(o) => {
                                    common::non_empty_str(o.get("id")).map(str::to_string)
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let mut models = IndexMap::new();
                if let Some(first) = ids.first() {
                    models.insert("main".to_string(), first.clone());
                    if ids.len() > 1 {
                        models.insert("available".to_string(), ids.join(", "));
                    }
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        "omp" => {
            async {
                let file = env.home.join(".omp").join("agent").join("models.yml");
                let text = match tokio::fs::read_to_string(&file).await {
                    Ok(s) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        return Ok((None, None, IndexMap::new(), None));
                    }
                    Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
                };
                let parsed = parse_omp_9router_block(&text);
                let mut models = IndexMap::new();
                if parsed.discovery_type.as_deref() == Some("proxy") {
                    models.insert(
                        "main".to_string(),
                        "(all server models, via discovery)".to_string(),
                    );
                }
                Ok((parsed.base_url, parsed.api_key, models, None))
            }
            .await
        }
        "jcode" => {
            async {
                let cfg_file = env.home.join(".jcode").join("config.toml");
                let env_file = env
                    .xdg_config_home
                    .join("jcode")
                    .join("provider-9router.env");
                let cfg = match tokio::fs::read_to_string(&cfg_file).await {
                    Ok(text) => Some(
                        toml_codec::parse_toml(&text)
                            .map_err(|e| format!("Cannot parse {}: {e}", cfg_file.display()))?,
                    ),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => return Err(format!("Cannot read {}: {e}", cfg_file.display())),
                };
                let p = cfg
                    .as_ref()
                    .and_then(|c| c.get("providers"))
                    .and_then(|pr| pr.get("9router"))
                    .and_then(Value::as_object);
                let base_url = p
                    .and_then(|o| common::non_empty_str(o.get("base_url")))
                    .map(str::to_string);
                let env_map = tokio::fs::read_to_string(&env_file)
                    .await
                    .ok()
                    .map(|t| read_simple_env_map(&t))
                    .unwrap_or_default();
                let api_key = env_map
                    .get("JCODE_9ROUTER_API_KEY")
                    .filter(|s| !s.is_empty())
                    .cloned();
                let mut models = IndexMap::new();
                if let Some(m) = p.and_then(|o| common::non_empty_str(o.get("default_model"))) {
                    models.insert("main".to_string(), m.to_string());
                }
                Ok((base_url, api_key, models, None))
            }
            .await
        }
        other => Err(format!("Unsupported CLI tool: {other}")),
    };

    match inspect_res {
        Ok((base_url, raw_key, models, active)) => {
            record.configured = base_url.is_some() || raw_key.is_some() || !models.is_empty();
            record.base_url = base_url;
            record.api_key = raw_key.map(|k| mask_cli_api_key(&k));
            record.models = models;
            if record.configured {
                record.active = active;
            }
        }
        Err(err) => {
            record.error = Some(err);
        }
    }
    record
}

/// Reset 9Router settings for a CLI tool inside `env`:
/// restores `.bak-9router` backups when present, otherwise cleanly removes 9Router entries.
pub async fn reset_connect_tool_in(env: &CliHomeEnv, tool: &str) -> Result<Vec<PathBuf>, String> {
    let Some(canonical) = canonical_connect_tool_id(tool) else {
        return Err(format!(
            "Unsupported CLI tool \"{tool}\". Supported: {}",
            CONNECT_CLI_TOOLS.join(", ")
        ));
    };

    match canonical {
        "claude" => {
            let file = env.home.join(".claude").join("settings.json");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut cur) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            if let Some(env_obj) = cur.get_mut("env").and_then(Value::as_object_mut) {
                env_obj.remove("ANTHROPIC_BASE_URL");
                env_obj.remove("ANTHROPIC_AUTH_TOKEN");
                for &(_, env_key) in CLAUDE_TIER_MODELS {
                    env_obj.remove(env_key);
                }
                if env_obj.is_empty() {
                    cur.remove("env");
                }
            }
            rewrite_json_file(&file, &cur).await?;
            Ok(vec![file])
        }
        "codex" => {
            let file = env.home.join(".codex").join("config.toml");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let text = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
            };
            let mut cfg = toml_codec::parse_toml(&text)
                .map_err(|e| format!("Cannot parse {}: {e}", file.display()))?;
            if cfg.get("model_provider").and_then(Value::as_str) == Some("9router") {
                cfg.remove("model");
                cfg.remove("model_provider");
            }
            toml_codec::delete_nested_section(&mut cfg, "model_providers.9router");
            toml_codec::delete_nested_section(&mut cfg, "agents.default_subagent_model");
            toml_codec::delete_nested_section(&mut cfg, "agents.subagent");
            for key in ["model_providers", "agents"] {
                if cfg
                    .get(key)
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty)
                {
                    cfg.remove(key);
                }
            }
            rewrite_secret_file(&file, &toml_codec::stringify_toml(&cfg)).await?;
            Ok(vec![file])
        }
        "opencode" => {
            let file = env
                .home
                .join(".config")
                .join("opencode")
                .join("opencode.json");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut cfg) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            if let Some(p_obj) = cfg.get_mut("provider").and_then(Value::as_object_mut) {
                p_obj.remove("9router");
                if p_obj.is_empty() {
                    cfg.remove("provider");
                }
            }
            if cfg
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.starts_with("9router/"))
            {
                cfg.remove("model");
            }
            if cfg
                .get("agent")
                .and_then(|a| a.get("explorer"))
                .and_then(|e| e.get("model"))
                .and_then(Value::as_str)
                .is_some_and(|m| m.starts_with("9router/"))
            {
                if let Some(agent_obj) = cfg.get_mut("agent").and_then(Value::as_object_mut) {
                    agent_obj.remove("explorer");
                    if agent_obj.is_empty() {
                        cfg.remove("agent");
                    }
                }
            }
            rewrite_json_file(&file, &cfg).await?;
            Ok(vec![file])
        }
        "droid" => {
            let file = env.home.join(".factory").join("settings.json");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut cfg) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            let remove_key = if let Some(Value::Array(arr)) = cfg.get_mut("customModels") {
                arr.retain(|m| {
                    !m.get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("custom:9Router"))
                });
                arr.is_empty()
            } else {
                false
            };
            if remove_key {
                cfg.remove("customModels");
            }
            rewrite_json_file(&file, &cfg).await?;
            Ok(vec![file])
        }
        "crush" => {
            let file = env.xdg_config_home.join("crush").join("crush.json");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut cfg) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            let had = cfg
                .get("providers")
                .and_then(|p| p.get("9router"))
                .is_some();
            if !had {
                return Ok(Vec::new());
            }
            if let Some(p_obj) = cfg.get_mut("providers").and_then(Value::as_object_mut) {
                p_obj.remove("9router");
                if p_obj.is_empty() {
                    cfg.remove("providers");
                }
            }
            rewrite_json_file(&file, &cfg).await?;
            Ok(vec![file])
        }
        "kilo" => {
            let file = env
                .home
                .join(".local")
                .join("share")
                .join("kilo")
                .join("auth.json");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut auth) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            auth.remove("openai-compatible");
            auth.remove("9router");
            rewrite_json_file(&file, &auth).await?;
            Ok(vec![file])
        }
        "cline" => {
            let data_dir = env.home.join(".cline").join("data");
            let state_file = data_dir.join("globalState.json");
            let secrets_file = data_dir.join("secrets.json");
            let mut touched = Vec::new();

            if restore_backup_if_present(&state_file).await? {
                touched.push(state_file);
            } else if let Some(mut state) = read_connect_json_object(&state_file).await? {
                if state.get("actModeApiProvider").and_then(Value::as_str) == Some("openai") {
                    state.remove("openAiBaseUrl");
                    state.remove("openAiModelId");
                    state.remove("planModeOpenAiModelId");
                    state.insert("actModeApiProvider".into(), json!("cline"));
                    state.insert("planModeApiProvider".into(), json!("cline"));
                }
                rewrite_json_file(&state_file, &state).await?;
                touched.push(state_file);
            }

            if restore_backup_if_present(&secrets_file).await? {
                touched.push(secrets_file);
            } else if let Some(mut secrets) = read_connect_json_object(&secrets_file).await? {
                secrets.remove("openAiApiKey");
                rewrite_json_file(&secrets_file, &secrets).await?;
                touched.push(secrets_file);
            }

            Ok(touched)
        }
        "pi" => {
            let file = resolve_pi_path_in(env).await;
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let Some(mut cfg) = read_connect_json_object(&file).await? else {
                return Ok(Vec::new());
            };
            let had = cfg
                .get("providers")
                .and_then(|p| p.get("9router"))
                .is_some();
            if !had {
                return Ok(Vec::new());
            }
            if let Some(p_obj) = cfg.get_mut("providers").and_then(Value::as_object_mut) {
                p_obj.remove("9router");
                if p_obj.is_empty() {
                    cfg.remove("providers");
                }
            }
            rewrite_json_file(&file, &cfg).await?;
            Ok(vec![file])
        }
        "omp" => {
            let file = env.home.join(".omp").join("agent").join("models.yml");
            if restore_backup_if_present(&file).await? {
                return Ok(vec![file]);
            }
            let text = match tokio::fs::read_to_string(&file).await {
                Ok(s) => s,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
                Err(e) => return Err(format!("Cannot read {}: {e}", file.display())),
            };
            if !parse_omp_9router_block(&text).found {
                return Ok(Vec::new());
            }
            let cleaned = tools_misc::remove_omp_9router_block(&text);
            let out = if cleaned.trim().is_empty() || cleaned.trim() == "providers:" {
                String::new()
            } else {
                cleaned
            };
            rewrite_secret_file(&file, &out).await?;
            Ok(vec![file])
        }
        "jcode" => {
            let cfg_file = env.home.join(".jcode").join("config.toml");
            let env_file = env
                .xdg_config_home
                .join("jcode")
                .join("provider-9router.env");
            let mut touched = Vec::new();

            if restore_backup_if_present(&cfg_file).await? {
                touched.push(cfg_file);
            } else if let Ok(text) = tokio::fs::read_to_string(&cfg_file).await {
                let mut cfg = toml_codec::parse_toml(&text)
                    .map_err(|e| format!("Cannot parse {}: {e}", cfg_file.display()))?;
                let had = cfg
                    .get("providers")
                    .and_then(|p| p.get("9router"))
                    .is_some();
                if had {
                    toml_codec::delete_nested_section(&mut cfg, "providers.9router");
                    if cfg
                        .get("providers")
                        .and_then(Value::as_object)
                        .is_some_and(Map::is_empty)
                    {
                        cfg.remove("providers");
                    }
                    rewrite_secret_file(&cfg_file, &toml_codec::stringify_toml(&cfg)).await?;
                    touched.push(cfg_file);
                }
            }

            if restore_backup_if_present(&env_file).await? {
                touched.push(env_file);
            } else if let Ok(text) = tokio::fs::read_to_string(&env_file).await {
                let mut env_map = read_simple_env_map(&text);
                if env_map.shift_remove("JCODE_9ROUTER_API_KEY").is_some() {
                    let body = if env_map.is_empty() {
                        String::new()
                    } else {
                        format_jcode_env_map(&env_map)
                    };
                    rewrite_secret_file(&env_file, &body).await?;
                    touched.push(env_file);
                }
            }
            Ok(touched)
        }
        other => Err(format!("Unsupported CLI tool \"{other}\"")),
    }
}

/// Reset 9Router settings for a CLI tool in the current OS user home.
pub async fn reset_cli_tool_config(tool: &str) -> Result<Vec<PathBuf>, String> {
    let env = CliHomeEnv::current()?;
    reset_connect_tool_in(&env, tool).await
}

/// Format [`ToolShowRecord`] rows into an aligned tabular summary displaying
/// tool status, masked API key, base URL, active/tier models, and config file path.
pub fn format_show_table(records: &[ToolShowRecord]) -> String {
    let mut rows: Vec<[String; 6]> = Vec::with_capacity(records.len() + 1);
    rows.push([
        "TOOL".to_string(),
        "STATUS".to_string(),
        "BASE URL".to_string(),
        "API KEY".to_string(),
        "MODELS".to_string(),
        "CONFIG PATH".to_string(),
    ]);

    for r in records {
        let status = if let Some(ref err) = r.error {
            format!("error: {err}")
        } else if !r.configured {
            "not configured".to_string()
        } else if r.active == Some(false) {
            "configured (inactive)".to_string()
        } else {
            "configured".to_string()
        };
        let base_url = r.base_url.as_deref().unwrap_or("-").to_string();
        let api_key = r.api_key.as_deref().unwrap_or("-").to_string();
        let models = if r.models.is_empty() {
            "-".to_string()
        } else {
            r.models
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let path = if r.files.is_empty() {
            "-".to_string()
        } else {
            r.files.join(", ")
        };
        rows.push([r.id.clone(), status, base_url, api_key, models, path]);
    }

    let mut widths = [0usize; 6];
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(idx) {
                let cw = cell.chars().count();
                if cw > *w {
                    *w = cw;
                }
            }
        }
    }

    let mut out = String::new();
    for (row_idx, row) in rows.iter().enumerate() {
        for (col_idx, cell) in row.iter().enumerate() {
            let width = widths.get(col_idx).copied().unwrap_or(0);
            if col_idx > 0 {
                out.push_str("  ");
            }
            if col_idx + 1 == row.len() {
                out.push_str(cell);
            } else {
                out.push_str(&format!("{cell:<width$}"));
            }
        }
        out.push('\n');
        if row_idx == 0 {
            for (col_idx, &width) in widths.iter().enumerate() {
                if col_idx > 0 {
                    out.push_str("  ");
                }
                let sep_len = width.max(1);
                for _ in 0..sep_len {
                    out.push('-');
                }
            }
            out.push('\n');
        }
    }
    out
}

/// Inspect a single CLI tool's local configuration (used by `9router show`).
pub async fn inspect_cli_tool(tool: &str) -> Value {
    if let Some(canonical) = canonical_connect_tool_id(tool) {
        if let Ok(env) = CliHomeEnv::current() {
            let rec = inspect_connect_tool_in(&env, canonical).await;
            return serde_json::to_value(rec).unwrap_or_else(|_| json!({ "tool": canonical }));
        }
    }
    let raw = match tool {
        "claude" => claude::get_status_value().await,
        "codex" => codex::get_status_value().await,
        "opencode" => opencode::opencode_status_value().await,
        "droid" => opencode::droid_status_value().await,
        "openclaw" => opencode::openclaw_status_value().await,
        "hermes" => hermes::get_status_value(None).await.map(|(_, v)| v),
        "cowork" => cowork::get_status_value().await,
        "cline" => tools_misc::cline_status_value().await,
        "kilo" => tools_misc::kilo_status_value().await,
        "deepseek-tui" => tools_misc::deepseek_tui_status_value().await,
        "jcode" => tools_misc::jcode_status_value().await,
        "grok-build" => grok_build::get_status_value().await,
        "devin" => tools_misc::devin_status_value().await,
        "pi" => tools_misc::pi_status_value().await,
        "omp" => tools_misc::omp_status_value().await,
        "crush" => tools_misc::crush_status_value().await,
        "forge" => tools_misc::forge_status_value().await,
        "smelt" => tools_misc::smelt_status_value().await,
        "codewhale" => tools_misc::codewhale_status_value().await,
        other => Err(format!("Unsupported CLI tool: {other}")),
    };
    match raw {
        Ok(mut val) => {
            if let Some(obj) = val.as_object_mut() {
                obj.entry("tool".to_string()).or_insert_with(|| json!(tool));
                let has_9r = obj
                    .get("has9Router")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                obj.entry("configured".to_string())
                    .or_insert_with(|| json!(has_9r));
            }
            val
        }
        Err(err) => json!({
            "tool": tool,
            "installed": false,
            "configured": false,
            "error": err,
        }),
    }
}

/// Apply 9Router endpoint/API-key/model configuration to a local CLI tool
/// (used by `9router connect` across all supported tools with `.bak-9router` backups & `0600` perms).
pub async fn apply_cli_tool_config(
    tool: &str,
    base_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<Value, String> {
    let Some(canonical) = canonical_connect_tool_id(tool) else {
        return Err(format!(
            "Offline CLI connect is not supported for '{tool}'; supported: {}",
            CONNECT_CLI_TOOLS.join(", ")
        ));
    };
    let env = CliHomeEnv::current()?;
    let mut claude_models = ClaudeTierModels::default();
    if canonical == "claude" {
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            claude_models.sonnet = Some(m.to_string());
        }
    }
    let ctx = ConnectToolContext {
        base_url: base_url.to_string(),
        api_key: api_key.unwrap_or_default().to_string(),
        model: model
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| Some("default".to_string())),
        claude_models,
    };
    let files = apply_connect_tool_in(&env, canonical, &ctx).await?;
    let file_strings: Vec<String> = files
        .iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let first = file_strings.first().cloned().unwrap_or_default();
    Ok(json!({
        "success": true,
        "tool": canonical,
        "name": tool_display_name(canonical),
        "files": file_strings,
        "configPath": first,
    }))
}

// ── Explicit per-route handler re-exports (all 27 reference routes) ──────────

pub use claude::{
    delete as claude_settings_delete, get as claude_settings_get, post as claude_settings_post,
};
pub use codex::{
    profiles_delete as codex_profiles_delete, profiles_get as codex_profiles_get,
    profiles_post as codex_profiles_post, settings_delete as codex_settings_delete,
    settings_get as codex_settings_get, settings_post as codex_settings_post,
};
pub use cowork::{
    mcp_registry_get as cowork_mcp_registry, mcp_tools_post as cowork_mcp_tools,
    settings_delete as cowork_settings_delete, settings_get as cowork_settings_get,
    settings_post as cowork_settings_post,
};
pub use grok_build::{
    delete as grok_build_settings_delete, get as grok_build_settings_get,
    post as grok_build_settings_post,
};
pub use hermes::{
    profiles_get as hermes_profiles_get, settings_delete as hermes_settings_delete,
    settings_get as hermes_settings_get, settings_post as hermes_settings_post,
};
pub use mitm::{
    alias_get as antigravity_mitm_alias_get, alias_put as antigravity_mitm_alias_put,
    mitm_delete as antigravity_mitm_delete, mitm_get as antigravity_mitm_get,
    mitm_patch as antigravity_mitm_patch, mitm_post as antigravity_mitm_post,
};
pub use opencode::{
    droid_delete as droid_settings_delete, droid_get as droid_settings_get,
    droid_post as droid_settings_post, openclaw_delete as openclaw_settings_delete,
    openclaw_get as openclaw_settings_get, openclaw_post as openclaw_settings_post,
    opencode_delete as opencode_settings_delete, opencode_get as opencode_settings_get,
    opencode_patch as opencode_settings_patch, opencode_post as opencode_settings_post,
};
pub use tools_misc::{
    cline_delete as cline_settings_delete, cline_get as cline_settings_get,
    cline_post as cline_settings_post, codewhale_delete as codewhale_settings_delete,
    codewhale_get as codewhale_settings_get, codewhale_post as codewhale_settings_post,
    copilot_delete as copilot_settings_delete, copilot_get as copilot_settings_get,
    copilot_post as copilot_settings_post, crush_delete as crush_settings_delete,
    crush_get as crush_settings_get, crush_post as crush_settings_post,
    deepseek_tui_delete as deepseek_tui_settings_delete,
    deepseek_tui_get as deepseek_tui_settings_get, deepseek_tui_post as deepseek_tui_settings_post,
    devin_get as devin_settings_get, forge_delete as forge_settings_delete,
    forge_get as forge_settings_get, forge_post as forge_settings_post,
    jcode_delete as jcode_settings_delete, jcode_get as jcode_settings_get,
    jcode_post as jcode_settings_post, kilo_delete as kilo_settings_delete,
    kilo_get as kilo_settings_get, kilo_post as kilo_settings_post,
    omp_delete as omp_settings_delete, omp_get as omp_settings_get, omp_post as omp_settings_post,
    pi_delete as pi_settings_delete, pi_get as pi_settings_get, pi_post as pi_settings_post,
    smelt_delete as smelt_settings_delete, smelt_get as smelt_settings_get,
    smelt_post as smelt_settings_post,
};

/// `GET /api/cli-tools/all-statuses` — gather all 19 CLI tool statuses in one round-trip
/// (reference: `src/app/api/cli-tools/all-statuses/route.js`, exact key order).
pub async fn all_statuses() -> Response {
    let (
        claude_res,
        codex_res,
        opencode_res,
        droid_res,
        openclaw_res,
        hermes_res,
        cowork_res,
        cline_res,
        kilo_res,
        deepseek_tui_res,
        jcode_res,
        grok_build_res,
        devin_res,
        pi_res,
        omp_res,
        crush_res,
        forge_res,
        smelt_res,
        codewhale_res,
    ) = tokio::join!(
        claude::get_status_value(),
        codex::get_status_value(),
        opencode::opencode_status_value(),
        opencode::droid_status_value(),
        opencode::openclaw_status_value(),
        hermes::get_status_value(None),
        cowork::get_status_value(),
        tools_misc::cline_status_value(),
        tools_misc::kilo_status_value(),
        tools_misc::deepseek_tui_status_value(),
        tools_misc::jcode_status_value(),
        grok_build::get_status_value(),
        tools_misc::devin_status_value(),
        tools_misc::pi_status_value(),
        tools_misc::omp_status_value(),
        tools_misc::crush_status_value(),
        tools_misc::forge_status_value(),
        tools_misc::smelt_status_value(),
        tools_misc::codewhale_status_value(),
    );

    let mut out = Map::new();
    out.insert("claude".into(), claude_res.unwrap_or(Value::Null));
    out.insert("codex".into(), codex_res.unwrap_or(Value::Null));
    out.insert("opencode".into(), opencode_res.unwrap_or(Value::Null));
    out.insert("droid".into(), droid_res.unwrap_or(Value::Null));
    out.insert("openclaw".into(), openclaw_res.unwrap_or(Value::Null));
    out.insert(
        "hermes".into(),
        hermes_res.map(|(_, v)| v).unwrap_or(Value::Null),
    );
    out.insert("cowork".into(), cowork_res.unwrap_or(Value::Null));
    out.insert("cline".into(), cline_res.unwrap_or(Value::Null));
    out.insert("kilo".into(), kilo_res.unwrap_or(Value::Null));
    out.insert(
        "deepseek-tui".into(),
        deepseek_tui_res.unwrap_or(Value::Null),
    );
    out.insert("jcode".into(), jcode_res.unwrap_or(Value::Null));
    out.insert("grok-build".into(), grok_build_res.unwrap_or(Value::Null));
    out.insert("devin".into(), devin_res.unwrap_or(Value::Null));
    out.insert("pi".into(), pi_res.unwrap_or(Value::Null));
    out.insert("omp".into(), omp_res.unwrap_or(Value::Null));
    out.insert("crush".into(), crush_res.unwrap_or(Value::Null));
    out.insert("forge".into(), forge_res.unwrap_or(Value::Null));
    out.insert("smelt".into(), smelt_res.unwrap_or(Value::Null));
    out.insert("codewhale".into(), codewhale_res.unwrap_or(Value::Null));

    json_response(200, &Value::Object(out), &[])
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // unit tests
mod tests {
    use super::*;

    #[test]
    fn resolves_all_connect_tools_and_aliases() {
        let all = resolve_connect_tools(&["all".to_string()]).unwrap();
        assert_eq!(all, CONNECT_CLI_TOOLS);
        assert!(all.contains(&"claude"));
        assert!(all.contains(&"codex"));
        assert!(all.contains(&"opencode"));
        assert!(all.contains(&"droid"));
        assert!(all.contains(&"crush"));
        assert!(all.contains(&"kilo"));
        assert!(all.contains(&"cline"));
        assert!(all.contains(&"pi"));
        assert!(all.contains(&"omp"));
        assert!(all.contains(&"jcode"));

        let aliased = resolve_connect_tools(&[
            "claude-code,factory,kilocode,pi-coding-agent,oh-my-pi".to_string(),
        ])
        .unwrap();
        assert_eq!(aliased, vec!["claude", "droid", "kilo", "pi", "omp"]);

        let err = resolve_connect_tools(&["nonexistent-tool".to_string()]).unwrap_err();
        assert!(err.contains("Unknown tool"));
    }

    #[test]
    fn masks_api_keys_and_strips_jsonc_commas_safely() {
        assert_eq!(mask_cli_api_key("short"), "****");
        assert_eq!(mask_cli_api_key("12345678901"), "****");
        assert_eq!(mask_cli_api_key("sk_9router_secret_9876"), "sk_9ro...9876");
        assert!(!mask_cli_api_key("sk_9router_secret_9876").contains("secret"));

        let jsonc = r#"{ "note": "keep,}", "items": [1, 2,], }"#;
        let stripped = strip_jsonc_trailing_commas_safe(jsonc);
        let val: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(val["note"], "keep,}");
        assert_eq!(val["items"], json!([1, 2]));
    }

    #[tokio::test]
    async fn connect_show_reset_and_backup_restore_across_all_tools() {
        let dir = tempfile::tempdir().unwrap();
        let env = CliHomeEnv::from_root(dir.path());
        let secret_key = "sk_9router_live_secret_4321";
        let masked = mask_cli_api_key(secret_key);
        assert_eq!(masked, "sk_9ro...4321");

        // Pre-seed a Claude settings file and an OMP models.yml to verify `.bak-9router` backup/restore.
        let claude_path = env.home.join(".claude").join("settings.json");
        std::fs::create_dir_all(claude_path.parent().unwrap()).unwrap();
        let original_claude = r#"{"existingSetting": "keep-me", "env": {"CUSTOM_VAR": "1"}}"#;
        std::fs::write(&claude_path, original_claude).unwrap();

        let omp_path = env.home.join(".omp").join("agent").join("models.yml");
        std::fs::create_dir_all(omp_path.parent().unwrap()).unwrap();
        let original_omp = "providers:\n  existing:\n    baseUrl: https://example.com/v1\n";
        std::fs::write(&omp_path, original_omp).unwrap();

        let ctx = ConnectToolContext {
            base_url: "http://127.0.0.1:20128".to_string(),
            api_key: secret_key.to_string(),
            model: Some("cc/claude-sonnet-4-6".to_string()),
            claude_models: ClaudeTierModels {
                fable: Some("cc/claude-fable-1".to_string()),
                opus: Some("cc/claude-opus-4-6".to_string()),
                sonnet: Some("cc/claude-sonnet-4-6".to_string()),
                haiku: Some("cc/claude-haiku-4-5".to_string()),
            },
        };

        let all_tools = resolve_connect_tools(&["all".to_string()]).unwrap();
        let mut records = Vec::new();
        for &tool in &all_tools {
            let written = apply_connect_tool_in(&env, tool, &ctx).await.unwrap();
            assert!(!written.is_empty(), "expected files written for {tool}");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for file in &written {
                    let mode = std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
                    assert_eq!(mode, 0o600, "expected 0600 on {}", file.display());
                }
            }

            let rec = inspect_connect_tool_in(&env, tool).await;
            assert!(
                rec.error.is_none(),
                "inspect error for {tool}: {:?}",
                rec.error
            );
            assert!(rec.configured, "expected {tool} to be configured");
            assert_eq!(rec.api_key.as_deref(), Some(masked.as_str()));
            if tool == "cline" {
                assert_eq!(rec.base_url.as_deref(), Some("http://127.0.0.1:20128"));
            } else {
                assert_eq!(rec.base_url.as_deref(), Some("http://127.0.0.1:20128/v1"));
            }
            if tool == "claude" {
                assert_eq!(
                    rec.models.get("fable").map(String::as_str),
                    Some("cc/claude-fable-1")
                );
                assert_eq!(
                    rec.models.get("opus").map(String::as_str),
                    Some("cc/claude-opus-4-6")
                );
                assert_eq!(
                    rec.models.get("sonnet").map(String::as_str),
                    Some("cc/claude-sonnet-4-6")
                );
                assert_eq!(
                    rec.models.get("haiku").map(String::as_str),
                    Some("cc/claude-haiku-4-5")
                );
            }
            records.push(rec);
        }

        // Verify tabular formatting shows masked key, never raw key, and shows tier models.
        let table = format_show_table(&records);
        assert!(table.contains(&masked));
        assert!(!table.contains(secret_key));
        assert!(table.contains("opus=cc/claude-opus-4-6"));
        assert!(table.contains("sonnet=cc/claude-sonnet-4-6"));
        assert!(table.contains("haiku=cc/claude-haiku-4-5"));

        // Verify one-time `.bak-9router` backups exist for pre-existing files and are not clobbered on 2nd apply.
        let claude_bak = backup_path_for(&claude_path);
        let omp_bak = backup_path_for(&omp_path);
        assert!(claude_bak.exists());
        assert!(omp_bak.exists());
        assert_eq!(
            std::fs::read_to_string(&claude_bak).unwrap(),
            original_claude
        );
        assert_eq!(std::fs::read_to_string(&omp_bak).unwrap(), original_omp);

        let mut ctx2 = ctx.clone();
        ctx2.claude_models.haiku = None;
        apply_connect_tool_in(&env, "claude", &ctx2).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&claude_bak).unwrap(),
            original_claude
        );
        let rec_after_update = inspect_connect_tool_in(&env, "claude").await;
        assert!(rec_after_update.models.get("haiku").is_none());

        // Reset every tool: pre-existing files must restore exact original backup, fresh files must clear 9Router config.
        for &tool in &all_tools {
            let touched = reset_connect_tool_in(&env, tool).await.unwrap();
            assert!(
                !touched.is_empty(),
                "expected reset to touch files for {tool}"
            );
            let after = inspect_connect_tool_in(&env, tool).await;
            assert!(
                !after.configured,
                "expected {tool} to be unconfigured after reset: {after:?}"
            );
        }

        assert!(!claude_bak.exists());
        assert!(!omp_bak.exists());
        assert_eq!(
            std::fs::read_to_string(&claude_path).unwrap(),
            original_claude
        );
        assert_eq!(std::fs::read_to_string(&omp_path).unwrap(), original_omp);
    }

    #[test]
    fn extracts_server_models_for_connect_tools() {
        let claude_models = extract_server_claude_models(&json!({
            "settings": {
                "env": {
                    "ANTHROPIC_DEFAULT_OPUS_MODEL": "cc/opus",
                    "ANTHROPIC_DEFAULT_SONNET_MODEL": "cc/sonnet",
                    "ANTHROPIC_DEFAULT_HAIKU_MODEL": "cc/haiku",
                    "ANTHROPIC_DEFAULT_FABLE_MODEL": "cc/fable",
                }
            }
        }));
        assert_eq!(claude_models.get("opus"), Some("cc/opus"));
        assert_eq!(claude_models.get("sonnet"), Some("cc/sonnet"));
        assert_eq!(claude_models.get("haiku"), Some("cc/haiku"));
        assert_eq!(claude_models.get("fable"), Some("cc/fable"));

        assert_eq!(
            extract_server_model_for_tool(
                "codex",
                &json!({ "config": "model_provider = \"9router\"\nmodel = \"cx/gpt-5.3\"\n" })
            )
            .as_deref(),
            Some("cx/gpt-5.3")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "opencode",
                &json!({ "config": { "model": "9router/oc/deepseek" } })
            )
            .as_deref(),
            Some("oc/deepseek")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "droid",
                &json!({ "settings": { "customModels": [{ "id": "custom:9Router-0", "model": "dr/m1" }] } })
            )
            .as_deref(),
            Some("dr/m1")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "crush",
                &json!({ "config": { "providers": { "9router": { "models": [{ "id": "cr/m1" }] } } } })
            )
            .as_deref(),
            Some("cr/m1")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "cline",
                &json!({ "settings": { "actModeApiProvider": "openai", "openAiModelId": "cl/m1" } })
            )
            .as_deref(),
            Some("cl/m1")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "pi",
                &json!({ "config": { "providers": { "9router": { "models": [{ "id": "pi/m1" }] } } } })
            )
            .as_deref(),
            Some("pi/m1")
        );
        assert_eq!(
            extract_server_model_for_tool(
                "jcode",
                &json!({ "config": { "providers": { "9router": { "default_model": "jc/m1" } } } })
            )
            .as_deref(),
            Some("jc/m1")
        );
    }
}

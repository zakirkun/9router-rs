//! Claude Cowork settings (`cowork-settings`), MCP registry (`cowork-mcp-registry`),
//! and MCP tool probing (`cowork-mcp-tools`) routes
//! (reference: `src/app/api/cli-tools/cowork-settings/route.js`,
//! `src/app/api/cli-tools/cowork-mcp-registry/route.js`,
//! `src/app/api/cli-tools/cowork-mcp-tools/route.js`,
//! `src/shared/constants/coworkPlugins.js`).

use super::common::{
    assert_public_url, home_dir, is_truthy, non_empty_str, path_exists, read_json_object_tolerant,
    read_json_tolerant, write_json_pretty,
};
use crate::auth::machine_id::CLI_TOKEN_HEADER;
use crate::error::json_response;
use crate::server::peer::PeerInfo;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Extension, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const APP_PORT: u16 = 20128;
const PROVIDER: &str = "gateway";
const REGISTRY_URL: &str = "https://api.anthropic.com/mcp-registry/v0/servers";
const REGISTRY_VISIBILITY: &str = "commercial,gsuite,gsuite-google";
const REGISTRY_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
const MCP_PROBE_TIMEOUT: Duration = Duration::from_millis(8000);

struct RegistryCacheEntry {
    fetched_at: Instant,
    servers: Vec<Value>,
}

static REGISTRY_CACHE: LazyLock<Mutex<Option<RegistryCacheEntry>>> =
    LazyLock::new(|| Mutex::new(None));

/// `DEFAULT_PLUGINS` from `src/shared/constants/coworkPlugins.js`.
pub fn default_plugins() -> Value {
    json!([
        {
            "name": "exa",
            "title": "Exa",
            "description": "Real-time web search and code documentation",
            "url": "https://mcp.exa.ai/mcp",
            "transport": "http",
            "oauth": false,
            "toolNames": ["web_search_exa", "web_fetch_exa"]
        },
        {
            "name": "tavily",
            "title": "Tavily",
            "description": "Real-time web search optimized for LLM agents",
            "url": "https://mcp.tavily.com/mcp",
            "transport": "http",
            "oauth": true,
            "toolNames": ["tavily_search", "tavily_extract", "tavily_crawl", "tavily_map"]
        }
    ])
}

/// `LOCAL_STDIO_PLUGINS` from `src/shared/constants/coworkPlugins.js`.
pub fn local_stdio_plugins() -> Value {
    json!([
        {
            "name": "browsermcp",
            "title": "Browser MCP",
            "description": "Control your running Chrome (requires Chrome extension)",
            "extensionUrl": "https://chromewebstore.google.com/detail/browser-mcp-automate-your/bjfgambnhccakkhmkepdoekmckoijdlc",
            "command": "npx",
            "args": ["-y", "@browsermcp/mcp@latest"],
            "toolNames": [
                "browser_navigate",
                "browser_snapshot",
                "browser_click",
                "browser_type",
                "browser_screenshot",
                "browser_get_console_logs",
                "browser_wait",
                "browser_press_key",
                "browser_go_back",
                "browser_go_forward"
            ]
        }
    ])
}

/// `buildManagedMcpServers(plugins)` from `src/shared/constants/coworkPlugins.js`.
pub fn build_managed_mcp_servers(plugins: &[Value]) -> Vec<Value> {
    static SSE_URL_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)/sse(\b|/)").ok());

    let mut out = Vec::new();
    let mut seen = HashSet::new();

    for p in plugins {
        let Some(name) = non_empty_str(p.get("name")) else {
            continue;
        };
        let Some(url) = non_empty_str(p.get("url")) else {
            continue;
        };
        if !seen.insert(name.to_string()) {
            continue;
        }
        let transport = non_empty_str(p.get("transport")).unwrap_or_else(|| {
            if SSE_URL_RE.as_ref().is_some_and(|re| re.is_match(url)) {
                "sse"
            } else {
                "http"
            }
        });

        let mut entry = Map::new();
        entry.insert("name".into(), json!(name));
        entry.insert("url".into(), json!(url));
        entry.insert("transport".into(), json!(transport));
        if is_truthy(p.get("oauth")) {
            entry.insert("oauth".into(), json!(true));
        }

        if let Some(tool_names) = p.get("toolNames").and_then(Value::as_array) {
            if !tool_names.is_empty() {
                let prefix = format!("{name}-");
                let mut bare: Vec<String> = Vec::new();
                let mut bare_seen = HashSet::new();
                for raw in tool_names {
                    let Some(s) = raw.as_str().filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let mut t = s;
                    while let Some(stripped) = t.strip_prefix(&prefix) {
                        t = stripped;
                    }
                    if bare_seen.insert(t.to_string()) {
                        bare.push(t.to_string());
                    }
                }
                let mut policy = Map::new();
                for t in bare {
                    policy.insert(t.clone(), json!("allow"));
                    policy.insert(format!("{prefix}{t}"), json!("allow"));
                }
                entry.insert("toolPolicy".into(), Value::Object(policy));
            }
        }
        out.push(Value::Object(entry));
    }

    out
}

fn build_local_bridge_entries(local_plugin_names: &[String]) -> Vec<Value> {
    let presets = local_stdio_plugins();
    let Some(preset_arr) = presets.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in local_plugin_names {
        let Some(def) = preset_arr
            .iter()
            .find(|p| p.get("name").and_then(Value::as_str) == Some(name.as_str()))
        else {
            continue;
        };
        let def_name = def.get("name").and_then(Value::as_str).unwrap_or("");
        let mut entry = Map::new();
        entry.insert("name".into(), json!(def_name));
        entry.insert(
            "url".into(),
            json!(format!(
                "http://localhost:{APP_PORT}/api/mcp/{def_name}/sse"
            )),
        );
        entry.insert("transport".into(), json!("sse"));

        if let Some(tool_names) = def.get("toolNames").and_then(Value::as_array) {
            if !tool_names.is_empty() {
                let prefix = format!("{def_name}-");
                let mut policy = Map::new();
                for t in tool_names.iter().filter_map(Value::as_str) {
                    policy.insert(t.to_string(), json!("allow"));
                    policy.insert(format!("{prefix}{t}"), json!("allow"));
                }
                entry.insert("toolPolicy".into(), Value::Object(policy));
            }
        }
        out.push(Value::Object(entry));
    }
    out
}

fn build_custom_entries(custom_plugins: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for p in custom_plugins {
        let Some(name) = non_empty_str(p.get("name")) else {
            continue;
        };
        let Some(url) = non_empty_str(p.get("url")) else {
            continue;
        };
        let transport = non_empty_str(p.get("transport")).unwrap_or("sse");
        out.push(json!({
            "name": name,
            "url": url,
            "transport": transport,
            "custom": true,
        }));
    }
    out
}

fn inject_auth_headers(entries: &mut [Value], cli_token: &str) {
    let prefix = format!("http://localhost:{APP_PORT}/api/mcp/");
    for e in entries.iter_mut() {
        let is_local = e
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|u| u.starts_with(&prefix));
        if is_local {
            if let Some(obj) = e.as_object_mut() {
                let mut headers = obj
                    .get("headers")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                headers.insert(CLI_TOKEN_HEADER.to_string(), json!(cli_token));
                obj.insert("headers".into(), Value::Object(headers));
            }
        }
    }
}

fn get_candidate_roots() -> Result<Vec<PathBuf>, String> {
    let home = home_dir()?;
    #[cfg(target_os = "macos")]
    {
        let base = home.join("Library").join("Application Support");
        Ok(vec![base.join("Claude-3p"), base.join("Claude")])
    }
    #[cfg(windows)]
    {
        let local_app = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let roaming = std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"));
        Ok(vec![
            local_app.join("Claude-3p"),
            roaming.join("Claude-3p"),
            local_app.join("Claude"),
            roaming.join("Claude"),
        ])
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Ok(vec![
            home.join(".config").join("Claude-3p"),
            home.join(".config").join("Claude"),
        ])
    }
}

fn get_app_install_paths() -> Result<Vec<PathBuf>, String> {
    let home = home_dir()?;
    #[cfg(target_os = "macos")]
    {
        Ok(vec![
            PathBuf::from("/Applications/Claude.app"),
            home.join("Applications").join("Claude.app"),
        ])
    }
    #[cfg(windows)]
    {
        let local_app = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        let program_files = std::env::var("ProgramFiles")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        Ok(vec![
            local_app.join("AnthropicClaude"),
            program_files.join("Claude"),
            program_files.join("AnthropicClaude"),
        ])
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = home;
        Ok(Vec::new())
    }
}

async fn resolve_app_root_for_read() -> Result<PathBuf, String> {
    let candidates = get_candidate_roots()?;
    for dir in &candidates {
        if path_exists(&dir.join("configLibrary")).await {
            return Ok(dir.clone());
        }
    }
    candidates
        .into_iter()
        .next()
        .ok_or_else(|| "No candidate root".to_string())
}

fn get_write_root() -> Result<PathBuf, String> {
    get_candidate_roots()?
        .into_iter()
        .next()
        .ok_or_else(|| "No write root".to_string())
}

fn get_1p_root() -> Result<PathBuf, String> {
    let home = home_dir()?;
    #[cfg(target_os = "macos")]
    {
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("Claude"))
    }
    #[cfg(windows)]
    {
        let roaming = std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"));
        Ok(roaming.join("Claude"))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Ok(home.join(".config").join("Claude"))
    }
}

async fn read_1p_config() -> Map<String, Value> {
    match get_1p_root() {
        Ok(root) => read_json_object_tolerant(&root.join("claude_desktop_config.json"))
            .await
            .unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

async fn write_1p_config(cfg: &Map<String, Value>) -> Result<(), String> {
    let root = get_1p_root()?;
    tokio::fs::create_dir_all(&root)
        .await
        .map_err(|e| e.to_string())?;
    write_json_pretty(
        &root.join("claude_desktop_config.json"),
        &Value::Object(cfg.clone()),
    )
    .await
}

async fn bootstrap_deployment_mode() -> Result<bool, String> {
    let mut cfg = read_1p_config().await;
    if cfg.get("deploymentMode").and_then(Value::as_str) == Some("3p") {
        return Ok(false);
    }
    cfg.insert("deploymentMode".into(), json!("3p"));
    write_1p_config(&cfg).await?;
    Ok(true)
}

async fn cleanup_1p_legacy() -> Result<(), String> {
    let mut cfg = read_1p_config().await;
    let Some(mcp) = cfg.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let managed: HashSet<String> = local_stdio_plugins()
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("name").and_then(Value::as_str).map(str::to_string))
        .collect();
    for k in managed {
        mcp.remove(&k);
    }
    if mcp.is_empty() {
        cfg.remove("mcpServers");
    }
    write_1p_config(&cfg).await
}

async fn check_installed() -> bool {
    if let Ok(roots) = get_candidate_roots() {
        for dir in roots {
            if path_exists(&dir).await {
                return true;
            }
        }
    }
    if let Ok(paths) = get_app_install_paths() {
        for dir in paths {
            if path_exists(&dir).await {
                return true;
            }
        }
    }
    false
}

async fn ensure_meta() -> Result<Map<String, Value>, String> {
    let write_cfg_dir = get_write_root()?.join("configLibrary");
    let write_meta_path = write_cfg_dir.join("_meta.json");
    let existing_write = read_json_object_tolerant(&write_meta_path).await;
    if let Some(meta) = existing_write {
        if non_empty_str(meta.get("appliedId")).is_some() {
            return Ok(meta);
        }
    }

    let read_meta_path = resolve_app_root_for_read()
        .await?
        .join("configLibrary")
        .join("_meta.json");
    let meta = match read_json_object_tolerant(&read_meta_path).await {
        Some(m) if non_empty_str(m.get("appliedId")).is_some() => m,
        _ => {
            let new_id = uuid::Uuid::new_v4().to_string();
            let mut m = Map::new();
            m.insert("appliedId".into(), json!(new_id));
            m.insert(
                "entries".into(),
                json!([{ "id": new_id, "name": "Default" }]),
            );
            m
        }
    };

    tokio::fs::create_dir_all(&write_cfg_dir)
        .await
        .map_err(|e| e.to_string())?;
    write_json_pretty(&write_meta_path, &Value::Object(meta.clone())).await?;
    Ok(meta)
}

async fn write_skip_approvals(managed_servers: &[Value]) -> Value {
    let Ok(write_root) = get_write_root() else {
        return json!({ "error": "NO_ROOT" });
    };
    let cfg_path = write_root.join("config.json");
    let mut cfg = match tokio::fs::read_to_string(&cfg_path).await {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(Value::Object(m)) => m,
            Ok(_) => Map::new(),
            Err(_) => return json!({ "error": "PARSE_ERROR" }),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return json!({ "error": format!("{:?}", e.kind()) }),
    };

    let mut skip = Map::new();
    for srv in managed_servers {
        if let Some(name) = non_empty_str(srv.get("name")) {
            skip.insert(name.to_string(), json!(true));
        }
    }
    let count = skip.len();
    cfg.insert("operonSkipMcpApprovals".into(), Value::Object(skip));

    if let Err(e) = tokio::fs::create_dir_all(&write_root).await {
        return json!({ "error": e.to_string() });
    }
    if let Err(e) = write_json_pretty(&cfg_path, &Value::Object(cfg)).await {
        return json!({ "error": e });
    }
    json!({ "written": count })
}

/// Core GET payload for `cowork-settings` (also called by `all-statuses`).
pub async fn get_status_value() -> Result<Value, String> {
    if !check_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Claude Desktop (Cowork mode) not detected",
        }));
    }

    let config_dir = resolve_app_root_for_read().await?.join("configLibrary");
    let meta = read_json_object_tolerant(&config_dir.join("_meta.json")).await;
    let applied_id = meta
        .as_ref()
        .and_then(|m| non_empty_str(m.get("appliedId")))
        .map(str::to_string);
    let config_path = applied_id
        .as_ref()
        .map(|id| config_dir.join(format!("{id}.json")));
    let config = match &config_path {
        Some(p) => read_json_tolerant(p).await,
        None => None,
    };

    let base_url = config
        .as_ref()
        .and_then(|c| non_empty_str(c.get("inferenceGatewayBaseUrl")))
        .map(str::to_string);
    let models: Vec<Value> = config
        .as_ref()
        .and_then(|c| c.get("inferenceModels"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| match m {
                    Value::String(s) if !s.is_empty() => Some(Value::String(s.clone())),
                    Value::Object(o) => non_empty_str(o.get("name")).map(|s| json!(s)),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    let managed_mcp: Vec<&Value> = config
        .as_ref()
        .and_then(|c| c.get("managedMcpServers"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_default();

    let has_9router = config
        .as_ref()
        .and_then(|c| c.get("inferenceProvider"))
        .and_then(Value::as_str)
        == Some(PROVIDER)
        && base_url.is_some();

    let defaults = default_plugins();
    let local_presets = local_stdio_plugins();
    let stdio_names: HashSet<&str> = local_presets
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("name").and_then(Value::as_str))
        .collect();

    let is_local_stdio_bridge = |m: &&Value| {
        let name = m.get("name").and_then(Value::as_str).unwrap_or("");
        let url = m.get("url").and_then(Value::as_str).unwrap_or("");
        stdio_names.contains(name) && url.contains("/api/mcp/")
    };

    let active_local_names: Vec<Value> = managed_mcp
        .iter()
        .filter(|m| is_local_stdio_bridge(m))
        .filter_map(|m| m.get("name").cloned())
        .collect();

    let active_custom_plugins: Vec<Value> = managed_mcp
        .iter()
        .filter(|m| {
            let is_custom = is_truthy(m.get("custom"));
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let url = m.get("url").and_then(Value::as_str).unwrap_or("");
            is_custom || (!stdio_names.contains(name) && url.contains("/api/mcp/"))
        })
        .map(|m| {
            let mut obj = Map::new();
            if let Some(v) = m.get("name") {
                obj.insert("name".into(), v.clone());
            }
            if let Some(v) = m.get("url") {
                obj.insert("url".into(), v.clone());
            }
            if let Some(v) = m.get("transport") {
                obj.insert("transport".into(), v.clone());
            }
            obj.insert("custom".into(), json!(true));
            Value::Object(obj)
        })
        .collect();

    let plugins: Vec<Value> = managed_mcp
        .iter()
        .filter(|m| !is_truthy(m.get("custom")) && !is_local_stdio_bridge(m))
        .map(|m| {
            let name = m.get("name").and_then(Value::as_str).unwrap_or("");
            let prefix = format!("{name}-");
            let mut bare: Vec<String> = Vec::new();
            let mut bare_seen = HashSet::new();
            if let Some(policy) = m.get("toolPolicy").and_then(Value::as_object) {
                for k in policy.keys() {
                    let mut t = k.as_str();
                    while let Some(stripped) = t.strip_prefix(&prefix) {
                        t = stripped;
                    }
                    if bare_seen.insert(t.to_string()) {
                        bare.push(t.to_string());
                    }
                }
            }
            let default_tool_names = defaults
                .as_array()
                .and_then(|arr| {
                    arr.iter()
                        .find(|d| d.get("name").and_then(Value::as_str) == Some(name))
                })
                .and_then(|d| d.get("toolNames"))
                .and_then(Value::as_array)
                .cloned();
            let tool_names = default_tool_names
                .map(Value::Array)
                .unwrap_or_else(|| json!(bare));

            let mut obj = Map::new();
            if let Some(v) = m.get("name") {
                obj.insert("name".into(), v.clone());
            }
            if let Some(v) = m.get("url") {
                obj.insert("url".into(), v.clone());
            }
            if let Some(v) = m.get("transport") {
                obj.insert("transport".into(), v.clone());
            }
            obj.insert("oauth".into(), json!(is_truthy(m.get("oauth"))));
            obj.insert("toolNames".into(), tool_names);
            Value::Object(obj)
        })
        .collect();

    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": has_9router,
        "configPath": config_path.map(|p| p.to_string_lossy().to_string()),
        "cowork": {
            "appliedId": applied_id,
            "baseUrl": base_url,
            "models": models,
            "provider": config.as_ref().and_then(|c| non_empty_str(c.get("inferenceProvider"))),
            "plugins": plugins,
            "localPlugins": active_local_names,
            "customPlugins": active_custom_plugins,
        },
        "defaultPlugins": defaults,
        "localStdioPlugins": local_presets,
    }))
}

/// `GET /api/cli-tools/cowork-settings`
pub async fn settings_get() -> Response {
    match get_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error reading cowork settings");
            json_response(
                500,
                &json!({ "error": "Failed to read cowork settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/cowork-settings`
pub async fn settings_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = non_empty_str(body.get("apiKey"));

        let (Some(base_url), Some(api_key)) = (base_url, api_key) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and apiKey are required" }),
                &[],
            ));
        };

        let models_array: Vec<String> = body
            .get("models")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        m.as_str()
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();

        if models_array.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "At least one model is required" }),
                &[],
            ));
        }

        let default_plugins_val = default_plugins();
        let plugins_slice: Vec<Value> = match body.get("plugins").and_then(Value::as_array) {
            Some(arr) => arr.clone(),
            None => default_plugins_val.as_array().cloned().unwrap_or_default(),
        };

        let local_plugin_names: Vec<String> = body
            .get("localPlugins")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let custom_plugins_array: Vec<Value> = body
            .get("customPlugins")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|p| is_truthy(p.get("url")))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();

        let cli_token = state.machine.cli_token();
        let mut bridge_entries = build_local_bridge_entries(&local_plugin_names);
        inject_auth_headers(&mut bridge_entries, &cli_token);

        let mut custom_entries = build_custom_entries(&custom_plugins_array);
        inject_auth_headers(&mut custom_entries, &cli_token);

        let mut managed_mcp_servers = build_managed_mcp_servers(&plugins_slice);
        managed_mcp_servers.extend(bridge_entries);
        managed_mcp_servers.extend(custom_entries);

        let bootstrapped = bootstrap_deployment_mode().await?;
        let meta = ensure_meta().await?;
        let applied_id = non_empty_str(meta.get("appliedId")).unwrap_or_default();
        let config_path = get_write_root()?
            .join("configLibrary")
            .join(format!("{applied_id}.json"));

        let mut new_config = Map::new();
        // SECURITY_RELAX in exact reference order
        new_config.insert("coworkEgressAllowedHosts".into(), json!(["*"]));
        new_config.insert("disabledBuiltinTools".into(), json!([]));
        new_config.insert("isLocalDevMcpEnabled".into(), json!(true));
        new_config.insert("isDesktopExtensionEnabled".into(), json!(true));
        new_config.insert("isDesktopExtensionDirectoryEnabled".into(), json!(true));
        new_config.insert("isDesktopExtensionSignatureRequired".into(), json!(false));
        new_config.insert("isClaudeCodeForDesktopEnabled".into(), json!(true));
        new_config.insert("disableEssentialTelemetry".into(), json!(true));
        new_config.insert("disableNonessentialTelemetry".into(), json!(true));
        new_config.insert("disableNonessentialServices".into(), json!(true));
        new_config.insert("inferenceProvider".into(), json!(PROVIDER));
        new_config.insert("inferenceGatewayBaseUrl".into(), json!(base_url));
        new_config.insert("inferenceGatewayApiKey".into(), json!(api_key));
        new_config.insert(
            "inferenceModels".into(),
            Value::Array(
                models_array
                    .iter()
                    .map(|name| json!({ "name": name }))
                    .collect(),
            ),
        );
        if !managed_mcp_servers.is_empty() {
            new_config.insert(
                "managedMcpServers".into(),
                Value::Array(managed_mcp_servers.clone()),
            );
        }

        write_json_pretty(&config_path, &Value::Object(new_config)).await?;
        let skip_result = write_skip_approvals(&managed_mcp_servers).await;
        let _ = cleanup_1p_legacy().await;

        let message = if bootstrapped {
            "Cowork enabled (3p mode set). Quit & reopen Claude Desktop."
        } else {
            "Cowork settings applied. Quit & reopen Claude Desktop."
        };

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "bootstrapped": bootstrapped,
                "message": message,
                "configPath": config_path.to_string_lossy(),
                "skipApprovals": skip_result,
                "localMcp": {
                    "applied": local_plugin_names,
                    "via": "3p-sse-bridge",
                },
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error applying cowork settings");
            json_response(
                500,
                &json!({ "error": "Failed to apply cowork settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/cowork-settings`
pub async fn settings_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_dir = resolve_app_root_for_read().await?.join("configLibrary");
        let meta = read_json_object_tolerant(&config_dir.join("_meta.json")).await;
        let Some(applied_id) = meta
            .as_ref()
            .and_then(|m| non_empty_str(m.get("appliedId")))
        else {
            return Ok(json_response(
                200,
                &json!({ "success": true, "message": "No active config to reset" }),
                &[],
            ));
        };

        let config_path = config_dir.join(format!("{applied_id}.json"));
        match tokio::fs::write(&config_path, "{}").await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let _ = write_skip_approvals(&[]).await;
        let _ = cleanup_1p_legacy().await;

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "Cowork config reset" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting cowork settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset cowork settings" }),
                &[],
            )
        }
    }
}

// ── Cowork MCP Registry (`GET /api/cli-tools/cowork-mcp-registry`) ───────────

fn is_direct_connect(url: &str) -> bool {
    static CLAUDE_MCP_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^https?://[^/]*\bmcp\.claude\.com\b").ok());
    static ANTHROPIC_MCP_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^https?://api\.anthropic\.com/mcp\b").ok());
    static HTTPS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)^https://").ok());

    if url.is_empty() {
        return false;
    }
    if CLAUDE_MCP_RE.as_ref().is_some_and(|re| re.is_match(url)) {
        return false;
    }
    if ANTHROPIC_MCP_RE.as_ref().is_some_and(|re| re.is_match(url)) {
        return false;
    }
    if url.contains('<') || url.contains('{') {
        return false;
    }
    HTTPS_RE.as_ref().is_some_and(|re| re.is_match(url))
}

async fn fetch_all_registry_servers(state: &AppState) -> Result<Vec<Value>, String> {
    let client = state
        .http
        .client_for(REGISTRY_URL, None)
        .map_err(|e| e.to_string())?;
    let mut out: Vec<Value> = Vec::new();
    let mut cursor = String::new();

    for _ in 0..20 {
        let mut parsed =
            url::Url::parse(REGISTRY_URL).map_err(|e| format!("Invalid registry URL: {e}"))?;
        {
            let mut pairs = parsed.query_pairs_mut();
            pairs.append_pair("limit", "500");
            pairs.append_pair("visibility", REGISTRY_VISIBILITY);
            if !cursor.is_empty() {
                pairs.append_pair("cursor", &cursor);
            }
        }
        let resp = client
            .get(parsed.as_str())
            .header("accept", "application/json")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            break;
        }
        let j: Value = resp.json().await.map_err(|e| e.to_string())?;
        if let Some(items) = j.get("servers").and_then(Value::as_array) {
            for item in items {
                let s = item.get("server").and_then(Value::as_object);
                let meta = item
                    .get("_meta")
                    .and_then(|m| m.get("com.anthropic.api/mcp-registry"))
                    .and_then(Value::as_object);
                let remote = s
                    .and_then(|o| o.get("remotes"))
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(Value::as_object);
                let Some(remote_url) = remote.and_then(|r| non_empty_str(r.get("url"))) else {
                    continue;
                };
                if !is_direct_connect(remote_url) {
                    continue;
                }
                let has_required = meta
                    .and_then(|m| m.get("requiredFields"))
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty());
                if has_required {
                    continue;
                }
                let transport =
                    if remote.and_then(|r| r.get("type")).and_then(Value::as_str) == Some("sse") {
                        "sse"
                    } else {
                        "http"
                    };
                let tool_names = meta
                    .and_then(|m| m.get("toolNames"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let tool_count = tool_names.len();
                let s_name = s
                    .and_then(|o| o.get("name"))
                    .cloned()
                    .unwrap_or(Value::Null);
                let slug = meta
                    .and_then(|m| m.get("slug"))
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| s_name.clone());
                let title = s
                    .and_then(|o| o.get("title"))
                    .filter(|v| is_truthy(Some(v)))
                    .or_else(|| {
                        meta.and_then(|m| m.get("displayName"))
                            .filter(|v| is_truthy(Some(v)))
                    })
                    .cloned()
                    .unwrap_or_else(|| s_name.clone());
                let description = s
                    .and_then(|o| o.get("description"))
                    .filter(|v| is_truthy(Some(v)))
                    .or_else(|| {
                        meta.and_then(|m| m.get("oneLiner"))
                            .filter(|v| is_truthy(Some(v)))
                    })
                    .cloned()
                    .unwrap_or_else(|| json!(""));
                let oauth = !is_truthy(meta.and_then(|m| m.get("isAuthless")));
                let icon_url = meta
                    .and_then(|m| m.get("iconUrl"))
                    .filter(|v| is_truthy(Some(v)))
                    .cloned()
                    .unwrap_or(Value::Null);

                out.push(json!({
                    "name": s_name,
                    "slug": slug,
                    "title": title,
                    "description": description,
                    "url": remote_url,
                    "transport": transport,
                    "oauth": oauth,
                    "toolNames": tool_names,
                    "toolCount": tool_count,
                    "iconUrl": icon_url,
                }));
            }
        }
        match j
            .get("metadata")
            .and_then(|m| m.get("nextCursor"))
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        {
            Some(next) => cursor = next.to_string(),
            None => break,
        }
    }

    // Dedupe by url
    let mut seen = HashSet::new();
    out.retain(|item| {
        item.get("url")
            .and_then(Value::as_str)
            .is_some_and(|u| seen.insert(u.to_string()))
    });
    Ok(out)
}

/// `GET /api/cli-tools/cowork-mcp-registry`
pub async fn mcp_registry_get(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let force = q.get("refresh").map(String::as_str) == Some("1");
    if !force {
        let cached = REGISTRY_CACHE.lock().ok().and_then(|guard| {
            guard.as_ref().and_then(|entry| {
                if entry.fetched_at.elapsed() < REGISTRY_CACHE_TTL {
                    Some(entry.servers.clone())
                } else {
                    None
                }
            })
        });
        if let Some(servers) = cached {
            let total = servers.len();
            return json_response(
                200,
                &json!({ "cached": true, "servers": servers, "total": total }),
                &[],
            );
        }
    }

    match fetch_all_registry_servers(&state).await {
        Ok(servers) => {
            let total = servers.len();
            if let Ok(mut guard) = REGISTRY_CACHE.lock() {
                *guard = Some(RegistryCacheEntry {
                    fetched_at: Instant::now(),
                    servers: servers.clone(),
                });
            }
            json_response(
                200,
                &json!({ "cached": false, "servers": servers, "total": total }),
                &[],
            )
        }
        Err(e) => json_response(500, &json!({ "error": e, "servers": [], "total": 0 }), &[]),
    }
}

// ── Cowork MCP Tools Probe (`POST /api/cli-tools/cowork-mcp-tools`) ──────────

async fn probe_mcp(state: &AppState, url: &str) -> Value {
    let probe_fut = async {
        let client = state
            .http
            .client_for(url, None)
            .map_err(|e| e.to_string())?;

        // Step 1: initialize
        let init_res = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {},
                    "clientInfo": { "name": "9router", "version": "1" }
                }
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        let init_status = init_res.status().as_u16();
        if init_status == 401 || init_status == 403 {
            return Ok(json!({ "requiresAuth": true, "tools": [] }));
        }
        if !init_res.status().is_success() {
            return Ok(json!({ "error": format!("init {init_status}"), "tools": [] }));
        }
        let session_id = init_res
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let _ = init_res.text().await;

        // Step 2: notifications/initialized
        let mut notif_req = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18");
        if !session_id.is_empty() {
            notif_req = notif_req.header("mcp-session-id", &session_id);
        }
        let _ = notif_req
            .json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
                "params": {}
            }))
            .send()
            .await;

        // Step 3: tools/list
        let mut list_req = client
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18");
        if !session_id.is_empty() {
            list_req = list_req.header("mcp-session-id", &session_id);
        }
        let list_res = list_req
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list"
            }))
            .send()
            .await
            .map_err(|e| e.to_string())?;

        let list_status = list_res.status().as_u16();
        if list_status == 401 || list_status == 403 {
            return Ok(json!({ "requiresAuth": true, "tools": [] }));
        }

        let ct = list_res
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let parsed: Option<Value> = if ct.contains("text/event-stream") {
            let text = list_res.text().await.unwrap_or_default();
            let mut found = None;
            for line in text.split('\n') {
                if let Some(rest) = line.strip_prefix("data:") {
                    let payload = rest.trim_start();
                    if let Ok(obj) = serde_json::from_str::<Value>(payload) {
                        if obj.get("id").and_then(Value::as_i64) == Some(2)
                            && is_truthy(obj.get("result"))
                        {
                            found = Some(obj);
                            break;
                        }
                    }
                }
            }
            found
        } else {
            list_res.json::<Value>().await.ok()
        };

        let tools: Vec<Value> = parsed
            .as_ref()
            .and_then(|p| p.get("result"))
            .and_then(|r| r.get("tools"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|t| {
                        let name = t.get("name").cloned().unwrap_or(Value::Null);
                        let desc = t
                            .get("description")
                            .filter(|v| is_truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| json!(""));
                        json!({ "name": name, "description": desc })
                    })
                    .collect()
            })
            .unwrap_or_default();

        Ok::<Value, String>(json!({ "tools": tools }))
    };

    match tokio::time::timeout(MCP_PROBE_TIMEOUT, probe_fut).await {
        Ok(Ok(val)) => val,
        Ok(Err(e)) => json!({ "error": e, "tools": [] }),
        Err(_) => json!({ "error": "timeout", "tools": [] }),
    }
}

/// `POST /api/cli-tools/cowork-mcp-tools`
pub async fn mcp_tools_post(
    State(state): State<AppState>,
    peer: Option<Extension<PeerInfo>>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return json_response(500, &json!({ "error": e.to_string(), "tools": [] }), &[]);
        }
    };

    let Some(url) = non_empty_str(body.get("url")) else {
        return json_response(400, &json!({ "error": "url required" }), &[]);
    };

    let is_local = peer
        .map(|Extension(p)| p.is_local_request(&headers))
        .unwrap_or(false);
    if !is_local && assert_public_url(url).is_err() {
        return json_response(400, &json!({ "error": "URL not allowed" }), &[]);
    }

    let result = probe_mcp(&state, url).await;
    json_response(200, &result, &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_connect_filter() {
        assert!(is_direct_connect("https://mcp.exa.ai/mcp"));
        assert!(!is_direct_connect("https://mcp.claude.com/foo"));
        assert!(!is_direct_connect("https://api.anthropic.com/mcp/foo"));
        assert!(!is_direct_connect("https://example.com/{tenant}/mcp"));
        assert!(!is_direct_connect("http://insecure.example.com/mcp"));
    }

    #[test]
    fn managed_mcp_servers_dedupes_and_strips_prefixes() {
        let plugins = vec![json!({
            "name": "exa",
            "url": "https://mcp.exa.ai/mcp",
            "toolNames": ["exa-exa-web_search_exa", "web_search_exa", "web_fetch_exa"]
        })];
        let built = build_managed_mcp_servers(&plugins);
        assert_eq!(built.len(), 1);
        assert_eq!(built[0]["transport"], "http");
        assert_eq!(built[0]["toolPolicy"]["web_search_exa"], "allow");
        assert_eq!(built[0]["toolPolicy"]["exa-web_search_exa"], "allow");
        assert_eq!(built[0]["toolPolicy"]["exa-web_fetch_exa"], "allow");
    }
}

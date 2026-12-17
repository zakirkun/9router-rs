//! Host CLI tool configuration readers/writers, profiles, Cowork MCP registry,
//! and Antigravity MITM alias management
//! (reference: `src/app/api/cli-tools/**/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;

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

/// Resolve the standard local configuration file path for each supported CLI tool.
pub fn cli_tool_config_path(tool: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    let rel = match tool {
        "claude" => ".claude/settings.json",
        "codex" => ".codex/config.toml",
        "opencode" => ".config/opencode/opencode.json",
        "droid" => ".factory/settings.json",
        "openclaw" => ".openclaw/config.json",
        "hermes" => ".hermes/config.json",
        "cowork" => ".cowork/settings.json",
        "cline" => ".cline/settings.json",
        "kilo" => ".kilocode/settings.json",
        "deepseek-tui" => ".deepseek-tui/config.json",
        "jcode" => ".jcode/config.json",
        "grok-build" => ".grok-build/config.json",
        "devin" => ".devin/config.json",
        "pi" => ".pi/config.json",
        "omp" => ".omp/config.json",
        "crush" => ".crush/config.json",
        "forge" => ".forge/config.json",
        "smelt" => ".smelt/config.json",
        "codewhale" => ".codewhale/config.json",
        _ => return None,
    };
    Some(home.join(rel))
}

/// Inspect a single CLI tool's local configuration status.
pub fn inspect_cli_tool(tool: &str) -> Value {
    let Some(path) = cli_tool_config_path(tool) else {
        return json!({ "tool": tool, "installed": false, "configured": false });
    };
    let exists = path.exists();
    let content = if exists {
        std::fs::read_to_string(&path).ok()
    } else {
        None
    };
    let parsed = content
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let points_to_9router = content
        .as_deref()
        .is_some_and(|s| s.contains("20128") || s.contains("9router") || s.contains("ninerouter"));
    json!({
        "tool": tool,
        "installed": exists || path.parent().is_some_and(|p| p.exists()),
        "configured": points_to_9router,
        "hasConfigFile": exists,
        "configPath": path.to_string_lossy(),
        "settings": parsed,
    })
}

/// Write/merge 9Router endpoint settings into a local CLI tool's config file.
pub fn apply_cli_tool_config(
    tool: &str,
    base_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
    extra: Option<&Map<String, Value>>,
) -> Result<Value, String> {
    let path = cli_tool_config_path(tool).ok_or_else(|| format!("Unknown CLI tool: {tool}"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    if tool == "codex" {
        let mut lines = vec![
            format!("model_provider = \"9router\""),
            format!("model = \"{}\"", model.unwrap_or("codex/gpt-5.3-codex")),
            String::new(),
            "[model_providers.9router]".to_string(),
            "name = \"9Router\"".to_string(),
            format!("base_url = \"{}\"", base_url.trim_end_matches('/')),
            "wire_api = \"responses\"".to_string(),
        ];
        if let Some(key) = api_key.filter(|s| !s.is_empty()) {
            lines.push(format!(
                "env_key = \"OPENAI_API_KEY\" # key={}",
                &key[..key.len().min(6)]
            ));
        }
        std::fs::write(&path, lines.join("\n")).map_err(|e| e.to_string())?;
        return Ok(inspect_cli_tool(tool));
    }

    let mut existing = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    if tool == "claude" {
        let env = existing
            .entry("env".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(env_obj) = env.as_object_mut() {
            env_obj.insert("ANTHROPIC_BASE_URL".into(), json!(base_url));
            if let Some(k) = api_key.filter(|s| !s.is_empty()) {
                env_obj.insert("ANTHROPIC_AUTH_TOKEN".into(), json!(k));
            }
            if let Some(m) = model.filter(|s| !s.is_empty()) {
                env_obj.insert("ANTHROPIC_MODEL".into(), json!(m));
            }
        }
    } else {
        existing.insert("baseUrl".into(), json!(base_url));
        if let Some(k) = api_key.filter(|s| !s.is_empty()) {
            existing.insert("apiKey".into(), json!(k));
        }
        if let Some(m) = model.filter(|s| !s.is_empty()) {
            existing.insert("model".into(), json!(m));
        }
    }
    if let Some(extra_map) = extra {
        for (k, v) in extra_map {
            if !matches!(k.as_str(), "baseUrl" | "apiKey" | "model") {
                existing.insert(k.clone(), v.clone());
            }
        }
    }

    let serialized =
        serde_json::to_string_pretty(&Value::Object(existing)).map_err(|e| e.to_string())?;
    std::fs::write(&path, serialized).map_err(|e| e.to_string())?;
    Ok(inspect_cli_tool(tool))
}

fn remove_cli_tool_config(tool: &str) -> Result<(), String> {
    let path = cli_tool_config_path(tool).ok_or_else(|| format!("Unknown CLI tool: {tool}"))?;
    if !path.exists() {
        return Ok(());
    }
    if tool == "claude" {
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Ok(Value::Object(mut obj)) = serde_json::from_str::<Value>(&txt) {
                if let Some(env) = obj.get_mut("env").and_then(Value::as_object_mut) {
                    env.remove("ANTHROPIC_BASE_URL");
                    env.remove("ANTHROPIC_AUTH_TOKEN");
                    env.remove("ANTHROPIC_MODEL");
                }
                if let Ok(s) = serde_json::to_string_pretty(&Value::Object(obj)) {
                    std::fs::write(&path, s).map_err(|e| e.to_string())?;
                }
                return Ok(());
            }
        }
    }
    let _ = std::fs::remove_file(&path);
    Ok(())
}

/// `GET /api/cli-tools/all-statuses` — inspect all 19 CLI tools in one call.
pub async fn all_statuses() -> Response {
    let mut out = Map::new();
    for &tool in ALL_CLI_TOOLS {
        out.insert(tool.to_string(), inspect_cli_tool(tool));
    }
    json_response(200, &Value::Object(out), &[])
}

fn parse_tool_slug(slug: &str) -> Option<&'static str> {
    let base = slug.strip_suffix("-settings")?;
    ALL_CLI_TOOLS.iter().copied().find(|t| *t == base)
}

/// `GET /api/cli-tools/{slug}` (handles all 19 `*-settings` routes).
pub async fn cli_tool_settings_get(Path(slug): Path<String>) -> Response {
    let Some(tool) = parse_tool_slug(&slug) else {
        return json_response(
            404,
            &json!({ "error": format!("Unknown CLI tool route: {slug}") }),
            &[],
        );
    };
    json_response(200, &inspect_cli_tool(tool), &[])
}

/// `POST` / `PATCH /api/cli-tools/{slug}` (handles all 19 `*-settings` routes + `opencode-settings` PATCH).
pub async fn cli_tool_settings_post(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Some(tool) = parse_tool_slug(&slug) else {
        return json_response(
            404,
            &json!({ "error": format!("Unknown CLI tool route: {slug}") }),
            &[],
        );
    };
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let base_url = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{}/v1", state.config.base_url.trim_end_matches('/')));
    let api_key = body.get("apiKey").and_then(Value::as_str);
    let model = body.get("model").and_then(Value::as_str);
    match apply_cli_tool_config(tool, &base_url, api_key, model, body.as_object()) {
        Ok(status) => json_response(200, &json!({ "success": true, "status": status }), &[]),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

/// `DELETE /api/cli-tools/{slug}` (reverts 9Router config from the local CLI tool).
pub async fn cli_tool_settings_delete(Path(slug): Path<String>) -> Response {
    let Some(tool) = parse_tool_slug(&slug) else {
        return json_response(
            404,
            &json!({ "error": format!("Unknown CLI tool route: {slug}") }),
            &[],
        );
    };
    match remove_cli_tool_config(tool) {
        Ok(()) => json_response(200, &json!({ "success": true, "tool": tool }), &[]),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

/// `GET /api/cli-tools/codex-profiles` & `GET /api/cli-tools/hermes-profiles`
pub async fn codex_profiles_get(State(state): State<AppState>) -> Response {
    let profiles = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "codexProfiles")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!([]));
    json_response(200, &json!({ "profiles": profiles }), &[])
}

pub async fn codex_profiles_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let mut profiles = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "codexProfiles")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_string();
    profiles.retain(|p| p.get("name").and_then(Value::as_str) != Some(name.as_str()));
    profiles.push(body);
    let _ = state
        .db
        .kv_set(
            crate::db::kv::scope::SETTINGS_META,
            "codexProfiles",
            Value::Array(profiles.clone()),
        )
        .await;
    json_response(200, &json!({ "success": true, "profiles": profiles }), &[])
}

pub async fn codex_profiles_delete(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let name = q.get("name").cloned().unwrap_or_default();
    let mut profiles = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "codexProfiles")
        .await
        .ok()
        .flatten()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    profiles.retain(|p| p.get("name").and_then(Value::as_str) != Some(name.as_str()));
    let _ = state
        .db
        .kv_set(
            crate::db::kv::scope::SETTINGS_META,
            "codexProfiles",
            Value::Array(profiles),
        )
        .await;
    json_response(200, &json!({ "success": true }), &[])
}

pub async fn hermes_profiles_get() -> Response {
    let status = inspect_cli_tool("hermes");
    json_response(200, &json!({ "profiles": [], "hermes": status }), &[])
}

/// `GET /api/cli-tools/cowork-mcp-registry` & `POST /api/cli-tools/cowork-mcp-tools`
pub async fn cowork_mcp_registry(State(state): State<AppState>) -> Response {
    let reg = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "coworkMcpRegistry")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "servers": [] }));
    json_response(200, &reg, &[])
}

pub async fn cowork_mcp_tools(body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    json_response(
        200,
        &json!({
            "server": body.get("server").cloned().unwrap_or(Value::Null),
            "tools": [],
        }),
        &[],
    )
}

/// `GET / POST / DELETE /api/cli-tools/antigravity-mitm` — local MITM status & alias endpoints.
pub async fn antigravity_mitm_get(State(state): State<AppState>) -> Response {
    let aliases = state.db.get_mitm_aliases().await.unwrap_or_default();
    json_response(
        200,
        &json!({
            "running": false,
            "certInstalled": false,
            "hostsConfigured": false,
            "aliases": aliases,
            "note": "Privileged port-443 MITM requires OS administrator privileges; alias mapping is persisted in SQLite."
        }),
        &[],
    )
}

pub async fn antigravity_mitm_post() -> Response {
    json_response(
        200,
        &json!({
            "running": false,
            "requiresElevation": true,
            "message": "Antigravity MITM port-443 listener requires elevated host privileges."
        }),
        &[],
    )
}

pub async fn antigravity_mitm_delete() -> Response {
    json_response(200, &json!({ "success": true, "running": false }), &[])
}

/// `GET / PUT / DELETE /api/cli-tools/antigravity-mitm/alias`
pub async fn antigravity_mitm_alias_get(State(state): State<AppState>) -> Response {
    let aliases = state.db.get_mitm_aliases().await.unwrap_or_default();
    json_response(200, &json!({ "aliases": aliases }), &[])
}

pub async fn antigravity_mitm_alias_put(
    State(state): State<AppState>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let tool = body
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or("antigravity")
        .to_string();
    let aliases = body.get("aliases").cloned().unwrap_or(body);
    match state.db.set_mitm_alias(&tool, aliases.clone()).await {
        Ok(()) => json_response(
            200,
            &json!({ "success": true, "tool": tool, "aliases": aliases }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

pub async fn antigravity_mitm_alias_delete(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let tool = q.get("tool").map(String::as_str).unwrap_or("antigravity");
    let _ = state
        .db
        .kv_remove(crate::db::kv::scope::MITM_ALIAS, tool)
        .await;
    json_response(200, &json!({ "success": true }), &[])
}

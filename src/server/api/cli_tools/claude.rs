//! Claude Code CLI settings route (`GET` / `POST` / `DELETE /api/cli-tools/claude-settings`)
//! (reference: `src/app/api/cli-tools/claude-settings/route.js`, `src/shared/constants/cliTools.js`).

use super::common::{
    check_binary_in_path, ensure_v1, home_dir, is_truthy, non_empty_str, path_exists,
    read_json_strict, read_json_tolerant, value_to_js_string, write_json_pretty,
};
use crate::error::json_response;
use axum::body::Bytes;
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::path::PathBuf;

pub const CLAUDE_COMPACT_HEADER: &str = "x-9router-compact-model";
const MAX_COMPACT_MODEL_LENGTH: usize = 512;

const EXA_TRANSPORT: &str = "http";
const EXA_URL: &str = "https://mcp.exa.ai/mcp";

const RESET_ENV_KEYS: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "API_TIMEOUT_MS",
    "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
];

fn get_claude_settings_path() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".claude").join("settings.json"))
}

fn get_claude_json_path() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".claude.json"))
}

/// `isValidClaudeCompactModel(model)` from `src/shared/constants/cliTools.js`.
pub fn is_valid_claude_compact_model(model: &str) -> bool {
    if model.len() > MAX_COMPACT_MODEL_LENGTH || model.is_empty() {
        return false;
    }
    if !model.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    if model.contains(',') {
        return false;
    }
    let trimmed = model.trim();
    let stripped =
        if trimmed.len() >= 4 && trimmed[trimmed.len() - 4..].eq_ignore_ascii_case("[1m]") {
            &trimmed[..trimmed.len() - 4]
        } else {
            trimmed
        };
    !stripped.trim().is_empty()
}

/// `readCompactHeaders(env)` from `src/shared/constants/cliTools.js`.
pub fn read_compact_headers(env: Option<&Value>) -> (String, String) {
    let headers = env
        .and_then(|e| e.get("ANTHROPIC_CUSTOM_HEADERS"))
        .and_then(Value::as_str);
    let mut other: Vec<&str> = Vec::new();
    let mut model = String::new();
    if let Some(raw) = headers {
        for line in raw.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
            if let Some(colon) = line.find(':') {
                if line[..colon]
                    .trim()
                    .eq_ignore_ascii_case(CLAUDE_COMPACT_HEADER)
                {
                    model = line[colon + 1..].trim().to_string();
                    continue;
                }
            }
            other.push(line);
        }
    }
    (model, other.join("\n"))
}

/// `setCompactModel(settings, model)` from `src/app/api/cli-tools/claude-settings/route.js`.
pub fn set_compact_model(settings: &mut Map<String, Value>, model: &str) {
    if !model.is_empty() {
        let (_, other) = read_compact_headers(settings.get("env"));
        let previous = settings.get("_9routerCompactRestore").cloned();

        let prev_hints = match previous.as_ref().and_then(Value::as_object) {
            Some(prev_obj) => prev_obj.get("hints").cloned(),
            None => settings
                .get("env")
                .and_then(Value::as_object)
                .and_then(|e| e.get("CLAUDE_CODE_GATEWAY_HINT_HEADERS"))
                .cloned(),
        };
        let prev_precompute = match previous.as_ref().and_then(Value::as_object) {
            Some(prev_obj) => prev_obj.get("precompute").cloned(),
            None => settings.get("precomputeCompactionEnabled").cloned(),
        };

        let mut restore = Map::new();
        if let Some(h) = prev_hints {
            restore.insert("hints".into(), h);
        }
        if let Some(p) = prev_precompute {
            restore.insert("precompute".into(), p);
        }

        let custom_header_line = format!("{CLAUDE_COMPACT_HEADER}: {model}");
        let combined_headers = if other.is_empty() {
            custom_header_line
        } else {
            format!("{other}\n{custom_header_line}")
        };

        if let Some(env_obj) = settings.get_mut("env").and_then(Value::as_object_mut) {
            env_obj.insert("CLAUDE_CODE_GATEWAY_HINT_HEADERS".into(), json!("1"));
            env_obj.insert("ANTHROPIC_CUSTOM_HEADERS".into(), json!(combined_headers));
        }
        settings.insert("_9routerCompactRestore".into(), Value::Object(restore));
        settings.insert("precomputeCompactionEnabled".into(), json!(false));
        return;
    }

    let (current, other) = read_compact_headers(settings.get("env"));
    let previous = settings.get("_9routerCompactRestore").cloned();
    if current.is_empty() && previous.is_none() {
        return;
    }
    if let Some(env_obj) = settings.get_mut("env").and_then(Value::as_object_mut) {
        if !other.is_empty() {
            env_obj.insert("ANTHROPIC_CUSTOM_HEADERS".into(), json!(other));
        } else {
            env_obj.remove("ANTHROPIC_CUSTOM_HEADERS");
        }
    }
    let Some(prev_val) = previous else {
        return;
    };
    let prev_obj = prev_val.as_object();
    if settings
        .get("env")
        .and_then(|e| e.get("CLAUDE_CODE_GATEWAY_HINT_HEADERS"))
        .and_then(Value::as_str)
        == Some("1")
    {
        if let Some(env_obj) = settings.get_mut("env").and_then(Value::as_object_mut) {
            if let Some(h) = prev_obj
                .and_then(|p| p.get("hints"))
                .and_then(Value::as_str)
            {
                env_obj.insert("CLAUDE_CODE_GATEWAY_HINT_HEADERS".into(), json!(h));
            } else {
                env_obj.remove("CLAUDE_CODE_GATEWAY_HINT_HEADERS");
            }
        }
    }
    if settings.get("precomputeCompactionEnabled") == Some(&Value::Bool(false)) {
        if let Some(p) = prev_obj
            .and_then(|p| p.get("precompute"))
            .and_then(Value::as_bool)
        {
            settings.insert("precomputeCompactionEnabled".into(), Value::Bool(p));
        } else {
            settings.remove("precomputeCompactionEnabled");
        }
    }
    settings.remove("_9routerCompactRestore");
}

async fn check_claude_installed() -> bool {
    if check_binary_in_path("claude", true).await {
        return true;
    }
    match get_claude_settings_path() {
        Ok(path) => path_exists(&path).await,
        Err(_) => false,
    }
}

async fn write_claude_json_mcp(enable_exa: bool) -> Result<(), String> {
    let file_path = get_claude_json_path()?;
    let mut data = match read_json_strict(&file_path).await {
        Ok(Some(Value::Object(map))) => map,
        Ok(Some(_)) | Ok(None) => Map::new(),
        Err(e) => return Err(e.to_string()),
    };

    if enable_exa {
        let mut mcp = data
            .get("mcpServers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        mcp.insert(
            "exa".into(),
            json!({
                "type": EXA_TRANSPORT,
                "url": EXA_URL,
            }),
        );
        data.insert("mcpServers".into(), Value::Object(mcp));
    } else if let Some(mcp) = data.get_mut("mcpServers").and_then(Value::as_object_mut) {
        mcp.remove("exa");
        if mcp.is_empty() {
            data.remove("mcpServers");
        }
    }

    write_json_pretty(&file_path, &Value::Object(data)).await
}

/// Core GET payload for `claude-settings` (also called by `all-statuses`).
pub async fn get_status_value() -> Result<Value, String> {
    let is_installed = check_claude_installed().await;
    if !is_installed {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Claude CLI is not installed",
        }));
    }

    let settings_path = get_claude_settings_path()?;
    let settings = read_json_tolerant(&settings_path).await;
    let has_9router = is_truthy(
        settings
            .as_ref()
            .and_then(|s| s.get("env"))
            .and_then(|e| e.get("ANTHROPIC_BASE_URL")),
    );
    let claude_json = read_json_tolerant(&get_claude_json_path()?).await;
    let exa_mcp_enabled = is_truthy(
        claude_json
            .as_ref()
            .and_then(|c| c.get("mcpServers"))
            .and_then(|m| m.get("exa")),
    );
    let (compact_model, _) = read_compact_headers(settings.as_ref().and_then(|s| s.get("env")));

    Ok(json!({
        "installed": true,
        "settings": settings,
        "compactModel": compact_model,
        "has9Router": has_9router,
        "exaMcpEnabled": exa_mcp_enabled,
        "settingsPath": settings_path.to_string_lossy(),
    }))
}

/// `GET /api/cli-tools/claude-settings`
pub async fn get() -> Response {
    match get_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking claude settings");
            json_response(
                500,
                &json!({ "error": "Failed to check claude settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/claude-settings`
pub async fn post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let Some(mut env_in) = body.get("env").and_then(Value::as_object).cloned() else {
            return Ok(json_response(
                400,
                &json!({ "error": "Invalid env object" }),
                &[],
            ));
        };

        let compact_model_opt: Option<String> = match body.get("compactModel") {
            None => None,
            Some(Value::String(s)) if s.is_empty() => Some(String::new()),
            Some(Value::String(s)) if is_valid_claude_compact_model(s) => Some(s.clone()),
            Some(_) => {
                return Ok(json_response(
                    400,
                    &json!({ "error": "Invalid compact model" }),
                    &[],
                ));
            }
        };

        let settings_path = get_claude_settings_path()?;
        if let Some(parent) = settings_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }

        let current_settings = match read_json_strict(&settings_path).await {
            Ok(Some(Value::Object(map))) => map,
            Ok(Some(_)) | Ok(None) => Map::new(),
            Err(e) => return Err(e.to_string()),
        };

        if let Some(base_url) = non_empty_str(env_in.get("ANTHROPIC_BASE_URL")).map(str::to_string)
        {
            env_in.insert("ANTHROPIC_BASE_URL".into(), json!(ensure_v1(&base_url)));
        }

        // Keep an existing token; only add when absent — Reset clears it.
        if is_truthy(
            current_settings
                .get("env")
                .and_then(|e| e.get("ANTHROPIC_AUTH_TOKEN")),
        ) {
            env_in.remove("ANTHROPIC_AUTH_TOKEN");
        }

        let mut merged_env = current_settings
            .get("env")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for (k, v) in env_in {
            merged_env.insert(k, v);
        }

        if let Some(win) = body.get("autoCompactWindow").filter(|v| is_truthy(Some(v))) {
            merged_env.insert(
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW".into(),
                json!(value_to_js_string(win)),
            );
        } else {
            merged_env.remove("CLAUDE_CODE_AUTO_COMPACT_WINDOW");
        }

        let mut new_settings = current_settings;
        new_settings.insert("hasCompletedOnboarding".into(), json!(true));
        new_settings.insert("env".into(), Value::Object(merged_env));

        if let Some(cm) = compact_model_opt {
            set_compact_model(&mut new_settings, cm.trim());
        }

        write_json_pretty(&settings_path, &Value::Object(new_settings)).await?;
        write_claude_json_mcp(is_truthy(body.get("exaMcpEnabled"))).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Settings updated successfully",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating claude settings");
            json_response(
                500,
                &json!({ "error": "Failed to update claude settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/claude-settings`
pub async fn delete() -> Response {
    let result: Result<Response, String> = async {
        let settings_path = get_claude_settings_path()?;
        let mut current_settings = match read_json_strict(&settings_path).await {
            Ok(Some(Value::Object(map))) => map,
            Ok(Some(_)) => Map::new(),
            Ok(None) => {
                return Ok(json_response(
                    200,
                    &json!({
                        "success": true,
                        "message": "No settings file to reset",
                    }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        if current_settings.get("env").is_some_and(Value::is_object) {
            set_compact_model(&mut current_settings, "");
            if let Some(env_obj) = current_settings
                .get_mut("env")
                .and_then(Value::as_object_mut)
            {
                for key in RESET_ENV_KEYS {
                    env_obj.remove(*key);
                }
                if env_obj.is_empty() {
                    current_settings.remove("env");
                }
            }
        }

        write_claude_json_mcp(false).await?;
        write_json_pretty(&settings_path, &Value::Object(current_settings)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Settings reset successfully",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting claude settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset claude settings" }),
                &[],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_model_validation_and_roundtrip() {
        assert!(is_valid_claude_compact_model("cc/claude-haiku-4-5"));
        assert!(is_valid_claude_compact_model("cc/claude-sonnet-4-6[1m]"));
        assert!(!is_valid_claude_compact_model("[1m]"));
        assert!(!is_valid_claude_compact_model("bad,model"));
        assert!(!is_valid_claude_compact_model("bad\nmodel"));

        let mut settings = match json!({
            "precomputeCompactionEnabled": true,
            "env": {
                "ANTHROPIC_CUSTOM_HEADERS": "x-other: 1",
                "CLAUDE_CODE_GATEWAY_HINT_HEADERS": "0"
            }
        }) {
            Value::Object(m) => m,
            _ => unreachable!(),
        };

        set_compact_model(&mut settings, "cc/claude-haiku-4-5");
        assert_eq!(settings["precomputeCompactionEnabled"], false);
        assert_eq!(settings["env"]["CLAUDE_CODE_GATEWAY_HINT_HEADERS"], "1");
        assert_eq!(
            settings["env"]["ANTHROPIC_CUSTOM_HEADERS"],
            "x-other: 1\nx-9router-compact-model: cc/claude-haiku-4-5"
        );
        assert_eq!(
            read_compact_headers(settings.get("env")).0,
            "cc/claude-haiku-4-5"
        );

        // Clearing restores previous values
        set_compact_model(&mut settings, "");
        assert_eq!(settings["precomputeCompactionEnabled"], true);
        assert_eq!(settings["env"]["CLAUDE_CODE_GATEWAY_HINT_HEADERS"], "0");
        assert_eq!(settings["env"]["ANTHROPIC_CUSTOM_HEADERS"], "x-other: 1");
        assert!(settings.get("_9routerCompactRestore").is_none());
    }
}

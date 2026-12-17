//! Codex CLI settings (`codex-settings`) and profiles (`codex-profiles`) routes
//! (reference: `src/app/api/cli-tools/codex-settings/route.js`,
//! `src/app/api/cli-tools/codex-profiles/route.js`).

use super::common::{
    check_binary_in_path, ensure_v1, home_dir, non_empty_str, path_exists, write_json_pretty,
};
use super::toml_codec::{delete_nested_section, parse_toml, set_nested_section, stringify_toml};
use crate::error::json_response;
use axum::body::Bytes;
use axum::response::Response;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::LazyLock;

fn get_codex_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".codex"))
}

fn get_codex_config_path() -> Result<PathBuf, String> {
    Ok(get_codex_dir()?.join("config.toml"))
}

fn get_codex_auth_path() -> Result<PathBuf, String> {
    Ok(get_codex_dir()?.join("auth.json"))
}

async fn check_codex_installed() -> bool {
    if check_binary_in_path("codex", true).await {
        return true;
    }
    match get_codex_config_path() {
        Ok(path) => path_exists(&path).await,
        Err(_) => false,
    }
}

fn has_9router_config(config: Option<&str>) -> bool {
    let Some(c) = config else {
        return false;
    };
    c.contains("model_provider = \"9router\"") || c.contains("[model_providers.9router]")
}

/// Core GET payload for `codex-settings` (also called by `all-statuses`).
pub async fn get_status_value() -> Result<Value, String> {
    if !check_codex_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Codex CLI is not installed",
        }));
    }

    let config_path = get_codex_config_path()?;
    let config = match tokio::fs::read_to_string(&config_path).await {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.to_string()),
    };

    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": has_9router_config(config.as_deref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

/// `GET /api/cli-tools/codex-settings`
pub async fn settings_get() -> Response {
    match get_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking codex settings");
            json_response(
                500,
                &json!({ "error": "Failed to check codex settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/codex-settings`
pub async fn settings_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = non_empty_str(body.get("apiKey"));
        let model = non_empty_str(body.get("model"));
        let subagent_model = non_empty_str(body.get("subagentModel"));

        let (Some(base_url), Some(api_key), Some(model)) = (base_url, api_key, model) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl, apiKey and model are required" }),
                &[],
            ));
        };

        let codex_dir = get_codex_dir()?;
        let config_path = get_codex_config_path()?;
        tokio::fs::create_dir_all(&codex_dir)
            .await
            .map_err(|e| e.to_string())?;

        let mut parsed = match tokio::fs::read_to_string(&config_path).await {
            Ok(existing) => parse_toml(&existing).unwrap_or_default(),
            Err(_) => Map::new(),
        };

        parsed.insert("model".into(), json!(model));
        parsed.insert("model_provider".into(), json!("9router"));

        let normalized_base_url = ensure_v1(base_url);
        set_nested_section(
            &mut parsed,
            "model_providers.9router",
            json!({
                "name": "9Router",
                "base_url": normalized_base_url,
                "wire_api": "responses",
                "http_headers": {
                    "Authorization": format!("Bearer {api_key}")
                }
            }),
        );

        delete_nested_section(&mut parsed, "agents.subagent");
        set_nested_section(
            &mut parsed,
            "agents.default_subagent_model",
            json!(subagent_model.unwrap_or(model)),
        );

        let content = stringify_toml(&parsed);
        tokio::fs::write(&config_path, content)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Codex settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating codex settings");
            json_response(
                500,
                &json!({ "error": "Failed to update codex settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/codex-settings`
pub async fn settings_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = get_codex_config_path()?;
        let existing_config = match tokio::fs::read_to_string(&config_path).await {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json_response(
                    200,
                    &json!({
                        "success": true,
                        "message": "No config file to reset",
                    }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        let mut parsed = parse_toml(&existing_config)?;
        if parsed.get("model_provider").and_then(Value::as_str) == Some("9router") {
            parsed.remove("model");
            parsed.remove("model_provider");
        }
        delete_nested_section(&mut parsed, "model_providers.9router");
        delete_nested_section(&mut parsed, "agents.default_subagent_model");
        delete_nested_section(&mut parsed, "agents.subagent");

        tokio::fs::write(&config_path, stringify_toml(&parsed))
            .await
            .map_err(|e| e.to_string())?;

        // Best-effort cleanup of OPENAI_API_KEY / auth_mode from auth.json
        if let Ok(auth_path) = get_codex_auth_path() {
            if let Ok(existing_auth) = tokio::fs::read_to_string(&auth_path).await {
                if let Ok(Value::Object(mut auth_data)) =
                    serde_json::from_str::<Value>(&existing_auth)
                {
                    auth_data.remove("OPENAI_API_KEY");
                    auth_data.remove("auth_mode");
                    if auth_data.is_empty() {
                        let _ = tokio::fs::remove_file(&auth_path).await;
                    } else {
                        let _ = write_json_pretty(&auth_path, &Value::Object(auth_data)).await;
                    }
                }
            }
        }

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "9Router settings removed successfully",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting codex settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset codex settings" }),
                &[],
            )
        }
    }
}

// ── Codex Profiles (`/api/cli-tools/codex-profiles`) ─────────────────────────

pub fn is_valid_profile_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.eq_ignore_ascii_case("config")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn is_valid_profile_model(model: &str) -> bool {
    !model.trim().is_empty()
        && model.len() <= 256
        && !model.contains('\r')
        && !model.contains('\n')
        && !model.contains('"')
}

fn parse_profile_model(content: &str) -> String {
    static DOUBLE_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?m)^\s*model\s*=\s*"([^"\n]+)""#).ok());
    static SINGLE_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?m)^\s*model\s*=\s*'([^'"\n]+)'"#).ok());
    if let Some(caps) = DOUBLE_RE.as_ref().and_then(|re| re.captures(content)) {
        if let Some(m) = caps.get(1) {
            return m.as_str().to_string();
        }
    }
    if let Some(caps) = SINGLE_RE.as_ref().and_then(|re| re.captures(content)) {
        if let Some(m) = caps.get(1) {
            return m.as_str().to_string();
        }
    }
    String::new()
}

/// `GET /api/cli-tools/codex-profiles`
pub async fn profiles_get() -> Response {
    let result: Result<Response, String> = async {
        let codex_dir = get_codex_dir()?;
        let mut rd = match tokio::fs::read_dir(&codex_dir).await {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json_response(200, &json!({ "profiles": [] }), &[]));
            }
            Err(e) => return Err(e.to_string()),
        };

        let mut entries: Vec<(String, String)> = Vec::new();
        while let Some(entry) = rd.next_entry().await.map_err(|e| e.to_string())? {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.ends_with(".config.toml") && file_name != "config.toml" {
                let name = file_name
                    .strip_suffix(".config.toml")
                    .unwrap_or(&file_name)
                    .to_string();
                let model = tokio::fs::read_to_string(entry.path())
                    .await
                    .ok()
                    .map(|c| parse_profile_model(&c))
                    .unwrap_or_default();
                entries.push((name, model));
            }
        }

        entries.sort_by(|a, b| a.0.cmp(&b.0));
        let profiles: Vec<Value> = entries
            .into_iter()
            .map(|(name, model)| {
                json!({
                    "name": name,
                    "model": model,
                    "command": format!("codex -p {name}"),
                })
            })
            .collect();

        Ok(json_response(200, &json!({ "profiles": profiles }), &[]))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error reading codex profiles");
            json_response(500, &json!({ "error": "Failed to read profiles" }), &[])
        }
    }
}

/// `POST /api/cli-tools/codex-profiles`
pub async fn profiles_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let clean_name = body
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if !is_valid_profile_name(&clean_name) {
            return Ok(json_response(
                400,
                &json!({ "error": "Profile name can only contain alphanumeric characters, dashes, underscores and cannot be 'config'" }),
                &[],
            ));
        }

        let clean_model = body
            .get("model")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if !is_valid_profile_model(&clean_model) {
            return Ok(json_response(
                400,
                &json!({ "error": "Invalid model name" }),
                &[],
            ));
        }

        let codex_dir = get_codex_dir()?;
        tokio::fs::create_dir_all(&codex_dir)
            .await
            .map_err(|e| e.to_string())?;

        let file_path = codex_dir.join(format!("{clean_name}.config.toml"));
        let content = format!(
            "# codex -p {clean_name}\nmodel = \"{clean_model}\"\nmodel_provider = \"9router\"\n"
        );
        tokio::fs::write(&file_path, content)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "profile": {
                    "name": clean_name,
                    "model": clean_model,
                    "command": format!("codex -p {clean_name}"),
                },
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error saving codex profile");
            json_response(500, &json!({ "error": "Failed to save profile" }), &[])
        }
    }
}

/// `DELETE /api/cli-tools/codex-profiles`
pub async fn profiles_delete(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let clean_name = body
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();

        if !is_valid_profile_name(&clean_name) {
            return Ok(json_response(
                400,
                &json!({ "error": "Invalid profile name" }),
                &[],
            ));
        }

        let file_path = get_codex_dir()?.join(format!("{clean_name}.config.toml"));
        match tokio::fs::remove_file(&file_path).await {
            Ok(()) => Ok(json_response(
                200,
                &json!({
                    "success": true,
                    "message": format!("Profile {clean_name} deleted"),
                }),
                &[],
            )),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json_response(
                404,
                &json!({ "error": "Profile not found" }),
                &[],
            )),
            Err(e) => Err(e.to_string()),
        }
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error deleting codex profile");
            json_response(500, &json!({ "error": "Failed to delete profile" }), &[])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_profile_validation_and_parse() {
        assert!(is_valid_profile_name("claude"));
        assert!(is_valid_profile_name("my_profile-2"));
        assert!(!is_valid_profile_name("config"));
        assert!(!is_valid_profile_name("CONFIG"));
        assert!(!is_valid_profile_name("../evil"));
        assert!(!is_valid_profile_name(""));

        assert!(is_valid_profile_model("anthropic/claude-3-7-sonnet"));
        assert!(!is_valid_profile_model("bad\"quote"));
        assert!(!is_valid_profile_model("bad\nline"));

        let toml = "# codex -p claude\nmodel = \"anthropic/claude-3-7-sonnet\"\nmodel_provider = \"9router\"\n";
        assert_eq!(parse_profile_model(toml), "anthropic/claude-3-7-sonnet");
    }
}

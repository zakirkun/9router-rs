//! Remaining host CLI tool settings routes:
//! - `cline-settings` (`GET`/`POST`/`DELETE`)
//! - `kilo-settings` (`GET`/`POST`/`DELETE`)
//! - `copilot-settings` (`GET`/`POST`/`DELETE`)
//! - `deepseek-tui-settings` (`GET`/`POST`/`DELETE`)
//! - `devin-settings` (`GET` only)
//! - `jcode-settings` (`GET`/`POST`/`DELETE`)
//! - `pi-settings` (`GET`/`POST`/`DELETE`)
//! - `omp-settings` (`GET`/`POST`/`DELETE`)
//! - `crush-settings` (`GET`/`POST`/`DELETE`)
//! - `forge-settings` (`GET`/`POST`/`DELETE`)
//! - `smelt-settings` (`GET`/`POST`/`DELETE`)
//! - `codewhale-settings` (`GET`/`POST`/`DELETE`)

use super::common::{
    check_binary_in_path, ensure_v1, home_dir, is_truthy, non_empty_str, path_exists,
    read_json_object_tolerant, read_json_tolerant, resolve_cli_api_key, strip_v1,
    write_json_pretty,
};
use super::toml_codec::{parse_flat_toml, parse_toml, stringify_toml};
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;
use tokio::process::Command;

fn xdg_config_home() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg));
        }
    }
    Ok(home_dir()?.join(".config"))
}

// ══════════════════════════════════════════════════════════════════════════════
// 1. Cline (`/api/cli-tools/cline-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn cline_data_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".cline").join("data"))
}

fn cline_global_state_path() -> Result<PathBuf, String> {
    Ok(cline_data_dir()?.join("globalState.json"))
}

fn cline_secrets_path() -> Result<PathBuf, String> {
    Ok(cline_data_dir()?.join("secrets.json"))
}

async fn check_cline_installed() -> bool {
    if check_binary_in_path("cline", true).await {
        return true;
    }
    match cline_global_state_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn cline_has_9router(gs: Option<&Map<String, Value>>) -> bool {
    let Some(gs) = gs else {
        return false;
    };
    let is_openai = gs.get("actModeApiProvider").and_then(Value::as_str) == Some("openai")
        || gs.get("planModeApiProvider").and_then(Value::as_str) == Some("openai");
    let base_url = gs
        .get("openAiBaseUrl")
        .and_then(Value::as_str)
        .unwrap_or("");
    is_openai
        && (base_url.contains("localhost")
            || base_url.contains("127.0.0.1")
            || base_url.contains("9router"))
}

pub async fn cline_status_value() -> Result<Value, String> {
    if !check_cline_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Cline CLI is not installed",
        }));
    }
    let gs_path = cline_global_state_path()?;
    let gs = read_json_object_tolerant(&gs_path).await;
    let mut settings_obj = Map::new();
    if let Some(ref map) = gs {
        for key in [
            "actModeApiProvider",
            "planModeApiProvider",
            "openAiBaseUrl",
            "openAiModelId",
        ] {
            if let Some(v) = map.get(key) {
                settings_obj.insert(key.to_string(), v.clone());
            }
        }
    }
    Ok(json!({
        "installed": true,
        "settings": Value::Object(settings_obj),
        "has9Router": cline_has_9router(gs.as_ref()),
        "globalStatePath": gs_path.to_string_lossy(),
    }))
}

pub async fn cline_get() -> Response {
    match cline_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking cline settings");
            json_response(
                500,
                &json!({ "error": "Failed to check cline settings" }),
                &[],
            )
        }
    }
}

pub async fn cline_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let (Some(base_url), Some(api_key), Some(model)) = (
            non_empty_str(body.get("baseUrl")),
            non_empty_str(body.get("apiKey")),
            non_empty_str(body.get("model")),
        ) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl, apiKey and model are required" }),
                &[],
            ));
        };

        let data_dir = cline_data_dir()?;
        tokio::fs::create_dir_all(&data_dir)
            .await
            .map_err(|e| e.to_string())?;

        // Cline expects base WITHOUT /v1
        let normalized_base_url = strip_v1(base_url);
        let gs_path = cline_global_state_path()?;
        let mut gs = read_json_object_tolerant(&gs_path)
            .await
            .unwrap_or_default();
        gs.insert("actModeApiProvider".into(), json!("openai"));
        gs.insert("planModeApiProvider".into(), json!("openai"));
        gs.insert("openAiBaseUrl".into(), json!(normalized_base_url));
        gs.insert("openAiModelId".into(), json!(model));
        gs.insert("planModeOpenAiModelId".into(), json!(model));
        write_json_pretty(&gs_path, &Value::Object(gs)).await?;

        let secrets_path = cline_secrets_path()?;
        let mut secrets = read_json_object_tolerant(&secrets_path)
            .await
            .unwrap_or_default();
        secrets.insert("openAiApiKey".into(), json!(api_key));
        write_json_pretty(&secrets_path, &Value::Object(secrets)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Cline settings applied successfully!",
                "globalStatePath": gs_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating cline settings");
            json_response(
                500,
                &json!({ "error": "Failed to update cline settings" }),
                &[],
            )
        }
    }
}

pub async fn cline_delete() -> Response {
    let result: Result<Response, String> = async {
        let gs_path = cline_global_state_path()?;
        let Some(mut gs) = read_json_object_tolerant(&gs_path).await else {
            return Ok(json_response(
                200,
                &json!({ "success": true, "message": "No settings file to reset" }),
                &[],
            ));
        };

        if gs.get("actModeApiProvider").and_then(Value::as_str) == Some("openai") {
            gs.remove("openAiBaseUrl");
            gs.remove("openAiModelId");
            gs.remove("planModeOpenAiModelId");
            gs.insert("actModeApiProvider".into(), json!("cline"));
            gs.insert("planModeApiProvider".into(), json!("cline"));
        }
        write_json_pretty(&gs_path, &Value::Object(gs)).await?;

        let secrets_path = cline_secrets_path()?;
        let mut secrets = read_json_object_tolerant(&secrets_path)
            .await
            .unwrap_or_default();
        secrets.remove("openAiApiKey");
        write_json_pretty(&secrets_path, &Value::Object(secrets)).await?;

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router settings removed from Cline" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting cline settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset cline settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 2. Kilo Code (`/api/cli-tools/kilo-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn kilo_data_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".local").join("share").join("kilo"))
}

fn kilo_auth_path() -> Result<PathBuf, String> {
    Ok(kilo_data_dir()?.join("auth.json"))
}

fn kilo_vscode_settings_path() -> Result<PathBuf, String> {
    Ok(home_dir()?
        .join(".config")
        .join("Code")
        .join("User")
        .join("settings.json"))
}

async fn check_kilo_installed() -> bool {
    if check_binary_in_path("kilo", true).await {
        return true;
    }
    match kilo_auth_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn kilo_has_9router(auth: Option<&Map<String, Value>>) -> bool {
    let Some(auth) = auth else {
        return false;
    };
    let Some(entry) = auth
        .get("openai-compatible")
        .or_else(|| auth.get("9router"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    let base_url = entry
        .get("baseUrl")
        .or_else(|| entry.get("baseURL"))
        .and_then(Value::as_str)
        .unwrap_or("");
    base_url.contains("localhost") || base_url.contains("127.0.0.1") || base_url.contains("9router")
}

pub async fn kilo_status_value() -> Result<Value, String> {
    if !check_kilo_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Kilo Code CLI is not installed",
        }));
    }
    let auth_path = kilo_auth_path()?;
    let auth = read_json_object_tolerant(&auth_path).await;
    let auth_keys: Vec<Value> = auth
        .as_ref()
        .map(|m| m.keys().map(|k| json!(k)).collect())
        .unwrap_or_default();

    Ok(json!({
        "installed": true,
        "settings": { "auth": auth_keys },
        "has9Router": kilo_has_9router(auth.as_ref()),
        "authPath": auth_path.to_string_lossy(),
    }))
}

pub async fn kilo_get() -> Response {
    match kilo_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking kilo settings");
            json_response(
                500,
                &json!({ "error": "Failed to check kilo settings" }),
                &[],
            )
        }
    }
}

pub async fn kilo_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let (Some(base_url), Some(api_key), Some(model)) = (
            non_empty_str(body.get("baseUrl")),
            non_empty_str(body.get("apiKey")),
            non_empty_str(body.get("model")),
        ) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl, apiKey and model are required" }),
                &[],
            ));
        };

        tokio::fs::create_dir_all(kilo_data_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let normalized_base_url = ensure_v1(base_url);
        let auth_path = kilo_auth_path()?;
        let mut auth = read_json_object_tolerant(&auth_path)
            .await
            .unwrap_or_default();
        auth.insert(
            "openai-compatible".into(),
            json!({
                "type": "api-key",
                "apiKey": api_key,
                "baseUrl": normalized_base_url,
                "model": model,
            }),
        );
        write_json_pretty(&auth_path, &Value::Object(auth)).await?;

        // Best-effort VS Code settings update
        if let Ok(vscode_path) = kilo_vscode_settings_path() {
            let mut vscode = read_json_object_tolerant(&vscode_path)
                .await
                .unwrap_or_default();
            vscode.insert(
                "kilocode.customProvider".into(),
                json!({
                    "name": "9Router",
                    "baseURL": normalized_base_url,
                    "apiKey": api_key,
                }),
            );
            vscode.insert("kilocode.defaultModel".into(), json!(model));
            let _ = write_json_pretty(&vscode_path, &Value::Object(vscode)).await;
        }

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Kilo Code settings applied successfully!",
                "authPath": auth_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating kilo settings");
            json_response(
                500,
                &json!({ "error": "Failed to update kilo settings" }),
                &[],
            )
        }
    }
}

pub async fn kilo_delete() -> Response {
    let result: Result<Response, String> = async {
        let auth_path = kilo_auth_path()?;
        let Some(mut auth) = read_json_object_tolerant(&auth_path).await else {
            return Ok(json_response(
                200,
                &json!({ "success": true, "message": "No settings file to reset" }),
                &[],
            ));
        };
        auth.remove("openai-compatible");
        auth.remove("9router");
        write_json_pretty(&auth_path, &Value::Object(auth)).await?;

        if let Ok(vscode_path) = kilo_vscode_settings_path() {
            if let Some(mut vscode) = read_json_object_tolerant(&vscode_path).await {
                vscode.remove("kilocode.customProvider");
                vscode.remove("kilocode.defaultModel");
                let _ = write_json_pretty(&vscode_path, &Value::Object(vscode)).await;
            }
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router settings removed from Kilo Code" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting kilo settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset kilo settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 3. GitHub Copilot (`/api/cli-tools/copilot-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn copilot_config_path() -> Result<PathBuf, String> {
    let home = home_dir()?;
    #[cfg(windows)]
    {
        let base = std::env::var("APPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or(home);
        Ok(base
            .join("Code")
            .join("User")
            .join("chatLanguageModels.json"))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(home
            .join("Library")
            .join("Application Support")
            .join("Code")
            .join("User")
            .join("chatLanguageModels.json"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        Ok(home
            .join(".config")
            .join("Code")
            .join("User")
            .join("chatLanguageModels.json"))
    }
}

pub async fn copilot_get() -> Response {
    let result: Result<Response, String> = async {
        let config_path = copilot_config_path()?;
        let config = read_json_tolerant(&config_path).await;
        let entry = config.as_ref().and_then(Value::as_array).and_then(|arr| {
            arr.iter()
                .find(|e| e.get("name").and_then(Value::as_str) == Some("9Router"))
        });
        let has_9router = entry.is_some();
        let first_model = entry
            .and_then(|e| e.get("models"))
            .and_then(Value::as_array)
            .and_then(|arr| arr.first());
        let current_model = first_model
            .and_then(|m| non_empty_str(m.get("id")))
            .map(|s| json!(s))
            .unwrap_or(Value::Null);
        let current_url = first_model
            .and_then(|m| non_empty_str(m.get("url")))
            .map(|s| json!(s))
            .unwrap_or(Value::Null);

        Ok(json_response(
            200,
            &json!({
                "installed": true,
                "config": config,
                "has9Router": has_9router,
                "configPath": config_path.to_string_lossy(),
                "currentModel": current_model,
                "currentUrl": current_url,
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error checking copilot settings");
            json_response(
                500,
                &json!({ "error": "Failed to check copilot settings" }),
                &[],
            )
        }
    }
}

pub async fn copilot_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let models = body.get("models").and_then(Value::as_array);
        let (Some(base_url), Some(models)) = (base_url, models) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and models are required" }),
                &[],
            ));
        };
        if models.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and models are required" }),
                &[],
            ));
        }

        let config_path = copilot_config_path()?;
        if let Some(parent) = config_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }

        let mut config: Vec<Value> = match tokio::fs::read_to_string(&config_path).await {
            Ok(existing) => serde_json::from_str::<Value>(&existing)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        let endpoint_url = format!("{base_url}/chat/completions#models.ai.azure.com");
        let key_to_use =
            resolve_cli_api_key(&state, body.get("apiKey").and_then(Value::as_str)).await;

        let model_entries: Vec<Value> = models
            .iter()
            .map(|id| {
                json!({
                    "id": id,
                    "name": id,
                    "url": endpoint_url,
                    "toolCalling": true,
                    "vision": false,
                    "maxInputTokens": 128000,
                    "maxOutputTokens": 16000,
                })
            })
            .collect();

        let new_entry = json!({
            "name": "9Router",
            "vendor": "azure",
            "apiKey": key_to_use,
            "models": model_entries,
        });

        if let Some(idx) = config
            .iter()
            .position(|e| e.get("name").and_then(Value::as_str) == Some("9Router"))
        {
            config[idx] = new_entry;
        } else {
            config.push(new_entry);
        }

        write_json_pretty(&config_path, &Value::Array(config)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Copilot settings applied! Reload VS Code to take effect.",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating copilot settings");
            json_response(
                500,
                &json!({ "error": "Failed to update copilot settings" }),
                &[],
            )
        }
    }
}

pub async fn copilot_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = copilot_config_path()?;
        let existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        let parsed: Value = serde_json::from_str(&existing).map_err(|e| e.to_string())?;
        let mut config: Vec<Value> = parsed.as_array().cloned().unwrap_or_default();
        config.retain(|e| e.get("name").and_then(Value::as_str) != Some("9Router"));

        write_json_pretty(&config_path, &Value::Array(config)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "9Router removed from Copilot config",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting copilot settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset copilot settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 4. DeepSeek TUI (`/api/cli-tools/deepseek-tui-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn deepseek_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".deepseek"))
}

fn deepseek_config_path() -> Result<PathBuf, String> {
    Ok(deepseek_dir()?.join("config.toml"))
}

async fn check_deepseek_installed() -> bool {
    if check_binary_in_path("deepseek", false).await {
        return true;
    }
    match deepseek_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn deepseek_has_9router(config: &Map<String, Value>) -> bool {
    static LOCAL_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"localhost|127\.0\.0\.1|0\.0\.0\.0").ok());
    if config.get("provider").and_then(Value::as_str) != Some("openai") {
        return false;
    }
    let Some(base_url) = config
        .get("providers.openai")
        .and_then(|s| s.get("base_url"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    LOCAL_RE.as_ref().is_some_and(|re| re.is_match(base_url))
}

pub async fn deepseek_tui_status_value() -> Result<Value, String> {
    if !check_deepseek_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "DeepSeek TUI is not installed",
        }));
    }
    let config_path = deepseek_config_path()?;
    let toml = match tokio::fs::read_to_string(&config_path).await {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let config = parse_flat_toml(&toml);
    let has_9router = deepseek_has_9router(&config);

    Ok(json!({
        "installed": true,
        "settings": Value::Object(config),
        "has9Router": has_9router,
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn deepseek_tui_get() -> Response {
    match deepseek_tui_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking deepseek-tui settings");
            json_response(
                500,
                &json!({ "error": "Failed to check deepseek-tui settings" }),
                &[],
            )
        }
    }
}

pub async fn deepseek_tui_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let (Some(base_url), Some(model)) = (
            non_empty_str(body.get("baseUrl")),
            non_empty_str(body.get("model")),
        ) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        };

        tokio::fs::create_dir_all(deepseek_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let normalized = ensure_v1(base_url);
        let resolved_key =
            resolve_cli_api_key(&state, body.get("apiKey").and_then(Value::as_str)).await;
        let content = format!(
            "provider = \"openai\"\n\n[providers.openai]\nbase_url = \"{normalized}\"\napi_key = \"{resolved_key}\"\nmodel = \"{model}\"\n"
        );
        let config_path = deepseek_config_path()?;
        tokio::fs::write(&config_path, content)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "DeepSeek TUI settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating deepseek-tui settings");
            json_response(
                500,
                &json!({ "error": "Failed to update deepseek-tui settings" }),
                &[],
            )
        }
    }
}

pub async fn deepseek_tui_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = deepseek_config_path()?;
        if !path_exists(&config_path).await {
            return Ok(json_response(
                200,
                &json!({ "success": true, "message": "No config file to reset" }),
                &[],
            ));
        }
        tokio::fs::write(&config_path, "provider = \"deepseek\"\n")
            .await
            .map_err(|e| e.to_string())?;
        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9router config reset to DeepSeek defaults" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting deepseek-tui settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset deepseek-tui settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 5. Devin CLI (`GET /api/cli-tools/devin-settings` ONLY)
// ══════════════════════════════════════════════════════════════════════════════

fn candidate_devin_paths() -> Vec<PathBuf> {
    let Ok(home) = home_dir() else {
        return Vec::new();
    };
    #[cfg(windows)]
    {
        let local_app = std::env::var("LOCALAPPDATA")
            .ok()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Local"));
        vec![
            local_app
                .join("devin")
                .join("cli")
                .join("bin")
                .join("devin.exe"),
            home.join(".local").join("bin").join("devin.exe"),
            home.join("scoop").join("shims").join("devin.exe"),
            local_app.join("Programs").join("devin").join("devin.exe"),
        ]
    }
    #[cfg(not(windows))]
    {
        vec![
            home.join(".local")
                .join("share")
                .join("devin")
                .join("bin")
                .join("devin"),
            home.join(".devin").join("bin").join("devin"),
            home.join(".local").join("bin").join("devin"),
            PathBuf::from("/opt/homebrew/bin/devin"),
            PathBuf::from("/usr/local/bin/devin"),
            PathBuf::from("/usr/bin/devin"),
        ]
    }
}

async fn check_devin_installed() -> (bool, Option<String>) {
    if check_binary_in_path("devin", false).await {
        return (true, Some("path".to_string()));
    }
    for candidate in candidate_devin_paths() {
        if path_exists(&candidate).await {
            return (true, Some(candidate.to_string_lossy().to_string()));
        }
    }
    (false, None)
}

async fn read_devin_version() -> Option<String> {
    let mut cmd = Command::new("devin");
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(0x0800_0000);
    }
    let output = tokio::time::timeout(Duration::from_secs(5), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .trim()
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub async fn devin_status_value() -> Result<Value, String> {
    let (installed, source) = check_devin_installed().await;
    if !installed {
        return Ok(json!({
            "installed": false,
            "message": "Devin CLI is not installed. Install it from https://cli.devin.ai and run `devin auth login`.",
            "installUrl": "https://cli.devin.ai",
        }));
    }
    let version = read_devin_version().await;
    Ok(json!({
        "installed": true,
        "source": source,
        "version": version,
        "message": "Devin CLI detected. Make sure `devin auth login` has been run.",
    }))
}

pub async fn devin_get() -> Response {
    match devin_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking devin settings");
            json_response(
                500,
                &json!({ "error": "Failed to check devin settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 6. jcode (`/api/cli-tools/jcode-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn jcode_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".jcode"))
}

fn jcode_config_path() -> Result<PathBuf, String> {
    Ok(jcode_dir()?.join("config.toml"))
}

fn jcode_provider_env_path() -> Result<PathBuf, String> {
    Ok(xdg_config_home()?
        .join("jcode")
        .join("provider-9router.env"))
}

async fn check_jcode_installed() -> bool {
    if check_binary_in_path("jcode", false).await {
        return true;
    }
    match jcode_dir() {
        Ok(d) => path_exists(&d).await,
        Err(_) => false,
    }
}

async fn read_jcode_config() -> Map<String, Value> {
    let default = || {
        let mut m = Map::new();
        m.insert("providers".into(), json!({}));
        m
    };
    let Ok(path) = jcode_config_path() else {
        return default();
    };
    match tokio::fs::read_to_string(&path).await {
        Ok(content) => parse_toml(&content).unwrap_or_else(|_| default()),
        Err(_) => default(),
    }
}

fn jcode_has_9router(config: &Map<String, Value>) -> bool {
    let Some(providers) = config.get("providers").and_then(Value::as_object) else {
        return false;
    };
    if is_truthy(providers.get("9router")) {
        return true;
    }
    providers.values().any(|p| {
        p.get("base_url")
            .and_then(Value::as_str)
            .is_some_and(|u| u.contains("localhost:20128"))
    })
}

async fn read_jcode_provider_env() -> Map<String, Value> {
    let mut env = Map::new();
    let Ok(path) = jcode_provider_env_path() else {
        return env;
    };
    let Ok(content) = tokio::fs::read_to_string(&path).await else {
        return env;
    };
    for line in content.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((raw_k, raw_v)) = trimmed.split_once('=') {
            let key = raw_k.trim();
            if key.is_empty() {
                continue;
            }
            let mut val = raw_v.trim();
            if val.len() >= 2
                && ((val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\'')))
            {
                val = &val[1..val.len() - 1];
            }
            env.insert(key.to_string(), json!(val));
        }
    }
    env
}

async fn write_jcode_provider_env(env: &Map<String, Value>) -> Result<(), String> {
    let path = jcode_provider_env_path()?;
    let mut content = String::from("# jcode provider environment variables\n");
    for (k, v) in env {
        let val = v.as_str().unwrap_or("");
        content.push_str(&format!("{k}=\"{val}\"\n"));
    }
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| e.to_string())
}

pub async fn jcode_status_value() -> Result<Value, String> {
    if !check_jcode_installed().await {
        return Ok(json!({
            "installed": false,
            "message": "jcode not installed. Install via: curl -fsSL https://raw.githubusercontent.com/1jehuang/jcode/master/scripts/install.sh | bash",
        }));
    }
    let config = read_jcode_config().await;
    let has_9router = jcode_has_9router(&config);
    Ok(json!({
        "installed": true,
        "config": Value::Object(config),
        "has9Router": has_9router,
        "configPath": jcode_config_path()?.to_string_lossy(),
    }))
}

pub async fn jcode_get() -> Response {
    match jcode_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": e }), &[]),
    }
}

pub async fn jcode_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let (Some(base_url), Some(api_key)) = (
            non_empty_str(body.get("baseUrl")),
            non_empty_str(body.get("apiKey")),
        ) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and apiKey are required" }),
                &[],
            ));
        };

        let normalized_base_url = ensure_v1(base_url);
        let default_model = body
            .get("models")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("cc/claude-opus-4-7");

        let mut config = read_jcode_config().await;
        let providers = config
            .entry("providers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !providers.is_object() {
            *providers = Value::Object(Map::new());
        }
        if let Some(p_obj) = providers.as_object_mut() {
            p_obj.insert(
                "9router".into(),
                json!({
                    "type": "openai-compatible",
                    "base_url": normalized_base_url,
                    "auth": "bearer",
                    "api_key_env": "JCODE_9ROUTER_API_KEY",
                    "env_file": "provider-9router.env",
                    "default_model": default_model,
                    "requires_api_key": true,
                }),
            );
        }

        tokio::fs::create_dir_all(jcode_dir()?)
            .await
            .map_err(|e| e.to_string())?;
        let cfg_path = jcode_config_path()?;
        tokio::fs::write(&cfg_path, stringify_toml(&config))
            .await
            .map_err(|e| e.to_string())?;

        let env_path = jcode_provider_env_path()?;
        if let Some(parent) = env_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let mut env = read_jcode_provider_env().await;
        env.insert("JCODE_9ROUTER_API_KEY".into(), json!(api_key));
        write_jcode_provider_env(&env).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "jcode configured successfully. Use: jcode --provider-profile 9router",
                "configPath": cfg_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error configuring jcode");
            json_response(500, &json!({ "error": e }), &[])
        }
    }
}

pub async fn jcode_delete() -> Response {
    let result: Result<Response, String> = async {
        let mut config = read_jcode_config().await;
        let Some(providers) = config.get_mut("providers").and_then(Value::as_object_mut) else {
            return Ok(json_response(
                200,
                &json!({ "success": true, "message": "No configuration to remove" }),
                &[],
            ));
        };
        providers.remove("9router");

        let cfg_path = jcode_config_path()?;
        tokio::fs::write(&cfg_path, stringify_toml(&config))
            .await
            .map_err(|e| e.to_string())?;

        let mut env = read_jcode_provider_env().await;
        env.remove("JCODE_9ROUTER_API_KEY");
        write_jcode_provider_env(&env).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "9router configuration removed from jcode",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error removing jcode configuration");
            json_response(500, &json!({ "error": e }), &[])
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 7. Pi (`/api/cli-tools/pi-settings` + `src/shared/utils/piModels.js`)
// ══════════════════════════════════════════════════════════════════════════════

const PI_ALL_THINKING_LEVELS: &[&str] =
    &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
const PI_INPUT_VALUES: &[&str] = &["text", "image"];

/// `sanitizePiInput(input)` from `src/shared/utils/piModels.js`.
pub fn sanitize_pi_input(val: Option<&Value>) -> Option<Vec<Value>> {
    let arr = val?.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            if PI_INPUT_VALUES.contains(&s) && seen.insert(s) {
                out.push(json!(s));
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// `sanitizePiThinkingLevelMap(map)` from `src/shared/utils/piModels.js`.
pub fn sanitize_pi_thinking_level_map(val: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = val?.as_object()?;
    let mut clean = Map::new();
    for &level in PI_ALL_THINKING_LEVELS {
        if let Some(v) = obj.get(level) {
            if v.is_string() || v.is_null() {
                clean.insert(level.to_string(), v.clone());
            }
        }
    }
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

/// `sanitizePiModelCaps(raw)` from `src/shared/utils/piModels.js`.
pub fn sanitize_pi_model_caps(raw: &Map<String, Value>) -> Map<String, Value> {
    let mut clean = Map::new();
    if let Some(input) = sanitize_pi_input(raw.get("input")) {
        clean.insert("input".into(), Value::Array(input));
    }
    if let Some(Value::Bool(b)) = raw.get("reasoning") {
        clean.insert("reasoning".into(), Value::Bool(*b));
    }
    if let Some(map) = sanitize_pi_thinking_level_map(raw.get("thinkingLevelMap")) {
        clean.insert("thinkingLevelMap".into(), Value::Object(map));
    }
    clean
}

fn sanitize_pi_cap(v: Option<&Value>, fallback: i64, max: i64) -> Value {
    let parsed = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    if let Some(n) = parsed {
        if n.is_finite() && n > 0.0 && n <= (max as f64) {
            if n.fract() == 0.0 {
                return json!(n as i64);
            }
            return json!(n);
        }
    }
    json!(fallback)
}

async fn resolve_pi_models_json_path() -> Result<PathBuf, String> {
    let home = home_dir()?;
    let agent_path = home.join(".pi").join("agent").join("models.json");
    let root_path = home.join(".pi").join("models.json");
    if path_exists(&agent_path).await {
        return Ok(agent_path);
    }
    if path_exists(&root_path).await {
        return Ok(root_path);
    }
    Ok(agent_path)
}

async fn check_pi_installed() -> bool {
    if check_binary_in_path("pi", false).await {
        return true;
    }
    let Ok(home) = home_dir() else {
        return false;
    };
    if path_exists(&home.join(".pi").join("agent").join("models.json")).await {
        return true;
    }
    path_exists(&home.join(".pi").join("models.json")).await
}

fn pi_has_9router(settings: Option<&Value>) -> bool {
    let Some(providers) = settings
        .and_then(|s| s.get("providers"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if non_empty_str(providers.get("9router").and_then(|p| p.get("baseUrl"))).is_some() {
        return true;
    }
    providers.values().any(|prov| {
        prov.get("baseUrl")
            .and_then(Value::as_str)
            .is_some_and(|u| u.contains("20128"))
    })
}

pub async fn pi_status_value() -> Result<Value, String> {
    if !check_pi_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Pi CLI is not installed",
        }));
    }
    let config_path = resolve_pi_models_json_path().await?;
    let config = match tokio::fs::read_to_string(&config_path).await {
        Ok(s) => serde_json::from_str::<Value>(&s).ok(),
        Err(_) => None,
    };
    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": pi_has_9router(config.as_ref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn pi_get() -> Response {
    match pi_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn pi_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };
        let api_key = non_empty_str(raw_body.get("apiKey"));
        let model = non_empty_str(raw_body.get("model"));

        let config_path = resolve_pi_models_json_path().await?;
        if let Some(parent) = config_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }

        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let existing_provider = existing
            .get("providers")
            .and_then(|p| p.get("9router"))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let mut prev_models: HashMap<String, Map<String, Value>> = HashMap::new();
        if let Some(arr) = existing_provider.get("models").and_then(Value::as_array) {
            for entry in arr {
                match entry {
                    Value::String(s) if !s.is_empty() => {
                        let mut m = Map::new();
                        m.insert("id".into(), json!(s));
                        prev_models.insert(s.clone(), m);
                    }
                    Value::Object(obj) => {
                        if let Some(id) = non_empty_str(obj.get("id")) {
                            prev_models.insert(id.to_string(), obj.clone());
                        }
                    }
                    _ => {}
                }
            }
        }

        let with_defaults = |m: Map<String, Value>| -> Value {
            let id = m
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("provider/model-id")
                .to_string();
            let prev = prev_models.get(&id).cloned().unwrap_or_default();

            let mut merged = prev.clone();
            for (k, v) in &m {
                merged.insert(k.clone(), v.clone());
            }

            let m_name = non_empty_str(m.get("name"));
            let prev_name = non_empty_str(prev.get("name"));
            let final_name = match m_name {
                Some(n) if n != id => n.to_string(),
                _ => prev_name.unwrap_or(&id).to_string(),
            };

            let cw_input = m
                .get("contextWindow")
                .filter(|v| !v.is_null())
                .or_else(|| prev.get("contextWindow"));
            let mt_input = m
                .get("maxTokens")
                .filter(|v| !v.is_null())
                .or_else(|| prev.get("maxTokens"));

            let mut next = merged.clone();
            next.insert("name".into(), json!(final_name));
            next.insert(
                "contextWindow".into(),
                sanitize_pi_cap(cw_input, 200_000, 2_000_000),
            );
            next.insert(
                "maxTokens".into(),
                sanitize_pi_cap(mt_input, 64_000, 200_000),
            );
            next.remove("input");
            next.remove("reasoning");
            next.remove("thinkingLevelMap");
            for (k, v) in sanitize_pi_model_caps(&merged) {
                next.insert(k, v);
            }
            Value::Object(next)
        };

        let model_list: Vec<Value> = match raw_body.get("models").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .map(|item| match item {
                    Value::String(s) => {
                        let mut m = Map::new();
                        m.insert("id".into(), json!(s));
                        with_defaults(m)
                    }
                    Value::Object(o) => {
                        let mut m = o.clone();
                        if non_empty_str(m.get("id")).is_none() {
                            m.insert("id".into(), json!("provider/model-id"));
                        }
                        with_defaults(m)
                    }
                    _ => {
                        let mut m = Map::new();
                        m.insert("id".into(), json!("provider/model-id"));
                        with_defaults(m)
                    }
                })
                .collect(),
            _ => {
                let mut m = Map::new();
                m.insert("id".into(), json!(model.unwrap_or("provider/model-id")));
                vec![with_defaults(m)]
            }
        };

        let resolved_key = if let Some(k) = api_key {
            k.to_string()
        } else if let Some(prev_k) = non_empty_str(existing_provider.get("apiKey")) {
            prev_k.to_string()
        } else {
            resolve_cli_api_key(&state, None).await
        };

        let mut next_provider = existing_provider.clone();
        next_provider.insert("baseUrl".into(), json!(ensure_v1(base_url)));
        next_provider.insert("apiKey".into(), json!(resolved_key));
        let api_val = non_empty_str(existing_provider.get("api"))
            .unwrap_or("openai-completions")
            .to_string();
        next_provider.insert("api".into(), json!(api_val));
        next_provider.insert("models".into(), Value::Array(model_list));

        let providers = existing
            .entry("providers".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if !providers.is_object() {
            *providers = Value::Object(Map::new());
        }
        if let Some(p_obj) = providers.as_object_mut() {
            p_obj.insert("9router".into(), Value::Object(next_provider));
        }

        write_json_pretty(&config_path, &Value::Object(existing)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Pi settings applied! Use /model in Pi to select the 9Router model.",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn pi_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = resolve_pi_models_json_path().await?;
        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(m)) => m,
                _ => {
                    return Ok(json_response(
                        200,
                        &json!({ "success": true, "message": "No config file to reset" }),
                        &[],
                    ));
                }
            },
            Err(_) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
        };

        let mut modified = false;
        let remove_providers =
            if let Some(providers) = existing.get_mut("providers").and_then(Value::as_object_mut) {
                if providers.remove("9router").is_some() {
                    modified = true;
                }
                providers.is_empty()
            } else {
                false
            };
        if modified {
            if remove_providers {
                existing.remove("providers");
            }
            write_json_pretty(&config_path, &Value::Object(existing)).await?;
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router removed from Pi" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 8. Oh My Pi (`/api/cli-tools/omp-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn omp_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".omp").join("agent"))
}

fn omp_db_path() -> Result<PathBuf, String> {
    Ok(omp_dir()?.join("agent.db"))
}

fn omp_models_yml_path() -> Result<PathBuf, String> {
    Ok(omp_dir()?.join("models.yml"))
}

async fn check_omp_installed() -> bool {
    if check_binary_in_path("omp", false).await {
        return true;
    }
    if let Ok(db) = omp_db_path() {
        if path_exists(&db).await {
            return true;
        }
    }
    if let Ok(yml) = omp_models_yml_path() {
        if path_exists(&yml).await {
            return true;
        }
    }
    false
}

fn build_omp_provider_yaml(base_url: &str, api_key: &str) -> String {
    let normalized = ensure_v1(base_url);
    format!(
        "  9router:\n    baseUrl: {normalized}\n    apiKey: {api_key}\n    api: openai-completions\n    authHeader: true\n    disableStrictTools: true\n    discovery:\n      type: proxy"
    )
}

/// Remove the `9router:` provider block from `models.yml` while keeping all other providers intact.
pub fn remove_omp_9router_block(content: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut skipping_indent: Option<usize> = None;

    for raw_line in content.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
        let trimmed = line.trim();

        if let Some(base_indent) = skipping_indent {
            if trimmed.is_empty() || indent > base_indent {
                continue;
            }
            skipping_indent = None;
        }

        if trimmed == "9router:" || trimmed.starts_with("9router:") {
            skipping_indent = Some(indent);
            continue;
        }

        out.push(line);
    }

    let joined = out.join("\n");
    if content.ends_with('\n') && !joined.ends_with('\n') && !joined.is_empty() {
        format!("{joined}\n")
    } else {
        joined
    }
}

pub async fn omp_status_value() -> Result<Value, String> {
    if !check_omp_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Oh My Pi is not installed",
        }));
    }
    let yml_path = omp_models_yml_path()?;
    let yml_content = tokio::fs::read_to_string(&yml_path)
        .await
        .unwrap_or_default();
    let has_9router = yml_content.contains("9router:") || yml_content.contains("localhost:20128");

    Ok(json!({
        "installed": true,
        "has9Router": has_9router,
        "configPath": yml_path.to_string_lossy(),
    }))
}

pub async fn omp_get() -> Response {
    match omp_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn omp_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };

        let resolved_key =
            resolve_cli_api_key(&state, raw_body.get("apiKey").and_then(Value::as_str)).await;

        tokio::fs::create_dir_all(omp_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let yml_path = omp_models_yml_path()?;
        let existing_yml = tokio::fs::read_to_string(&yml_path)
            .await
            .unwrap_or_default();
        let cleaned = remove_omp_9router_block(&existing_yml);
        let provider_block = build_omp_provider_yaml(base_url, &resolved_key);

        let next_yml = if cleaned.trim().is_empty() {
            format!("providers:\n{provider_block}\n")
        } else if cleaned.contains("providers:") {
            cleaned.replacen("providers:", &format!("providers:\n{provider_block}"), 1)
        } else {
            format!("{}\n\nproviders:\n{provider_block}\n", cleaned.trim())
        };

        tokio::fs::write(&yml_path, next_yml)
            .await
            .map_err(|e| e.to_string())?;

        // Best-effort update to agent.db (non-critical: models.yml is primary)
        if let Ok(db_path) = omp_db_path() {
            if path_exists(&db_path).await {
                let key_clone = resolved_key.clone();
                let url_clone = base_url.to_string();
                let _ = tokio::task::spawn_blocking(move || {
                    let flags = rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE;
                    if let Ok(conn) = rusqlite::Connection::open_with_flags(&db_path, flags) {
                        let now = chrono::Utc::now().timestamp();
                        let data = json!({ "apiKey": key_clone, "baseUrl": url_clone }).to_string();
                        let _ = conn.execute(
                            "DELETE FROM auth_credentials WHERE provider = ?1",
                            ["9router"],
                        );
                        let _ = conn.execute(
                            "INSERT INTO auth_credentials (provider, credential_type, data, disabled_cause, identity_key, created_at, updated_at) VALUES (?1, ?2, ?3, NULL, NULL, ?4, ?5)",
                            rusqlite::params!["9router", "api_key", data, now, now],
                        );
                    }
                })
                .await;
            }
        }

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Oh My Pi settings applied! Run 'omp' and all 9Router models appear under 9router in /model.",
                "configPath": yml_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn omp_delete() -> Response {
    let result: Result<Response, String> = async {
        let yml_path = omp_models_yml_path()?;
        let existing_yml = tokio::fs::read_to_string(&yml_path)
            .await
            .unwrap_or_default();
        let cleaned = remove_omp_9router_block(&existing_yml);

        if cleaned.trim() == "providers:" {
            let _ = tokio::fs::remove_file(&yml_path).await;
        } else if path_exists(&yml_path).await {
            tokio::fs::write(&yml_path, cleaned)
                .await
                .map_err(|e| e.to_string())?;
        }

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "9Router removed from Oh My Pi",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 9. Crush (`/api/cli-tools/crush-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn crush_config_path() -> Result<PathBuf, String> {
    Ok(xdg_config_home()?.join("crush").join("crush.json"))
}

async fn check_crush_installed() -> bool {
    if check_binary_in_path("crush", false).await {
        return true;
    }
    match crush_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn crush_has_9router(settings: Option<&Value>) -> bool {
    let Some(providers) = settings
        .and_then(|s| s.get("providers"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if non_empty_str(providers.get("9router").and_then(|p| p.get("base_url"))).is_some() {
        return true;
    }
    providers.values().any(|prov| {
        prov.get("base_url")
            .and_then(Value::as_str)
            .is_some_and(|u| u.contains("20128"))
    })
}

pub async fn crush_status_value() -> Result<Value, String> {
    if !check_crush_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Crush CLI is not installed",
        }));
    }
    let config_path = crush_config_path()?;
    let config = match tokio::fs::read_to_string(&config_path).await {
        Ok(s) => serde_json::from_str::<Value>(&s).ok(),
        Err(_) => None,
    };
    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": crush_has_9router(config.as_ref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn crush_get() -> Response {
    match crush_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn crush_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };

        let config_path = crush_config_path()?;
        if let Some(parent) = config_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }

        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let normalized = ensure_v1(base_url);
        let model_id = non_empty_str(raw_body.get("model")).unwrap_or("provider/model-id");
        let resolved_key =
            resolve_cli_api_key(&state, raw_body.get("apiKey").and_then(Value::as_str)).await;

        let providers = existing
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
                    "base_url": normalized,
                    "api_key": resolved_key,
                    "models": [
                        {
                            "id": model_id,
                            "name": model_id,
                            "context_window": 128000,
                        }
                    ]
                }),
            );
        }

        write_json_pretty(&config_path, &Value::Object(existing)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Crush settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn crush_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = crush_config_path()?;
        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(m)) => m,
                _ => {
                    return Ok(json_response(
                        200,
                        &json!({ "success": true, "message": "No config file to reset" }),
                        &[],
                    ));
                }
            },
            Err(_) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
        };

        let mut modified = false;
        let remove_providers =
            if let Some(providers) = existing.get_mut("providers").and_then(Value::as_object_mut) {
                if providers.remove("9router").is_some() {
                    modified = true;
                }
                providers.is_empty()
            } else {
                false
            };
        if modified {
            if remove_providers {
                existing.remove("providers");
            }
            write_json_pretty(&config_path, &Value::Object(existing)).await?;
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router removed from Crush" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 10. ForgeCode (`/api/cli-tools/forge-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn forge_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".forge"))
}

fn forge_config_path() -> Result<PathBuf, String> {
    Ok(forge_dir()?.join("config.toml"))
}

async fn check_forge_installed() -> bool {
    if check_binary_in_path("forge", false).await {
        return true;
    }
    match forge_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn toml_has_9router(content: Option<&str>) -> bool {
    let Some(c) = content else {
        return false;
    };
    c.contains("managed by 9Router") || c.contains("localhost:20128")
}

pub async fn forge_status_value() -> Result<Value, String> {
    if !check_forge_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "ForgeCode CLI is not installed",
        }));
    }
    let config_path = forge_config_path()?;
    let content = tokio::fs::read_to_string(&config_path).await.ok();
    let config = content
        .as_deref()
        .and_then(|c| parse_toml(c).ok())
        .map(Value::Object);

    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": toml_has_9router(content.as_deref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn forge_get() -> Response {
    match forge_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn forge_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };

        let config_path = forge_config_path()?;
        tokio::fs::create_dir_all(forge_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => parse_toml(&raw).unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let normalized = ensure_v1(base_url);
        let resolved_key =
            resolve_cli_api_key(&state, raw_body.get("apiKey").and_then(Value::as_str)).await;
        let model = non_empty_str(raw_body.get("model")).unwrap_or("provider/model-id");

        // Exact key order matching forge-settings/route.js: api_key, base_url, model
        existing.insert(
            "openai".into(),
            json!({
                "api_key": resolved_key,
                "base_url": normalized,
                "model": model,
            }),
        );

        let content = format!(
            "# Forge config — managed by 9Router\n\n{}",
            stringify_toml(&existing)
        );
        tokio::fs::write(&config_path, content)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "ForgeCode settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn forge_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = forge_config_path()?;
        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => match parse_toml(&raw) {
                Ok(m) => m,
                Err(_) => {
                    return Ok(json_response(
                        200,
                        &json!({ "success": true, "message": "No config file to reset" }),
                        &[],
                    ));
                }
            },
            Err(_) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
        };

        existing.remove("openai");
        if existing.is_empty() {
            let _ = tokio::fs::remove_file(&config_path).await;
        } else {
            tokio::fs::write(&config_path, stringify_toml(&existing))
                .await
                .map_err(|e| e.to_string())?;
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router removed from ForgeCode" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 11. Smelt (`/api/cli-tools/smelt-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn smelt_config_path() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".smelt").join("config.json"))
}

async fn check_smelt_installed() -> bool {
    if check_binary_in_path("smelt", false).await {
        return true;
    }
    match smelt_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn smelt_has_9router(settings: Option<&Value>) -> bool {
    let Some(s) = settings else {
        return false;
    };
    if s.get("_managedBy").and_then(Value::as_str) == Some("9router") {
        return true;
    }
    s.get("baseUrl")
        .and_then(Value::as_str)
        .is_some_and(|u| !u.is_empty() && u.contains("20128"))
}

pub async fn smelt_status_value() -> Result<Value, String> {
    if !check_smelt_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "Smelt CLI is not installed",
        }));
    }
    let config_path = smelt_config_path()?;
    let config = match tokio::fs::read_to_string(&config_path).await {
        Ok(s) => serde_json::from_str::<Value>(&s).ok(),
        Err(_) => None,
    };
    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": smelt_has_9router(config.as_ref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn smelt_get() -> Response {
    match smelt_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn smelt_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };

        let config_path = smelt_config_path()?;
        if let Some(parent) = config_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }

        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let normalized = ensure_v1(base_url);
        let resolved_key =
            resolve_cli_api_key(&state, raw_body.get("apiKey").and_then(Value::as_str)).await;
        let model = non_empty_str(raw_body.get("model"))
            .or_else(|| non_empty_str(existing.get("model")))
            .unwrap_or("provider/model-id")
            .to_string();

        existing.insert("baseUrl".into(), json!(normalized));
        existing.insert("apiKey".into(), json!(resolved_key));
        existing.insert("model".into(), json!(model));
        existing.insert("_managedBy".into(), json!("9router"));

        write_json_pretty(&config_path, &Value::Object(existing)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Smelt settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn smelt_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = smelt_config_path()?;
        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(m)) => m,
                _ => {
                    return Ok(json_response(
                        200,
                        &json!({ "success": true, "message": "No config file to reset" }),
                        &[],
                    ));
                }
            },
            Err(_) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
        };

        existing.remove("baseUrl");
        existing.remove("apiKey");
        existing.remove("model");
        existing.remove("_managedBy");

        if existing.is_empty() {
            let _ = tokio::fs::remove_file(&config_path).await;
        } else {
            write_json_pretty(&config_path, &Value::Object(existing)).await?;
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "Smelt 9Router settings removed" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// 12. CodeWhale (`/api/cli-tools/codewhale-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn codewhale_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".codewhale"))
}

fn codewhale_config_path() -> Result<PathBuf, String> {
    Ok(codewhale_dir()?.join("config.toml"))
}

async fn check_codewhale_installed() -> bool {
    if check_binary_in_path("codewhale", false).await {
        return true;
    }
    match codewhale_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

pub async fn codewhale_status_value() -> Result<Value, String> {
    if !check_codewhale_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "CodeWhale CLI is not installed",
        }));
    }
    let config_path = codewhale_config_path()?;
    let content = tokio::fs::read_to_string(&config_path).await.ok();
    let config = content
        .as_deref()
        .and_then(|c| parse_toml(c).ok())
        .map(Value::Object);

    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": toml_has_9router(content.as_deref()),
        "configPath": config_path.to_string_lossy(),
    }))
}

pub async fn codewhale_get() -> Response {
    match codewhale_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn codewhale_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let raw_body: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(_) => {
            return json_response(
                400,
                &json!({ "error": { "message": "Invalid JSON body" } }),
                &[],
            );
        }
    };

    let result: Result<Response, String> = async {
        let Some(base_url) = non_empty_str(raw_body.get("baseUrl")) else {
            return Ok(json_response(
                400,
                &json!({ "error": { "message": "baseUrl is required" } }),
                &[],
            ));
        };

        let config_path = codewhale_config_path()?;
        tokio::fs::create_dir_all(codewhale_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => parse_toml(&raw).unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let normalized = ensure_v1(base_url);
        let resolved_key =
            resolve_cli_api_key(&state, raw_body.get("apiKey").and_then(Value::as_str)).await;
        let model = non_empty_str(raw_body.get("model")).unwrap_or("provider/model-id");

        // Exact key order matching codewhale-settings/route.js: base_url, api_key, model
        existing.insert(
            "openai".into(),
            json!({
                "base_url": normalized,
                "api_key": resolved_key,
                "model": model,
            }),
        );

        let content = format!(
            "# CodeWhale config — managed by 9Router\n\n{}",
            stringify_toml(&existing)
        );
        tokio::fs::write(&config_path, content)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "CodeWhale settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

pub async fn codewhale_delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = codewhale_config_path()?;
        let mut existing = match tokio::fs::read_to_string(&config_path).await {
            Ok(raw) => match parse_toml(&raw) {
                Ok(m) => m,
                Err(_) => {
                    return Ok(json_response(
                        200,
                        &json!({ "success": true, "message": "No config file to reset" }),
                        &[],
                    ));
                }
            },
            Err(_) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
        };

        existing.remove("openai");
        if existing.is_empty() {
            let _ = tokio::fs::remove_file(&config_path).await;
        } else {
            tokio::fs::write(&config_path, stringify_toml(&existing))
                .await
                .map_err(|e| e.to_string())?;
        }

        Ok(json_response(
            200,
            &json!({ "success": true, "message": "9Router removed from CodeWhale" }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => json_response(500, &json!({ "error": { "message": e } }), &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pi_sanitizers_match_reference_tests() {
        assert_eq!(
            sanitize_pi_input(Some(&json!(["text", "image", "video", "text"]))),
            Some(vec![json!("text"), json!("image")])
        );
        assert_eq!(sanitize_pi_input(Some(&json!(["video"]))), None);
        assert_eq!(sanitize_pi_input(Some(&json!("text"))), None);

        let clean_map = sanitize_pi_thinking_level_map(Some(&json!({
            "off": null,
            "minimal": "minimal",
            "low": 3,
            "xhigh": "xhigh",
            "unknownLevel": "nope",
            "high": { "nested": true }
        })))
        .unwrap();
        assert_eq!(
            Value::Object(clean_map),
            json!({ "off": null, "minimal": "minimal", "xhigh": "xhigh" })
        );
        assert!(sanitize_pi_thinking_level_map(Some(&json!({ "bogus": 1 }))).is_none());
        assert!(sanitize_pi_thinking_level_map(Some(&json!([]))).is_none());

        let caps_empty = sanitize_pi_model_caps(
            json!({
                "contextWindow": 400000,
                "input": ["video", "audio"],
                "reasoning": "yes",
                "thinkingLevelMap": { "bogus": 1, "high": {} }
            })
            .as_object()
            .unwrap(),
        );
        assert!(caps_empty.is_empty());

        let caps_clear = sanitize_pi_model_caps(
            json!({ "input": ["text"], "reasoning": false, "thinkingLevelMap": null })
                .as_object()
                .unwrap(),
        );
        assert_eq!(
            Value::Object(caps_clear),
            json!({ "input": ["text"], "reasoning": false })
        );
    }

    #[test]
    fn omp_yaml_removal_preserves_siblings() {
        let sample = "providers:\n  9router:\n    baseUrl: http://localhost:20128/v1\n    discovery:\n      type: proxy\n  other:\n    baseUrl: https://example.com\n";
        let cleaned = remove_omp_9router_block(sample);
        assert!(!cleaned.contains("9router:"));
        assert!(cleaned.contains("  other:\n    baseUrl: https://example.com"));

        let only_9router = "providers:\n  9router:\n    baseUrl: http://localhost:20128/v1\n    discovery:\n      type: proxy\n";
        assert_eq!(remove_omp_9router_block(only_9router).trim(), "providers:");
    }
}

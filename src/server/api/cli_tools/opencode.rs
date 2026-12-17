//! OpenCode (`opencode-settings`), OpenClaw (`openclaw-settings`), and
//! Factory Droid (`droid-settings`) CLI settings routes
//! (reference: `src/app/api/cli-tools/opencode-settings/route.js`,
//! `src/app/api/cli-tools/openclaw-settings/route.js`,
//! `src/app/api/cli-tools/droid-settings/route.js`).

use super::common::{
    check_binary_in_path, ensure_v1, home_dir, is_truthy, non_empty_str, path_exists,
    read_json_strict, read_json_tolerant, resolve_cli_api_key, write_json_pretty,
};
use crate::error::json_response;
use crate::registry;
use crate::registry::capabilities::get_thinking_levels;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

// ══════════════════════════════════════════════════════════════════════════════
// OpenCode (`/api/cli-tools/opencode-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn get_opencode_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".config").join("opencode"))
}

fn get_opencode_config_path() -> Result<PathBuf, String> {
    Ok(get_opencode_dir()?.join("opencode.json"))
}

fn resolve_opencode_provider_id(alias: &str) -> String {
    for entry in &registry::registry().entries {
        if entry.ui_alias.as_deref() == Some(alias) {
            return entry.id.clone();
        }
    }
    registry::resolve_provider_alias(alias)
}

/// `buildEffortVariants(fullModelId)` from `opencode-settings/route.js`.
pub fn build_effort_variants(full_model_id: &str) -> Option<Value> {
    let slash = full_model_id.find('/')?;
    if slash == 0 {
        return None;
    }
    let alias = &full_model_id[..slash];
    let model = &full_model_id[slash + 1..];
    let provider_id = resolve_opencode_provider_id(alias);
    let levels = get_thinking_levels(Some(&provider_id), model)?;
    if levels.is_empty() {
        return None;
    }
    let mut map = Map::new();
    for level in levels {
        map.insert(level.clone(), json!({ "reasoningEffort": level }));
    }
    Some(Value::Object(map))
}

async fn check_opencode_installed() -> bool {
    if check_binary_in_path("opencode", true).await {
        return true;
    }
    match get_opencode_config_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

/// Core GET payload for `opencode-settings` (also called by `all-statuses`).
pub async fn opencode_status_value() -> Result<Value, String> {
    if !check_opencode_installed().await {
        return Ok(json!({
            "installed": false,
            "config": null,
            "message": "OpenCode CLI is not installed",
        }));
    }

    let config_path = get_opencode_config_path()?;
    let config = read_json_tolerant(&config_path).await;
    let provider_config = config
        .as_ref()
        .and_then(|c| c.get("provider"))
        .and_then(|p| p.get("9router"));
    let has_9router = is_truthy(provider_config);

    let models: Vec<Value> = provider_config
        .and_then(|p| p.get("models"))
        .and_then(Value::as_object)
        .map(|m| m.keys().map(|k| json!(k)).collect())
        .unwrap_or_default();

    let active_model = config
        .as_ref()
        .and_then(|c| c.get("model"))
        .and_then(Value::as_str)
        .and_then(|m| m.strip_prefix("9router/"))
        .map(|s| json!(s))
        .unwrap_or(Value::Null);

    let base_url = provider_config
        .and_then(|p| p.get("options"))
        .and_then(|o| o.get("baseURL"))
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or(Value::Null);

    Ok(json!({
        "installed": true,
        "config": config,
        "has9Router": has_9router,
        "configPath": config_path.to_string_lossy(),
        "opencode": {
            "models": models,
            "activeModel": active_model,
            "baseURL": base_url,
        },
    }))
}

/// `GET /api/cli-tools/opencode-settings`
pub async fn opencode_get() -> Response {
    match opencode_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking opencode settings");
            json_response(
                500,
                &json!({ "error": "Failed to check opencode settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/opencode-settings`
pub async fn opencode_post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = body.get("apiKey").and_then(Value::as_str);
        let active_model = body.get("activeModel").and_then(Value::as_str);
        let subagent_model = non_empty_str(body.get("subagentModel"));

        let models_array: Vec<Value> = match body.get("models").and_then(Value::as_array) {
            Some(arr) => arr.clone(),
            None => match body.get("model").and_then(Value::as_str) {
                Some(m) => vec![Value::String(m.to_string())],
                None => Vec::new(),
            },
        };

        let Some(base_url) = base_url else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and at least one model are required" }),
                &[],
            ));
        };
        if models_array.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and at least one model are required" }),
                &[],
            ));
        }

        let key_to_use = resolve_cli_api_key(&state, api_key).await;
        let payload = opencode_apply_with_key(
            base_url,
            &key_to_use,
            &models_array,
            active_model,
            subagent_model,
        )
        .await?;

        Ok(json_response(200, &payload, &[]))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error applying opencode settings");
            json_response(500, &json!({ "error": "Failed to apply settings" }), &[])
        }
    }
}

/// Core OpenCode config writer shared by HTTP `POST /api/cli-tools/opencode-settings`
/// and offline `9router connect` CLI subcommand.
pub async fn opencode_apply_with_key(
    base_url: &str,
    key_to_use: &str,
    models_array: &[Value],
    active_model: Option<&str>,
    subagent_model: Option<&str>,
) -> Result<Value, String> {
    let config_dir = get_opencode_dir()?;
    let config_path = get_opencode_config_path()?;
    tokio::fs::create_dir_all(&config_dir)
        .await
        .map_err(|e| e.to_string())?;

    let mut config = match tokio::fs::read_to_string(&config_path).await {
        Ok(existing) => serde_json::from_str::<Value>(&existing)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    };

    let normalized_base_url = ensure_v1(base_url);
    let first_model = models_array.first().and_then(Value::as_str).unwrap_or("");
    let effective_subagent_model = subagent_model.unwrap_or(first_model);

    let providers = config
        .entry("provider".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(Map::new());
    }

    let mut existing_provider = providers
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

    let mut options = existing_provider
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    options.insert("baseURL".into(), json!(normalized_base_url));
    options.insert("apiKey".into(), json!(key_to_use));
    existing_provider.insert("options".into(), Value::Object(options));

    let mut model_map = existing_provider
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    for item in models_array {
        let Some(m) = item.as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let existing_variants = model_map
            .get(m)
            .and_then(|e| e.get("variants"))
            .filter(|v| is_truthy(Some(v)))
            .cloned();
        let variants = existing_variants.or_else(|| build_effort_variants(m));

        let mut entry = Map::new();
        entry.insert("name".into(), json!(m));
        entry.insert(
            "modalities".into(),
            json!({ "input": ["text", "image"], "output": ["text"] }),
        );
        if let Some(v) = variants {
            entry.insert("variants".into(), v);
        }
        model_map.insert(m.to_string(), Value::Object(entry));
    }

    existing_provider.insert("models".into(), Value::Object(model_map));
    if let Some(p_obj) = providers.as_object_mut() {
        p_obj.insert("9router".into(), Value::Object(existing_provider));
    }

    if active_model == Some("") {
        config.insert("model".into(), json!(""));
    } else {
        let final_active = active_model
            .filter(|s| !s.is_empty())
            .or(if first_model.is_empty() {
                None
            } else {
                Some(first_model)
            });
        if let Some(fa) = final_active {
            config.insert("model".into(), json!(format!("9router/{fa}")));
        }
    }

    let agent = config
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
                "model": format!("9router/{effective_subagent_model}"),
            }),
        );
    }

    write_json_pretty(&config_path, &Value::Object(config)).await?;

    Ok(json!({
        "success": true,
        "message": "OpenCode settings applied successfully!",
        "configPath": config_path.to_string_lossy(),
    }))
}

/// `PATCH /api/cli-tools/opencode-settings`
pub async fn opencode_patch(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let clear_active = body.get("clearActiveModel") == Some(&Value::Bool(true));

        let config_path = get_opencode_config_path()?;
        let mut config = match read_json_strict(&config_path).await {
            Ok(Some(Value::Object(m))) => m,
            Ok(Some(_)) => Map::new(),
            Ok(None) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file found" }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        if clear_active
            && config
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.starts_with("9router/"))
        {
            config.insert("model".into(), json!(""));
        }

        write_json_pretty(&config_path, &Value::Object(config)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Settings updated",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error patching opencode settings");
            json_response(500, &json!({ "error": "Failed to patch settings" }), &[])
        }
    }
}

/// `DELETE /api/cli-tools/opencode-settings`
pub async fn opencode_delete(Query(q): Query<HashMap<String, String>>) -> Response {
    let result: Result<Response, String> = async {
        let model_to_remove = q.get("model").filter(|s| !s.is_empty()).cloned();
        let config_path = get_opencode_config_path()?;

        let mut config = match read_json_strict(&config_path).await {
            Ok(Some(Value::Object(m))) => m,
            Ok(Some(_)) => Map::new(),
            Ok(None) => {
                return Ok(json_response(
                    200,
                    &json!({ "success": true, "message": "No config file to reset" }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        let mut removed_single = false;
        if let Some(ref target) = model_to_remove {
            let has_models = config
                .get("provider")
                .and_then(|p| p.get("9router"))
                .and_then(|r| r.get("models"))
                .is_some_and(Value::is_object);

            if has_models {
                removed_single = true;
                let mut now_empty = false;
                let mut first_remaining: Option<String> = None;
                if let Some(models_obj) = config
                    .get_mut("provider")
                    .and_then(|p| p.get_mut("9router"))
                    .and_then(|r| r.get_mut("models"))
                    .and_then(Value::as_object_mut)
                {
                    models_obj.remove(target);
                    if models_obj.is_empty() {
                        now_empty = true;
                    } else {
                        first_remaining = models_obj.keys().next().cloned();
                    }
                }
                if now_empty {
                    if let Some(p_obj) = config.get_mut("provider").and_then(Value::as_object_mut) {
                        p_obj.remove("9router");
                    }
                    if config
                        .get("model")
                        .and_then(Value::as_str)
                        .is_some_and(|m| m.starts_with("9router/"))
                    {
                        config.remove("model");
                    }
                } else if config.get("model").and_then(Value::as_str)
                    == Some(format!("9router/{target}").as_str())
                {
                    if let Some(rem) = first_remaining {
                        config.insert("model".into(), json!(format!("9router/{rem}")));
                    }
                }
            }
        }

        if !removed_single {
            if let Some(p_obj) = config.get_mut("provider").and_then(Value::as_object_mut) {
                p_obj.remove("9router");
            }
            if config
                .get("model")
                .and_then(Value::as_str)
                .is_some_and(|m| m.starts_with("9router/"))
            {
                config.remove("model");
            }
        }

        if config
            .get("agent")
            .and_then(|a| a.get("explorer"))
            .and_then(|e| e.get("model"))
            .and_then(Value::as_str)
            .is_some_and(|m| m.starts_with("9router/"))
        {
            if let Some(agent_obj) = config.get_mut("agent").and_then(Value::as_object_mut) {
                agent_obj.remove("explorer");
                if agent_obj.is_empty() {
                    config.remove("agent");
                }
            }
        }

        write_json_pretty(&config_path, &Value::Object(config)).await?;

        let message = match model_to_remove {
            Some(m) => format!("Model \"{m}\" removed"),
            None => "9Router settings removed from OpenCode".to_string(),
        };

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": message,
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting opencode settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset opencode settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// OpenClaw (`/api/cli-tools/openclaw-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn get_openclaw_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".openclaw"))
}

fn get_openclaw_settings_path() -> Result<PathBuf, String> {
    Ok(get_openclaw_dir()?.join("openclaw.json"))
}

fn resolve_agent_model(m: Option<&Value>) -> String {
    match m {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Object(o)) => o
            .get("primary")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        _ => String::new(),
    }
}

async fn check_openclaw_installed() -> bool {
    if check_binary_in_path("openclaw", true).await {
        return true;
    }
    match get_openclaw_settings_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

async fn read_agent_model(agent_dir: &Path) -> Option<String> {
    let content = tokio::fs::read_to_string(agent_dir.join("models.json"))
        .await
        .ok()?;
    let data: Value = serde_json::from_str(&content).ok()?;
    data.get("providers")
        .and_then(|p| p.get("9router"))
        .and_then(|r| r.get("models"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|m| non_empty_str(m.get("id")))
        .map(str::to_string)
}

async fn write_agent_models(
    agent_dir: &Path,
    model: &str,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<(), String> {
    tokio::fs::create_dir_all(agent_dir)
        .await
        .map_err(|e| e.to_string())?;
    let models_path = agent_dir.join("models.json");
    let mut existing = match tokio::fs::read_to_string(&models_path).await {
        Ok(content) => serde_json::from_str::<Value>(&content)
            .ok()
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default(),
        Err(_) => Map::new(),
    };

    let providers = existing
        .entry("providers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !providers.is_object() {
        *providers = Value::Object(Map::new());
    }
    let display = model
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(model);
    if let Some(p_obj) = providers.as_object_mut() {
        p_obj.insert(
            "9router".into(),
            json!({
                "baseUrl": base_url,
                "apiKey": api_key.filter(|s| !s.is_empty()).unwrap_or("your_api_key"),
                "api": "openai-completions",
                "models": [{ "id": model, "name": display }],
            }),
        );
    }
    write_json_pretty(&models_path, &Value::Object(existing)).await
}

/// Core GET payload for `openclaw-settings` (also called by `all-statuses`).
pub async fn openclaw_status_value() -> Result<Value, String> {
    if !check_openclaw_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Open Claw CLI is not installed",
        }));
    }

    let settings_path = get_openclaw_settings_path()?;
    let settings = read_json_tolerant(&settings_path).await;
    let has_9router = is_truthy(
        settings
            .as_ref()
            .and_then(|s| s.get("models"))
            .and_then(|m| m.get("providers"))
            .and_then(|p| p.get("9router")),
    );

    let agent_list: Vec<Value> = settings
        .as_ref()
        .and_then(|s| s.get("agents"))
        .and_then(|a| a.get("list"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut enriched_agents = Vec::with_capacity(agent_list.len());
    for agent in agent_list {
        let mut obj = agent.as_object().cloned().unwrap_or_default();
        let current_model = match non_empty_str(obj.get("agentDir")) {
            Some(dir) => read_agent_model(Path::new(dir)).await,
            None => None,
        };
        let resolved = resolve_agent_model(obj.get("model"));
        obj.insert("model".into(), json!(resolved));
        obj.insert(
            "currentModel".into(),
            current_model.map(Value::String).unwrap_or(Value::Null),
        );
        enriched_agents.push(Value::Object(obj));
    }

    Ok(json!({
        "installed": true,
        "settings": settings,
        "agents": enriched_agents,
        "has9Router": has_9router,
        "settingsPath": settings_path.to_string_lossy(),
    }))
}

/// `GET /api/cli-tools/openclaw-settings`
pub async fn openclaw_get() -> Response {
    match openclaw_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking openclaw settings");
            json_response(
                500,
                &json!({ "error": "Failed to check openclaw settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/openclaw-settings`
pub async fn openclaw_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = non_empty_str(body.get("apiKey"));
        let model = non_empty_str(body.get("model"));
        let agent_models = body
            .get("agentModels")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();

        let (Some(base_url), Some(model)) = (base_url, model) else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        };

        let openclaw_dir = get_openclaw_dir()?;
        let settings_path = get_openclaw_settings_path()?;
        tokio::fs::create_dir_all(&openclaw_dir)
            .await
            .map_err(|e| e.to_string())?;

        let mut settings = match tokio::fs::read_to_string(&settings_path).await {
            Ok(existing) => serde_json::from_str::<Value>(&existing)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let normalized_base_url = ensure_v1(base_url);
        let full_model_id = format!("9router/{model}");

        // Collect all unique models (default + per-agent) preserving order
        let mut all_model_ids: Vec<String> = vec![model.to_string()];
        let mut seen_models: HashSet<String> = HashSet::from([model.to_string()]);
        for v in agent_models.values() {
            if let Some(m) = v.as_str().filter(|s| !s.is_empty()) {
                if seen_models.insert(m.to_string()) {
                    all_model_ids.push(m.to_string());
                }
            }
        }

        // Ensure nested structure: agents.defaults.model, agents.defaults.models
        {
            let agents = settings
                .entry("agents".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !agents.is_object() {
                *agents = Value::Object(Map::new());
            }
            if let Some(agents_obj) = agents.as_object_mut() {
                let defaults = agents_obj
                    .entry("defaults".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !defaults.is_object() {
                    *defaults = Value::Object(Map::new());
                }
                if let Some(def_obj) = defaults.as_object_mut() {
                    let def_model = def_obj
                        .entry("model".to_string())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if !def_model.is_object() {
                        *def_model = Value::Object(Map::new());
                    }
                    if let Some(dm) = def_model.as_object_mut() {
                        dm.insert("primary".into(), json!(full_model_id));
                    }

                    let def_models = def_obj
                        .entry("models".to_string())
                        .or_insert_with(|| Value::Object(Map::new()));
                    if !def_models.is_object() {
                        *def_models = Value::Object(Map::new());
                    }
                    if let Some(dms) = def_models.as_object_mut() {
                        let old_keys: Vec<String> = dms
                            .keys()
                            .filter(|k| k.starts_with("9router/"))
                            .cloned()
                            .collect();
                        for k in old_keys {
                            dms.remove(&k);
                        }
                        for m in &all_model_ids {
                            dms.insert(format!("9router/{m}"), json!({}));
                        }
                    }
                }

                // Strip old 9router models from agents.list then apply agentModels overrides
                if let Some(Value::Array(list)) = agents_obj.get_mut("list") {
                    for agent in list.iter_mut() {
                        if let Some(a_obj) = agent.as_object_mut() {
                            if resolve_agent_model(a_obj.get("model")).starts_with("9router/") {
                                a_obj.remove("model");
                            }
                            let agent_id = a_obj.get("id").and_then(Value::as_str).unwrap_or("");
                            if let Some(override_m) = non_empty_str(agent_models.get(agent_id)) {
                                a_obj
                                    .insert("model".into(), json!(format!("9router/{override_m}")));
                            }
                        }
                    }
                }
            }
        }

        // Update models.providers["9router"]
        {
            let models_sec = settings
                .entry("models".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if !models_sec.is_object() {
                *models_sec = Value::Object(Map::new());
            }
            if let Some(ms_obj) = models_sec.as_object_mut() {
                let providers = ms_obj
                    .entry("providers".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !providers.is_object() {
                    *providers = Value::Object(Map::new());
                }
                let model_entries: Vec<Value> = all_model_ids
                    .iter()
                    .map(|m| {
                        let display = m
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or(m.as_str());
                        json!({ "id": m, "name": display })
                    })
                    .collect();
                if let Some(p_obj) = providers.as_object_mut() {
                    p_obj.insert(
                        "9router".into(),
                        json!({
                            "baseUrl": normalized_base_url,
                            "apiKey": api_key.unwrap_or("your_api_key"),
                            "api": "openai-completions",
                            "models": model_entries,
                        }),
                    );
                }
            }
        }

        // Write per-agent models.json for agents with agentDir
        let per_agent_writes: Vec<(PathBuf, String)> = settings
            .get("agents")
            .and_then(|a| a.get("list"))
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|agent| {
                        let dir = non_empty_str(agent.get("agentDir"))?;
                        let id = agent.get("id").and_then(Value::as_str).unwrap_or("");
                        let m = non_empty_str(agent_models.get(id)).unwrap_or(model);
                        Some((PathBuf::from(dir), m.to_string()))
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (dir, m) in per_agent_writes {
            write_agent_models(&dir, &m, &normalized_base_url, api_key).await?;
        }

        write_json_pretty(&settings_path, &Value::Object(settings)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Open Claw settings applied successfully!",
                "settingsPath": settings_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating openclaw settings");
            json_response(
                500,
                &json!({ "error": "Failed to update openclaw settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/openclaw-settings`
pub async fn openclaw_delete() -> Response {
    let result: Result<Response, String> = async {
        let settings_path = get_openclaw_settings_path()?;
        let mut settings = match read_json_strict(&settings_path).await {
            Ok(Some(Value::Object(m))) => m,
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

        if let Some(models_sec) = settings.get_mut("models").and_then(Value::as_object_mut) {
            let remove_providers = if let Some(providers) = models_sec
                .get_mut("providers")
                .and_then(Value::as_object_mut)
            {
                providers.remove("9router");
                providers.is_empty()
            } else {
                false
            };
            if remove_providers {
                models_sec.remove("providers");
            }
        }

        if let Some(defaults) = settings
            .get_mut("agents")
            .and_then(|a| a.get_mut("defaults"))
            .and_then(Value::as_object_mut)
        {
            let remove_models =
                if let Some(dms) = defaults.get_mut("models").and_then(Value::as_object_mut) {
                    let keys: Vec<String> = dms
                        .keys()
                        .filter(|k| k.starts_with("9router/"))
                        .cloned()
                        .collect();
                    for k in keys {
                        dms.remove(&k);
                    }
                    dms.is_empty()
                } else {
                    false
                };
            if remove_models {
                defaults.remove("models");
            }

            if let Some(dm) = defaults.get_mut("model").and_then(Value::as_object_mut) {
                if dm
                    .get("primary")
                    .and_then(Value::as_str)
                    .is_some_and(|p| p.starts_with("9router/"))
                {
                    dm.remove("primary");
                }
            }
        }

        write_json_pretty(&settings_path, &Value::Object(settings)).await?;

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
            tracing::warn!(error = %e, "Error resetting openclaw settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset openclaw settings" }),
                &[],
            )
        }
    }
}

// ══════════════════════════════════════════════════════════════════════════════
// Factory Droid (`/api/cli-tools/droid-settings`)
// ══════════════════════════════════════════════════════════════════════════════

fn get_droid_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".factory"))
}

fn get_droid_settings_path() -> Result<PathBuf, String> {
    Ok(get_droid_dir()?.join("settings.json"))
}

async fn check_droid_installed() -> bool {
    if check_binary_in_path("droid", true).await {
        return true;
    }
    match get_droid_settings_path() {
        Ok(p) => path_exists(&p).await,
        Err(_) => false,
    }
}

fn droid_has_9router(settings: Option<&Value>) -> bool {
    settings
        .and_then(|s| s.get("customModels"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|m| {
                m.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.starts_with("custom:9Router"))
            })
        })
}

/// Core GET payload for `droid-settings` (also called by `all-statuses`).
pub async fn droid_status_value() -> Result<Value, String> {
    if !check_droid_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Factory Droid CLI is not installed",
        }));
    }

    let settings_path = get_droid_settings_path()?;
    let settings = read_json_tolerant(&settings_path).await;

    Ok(json!({
        "installed": true,
        "settings": settings,
        "has9Router": droid_has_9router(settings.as_ref()),
        "settingsPath": settings_path.to_string_lossy(),
    }))
}

/// `GET /api/cli-tools/droid-settings`
pub async fn droid_get() -> Response {
    match droid_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking droid settings");
            json_response(
                500,
                &json!({ "error": "Failed to check droid settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/droid-settings`
pub async fn droid_post(body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = non_empty_str(body.get("apiKey")).unwrap_or("your_api_key");
        let active_model = body.get("activeModel").and_then(Value::as_str);

        let models_array: Vec<Value> = match body.get("models").and_then(Value::as_array) {
            Some(arr) => arr.clone(),
            None => match body.get("model").and_then(Value::as_str) {
                Some(m) => vec![Value::String(m.to_string())],
                None => Vec::new(),
            },
        };

        let Some(base_url) = base_url else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and at least one model are required" }),
                &[],
            ));
        };
        if models_array.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and at least one model are required" }),
                &[],
            ));
        }

        let droid_dir = get_droid_dir()?;
        let settings_path = get_droid_settings_path()?;
        tokio::fs::create_dir_all(&droid_dir)
            .await
            .map_err(|e| e.to_string())?;

        let mut settings = match tokio::fs::read_to_string(&settings_path).await {
            Ok(existing) => serde_json::from_str::<Value>(&existing)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
            Err(_) => Map::new(),
        };

        let mut custom_models: Vec<Value> = settings
            .get("customModels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        custom_models.retain(|m| {
            !m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| id.starts_with("custom:9Router"))
        });

        let normalized_base_url = ensure_v1(base_url);

        let default_index: Option<usize> = match active_model {
            Some("") => None,
            Some(am) => {
                let idx = models_array
                    .iter()
                    .position(|v| v.as_str() == Some(am))
                    .unwrap_or(0);
                Some(idx)
            }
            None => Some(0),
        };

        for (i, item) in models_array.iter().enumerate() {
            let Some(m) = item.as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            custom_models.push(json!({
                "model": m,
                "id": format!("custom:9Router-{i}"),
                "index": i,
                "baseUrl": normalized_base_url,
                "apiKey": api_key,
                "displayName": m,
                "maxOutputTokens": 131072,
                "noImageSupport": false,
                "provider": "openai",
            }));
        }

        if let Some(didx) = default_index {
            if didx < custom_models.len() {
                let mut default_entry = custom_models.remove(didx);
                if let Some(obj) = default_entry.as_object_mut() {
                    obj.insert("index".into(), json!(0));
                }
                custom_models.insert(0, default_entry);
                for (i, entry) in custom_models.iter_mut().enumerate() {
                    if let Some(obj) = entry.as_object_mut() {
                        obj.insert("index".into(), json!(i));
                    }
                }
            }
        }

        settings.insert("customModels".into(), Value::Array(custom_models));
        write_json_pretty(&settings_path, &Value::Object(settings)).await?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Factory Droid settings applied successfully!",
                "settingsPath": settings_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating droid settings");
            json_response(
                500,
                &json!({ "error": "Failed to update droid settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/droid-settings`
pub async fn droid_delete() -> Response {
    let result: Result<Response, String> = async {
        let settings_path = get_droid_settings_path()?;
        let mut settings = match read_json_strict(&settings_path).await {
            Ok(Some(Value::Object(m))) => m,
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

        let remove_key = if let Some(Value::Array(arr)) = settings.get_mut("customModels") {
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
            settings.remove("customModels");
        }

        write_json_pretty(&settings_path, &Value::Object(settings)).await?;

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
            tracing::warn!(error = %e, "Error resetting droid settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset droid settings" }),
                &[],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_effort_variants_uses_thinking_levels() {
        let variants = build_effort_variants("cc/claude-haiku-5-5").unwrap();
        let levels = get_thinking_levels(Some("claude"), "claude-haiku-5-5").unwrap();
        let obj = variants.as_object().unwrap();
        let keys: Vec<String> = obj.keys().cloned().collect();
        assert_eq!(keys, levels);
        assert_eq!(obj["high"], json!({ "reasoningEffort": "high" }));
        assert!(build_effort_variants("bare-model-without-slash").is_none());
    }
}

//! Grok Build settings route (`GET` / `POST` / `DELETE /api/cli-tools/grok-build-settings`)
//! and TOML section editor
//! (reference: `src/app/api/cli-tools/grok-build-settings/route.js`,
//! `src/lib/grokBuildConfig.js`).

use super::common::{
    check_binary_in_path, ensure_v1, home_dir, non_empty_str, path_exists, resolve_cli_api_key,
};
use crate::error::json_response;
use crate::registry::capabilities::get_capabilities_for_model;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use regex::{NoExpand, Regex};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

pub const GROK_MAIN_MODEL_SLOT: &str = "9router";
pub const GROK_BUILTIN_DEFAULT: &str = "grok-build";
pub const GROK_SUBAGENT_TYPES: &[&str] = &["general-purpose", "explore", "plan"];

const UNSET_SENTINEL: &str = "__9router_unset__";
const MODELS_SECTION: &str = "models";
const SUBAGENT_MODELS_SECTION: &str = "subagents.models";

static PREV_DEFAULT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?m)^# 9router-prev-default = "([^"]*)"[ \t]*\r?\n?"#).ok());
static MULTI_NL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\n{3,}").ok());

fn prev_subagent_re(sub_type: &str) -> Option<Regex> {
    let esc = regex::escape(sub_type);
    Regex::new(&format!(
        r#"(?m)^# 9router-prev-subagent-{esc} = "([^"]*)"[ \t]*\r?\n?"#
    ))
    .ok()
}

fn model_slot(sub_type: &str) -> String {
    format!("{GROK_MAIN_MODEL_SLOT}-{sub_type}")
}

pub fn get_grok_subagent_slot(sub_type: &str) -> Option<String> {
    if GROK_SUBAGENT_TYPES.contains(&sub_type) {
        Some(model_slot(sub_type))
    } else {
        None
    }
}

fn toml_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

fn collapse_triple_newlines(s: &str) -> String {
    match MULTI_NL_RE.as_ref() {
        Some(re) => re.replace_all(s, NoExpand("\n\n")).into_owned(),
        None => s.to_string(),
    }
}

/// Locate `[section]` header and body spans matching
/// `/^\[section\][ \t]*\r?\n((?:(?!\[)[^\r\n]*\r?\n?)*)/m`.
/// Returns `(section_start, body_start, section_end)`.
fn find_section(toml: &str, section: &str) -> Option<(usize, usize, usize)> {
    let header_needle = format!("[{section}]");
    let bytes = toml.as_bytes();
    let mut pos = 0usize;

    while pos < bytes.len() {
        let line_start = pos;
        let mut line_end = pos;
        while line_end < bytes.len() && bytes[line_end] != b'\n' {
            line_end += 1;
        }
        let has_nl = line_end < bytes.len() && bytes[line_end] == b'\n';
        let next_pos = if has_nl { line_end + 1 } else { line_end };

        let line_no_cr = if line_end > line_start && bytes[line_end - 1] == b'\r' {
            &toml[line_start..line_end - 1]
        } else {
            &toml[line_start..line_end]
        };

        if has_nl {
            if let Some(rest) = line_no_cr.strip_prefix(&header_needle) {
                if rest.bytes().all(|b| b == b' ' || b == b'\t') {
                    let body_start = next_pos;
                    let mut cur = body_start;
                    while cur < bytes.len() {
                        if bytes[cur] == b'[' {
                            break;
                        }
                        while cur < bytes.len() && bytes[cur] != b'\n' {
                            cur += 1;
                        }
                        if cur < bytes.len() && bytes[cur] == b'\n' {
                            cur += 1;
                        }
                    }
                    return Some((line_start, body_start, cur));
                }
            }
        }
        pos = next_pos;
    }

    None
}

fn get_section_field(toml: &str, section: &str, key: &str) -> Option<String> {
    let (_, body_start, body_end) = find_section(toml, section)?;
    let body = &toml[body_start..body_end];
    let esc = regex::escape(key);
    let re = Regex::new(&format!(r#"(?m)^[ \t]*{esc}[ \t]*=[ \t]*"([^"]*)""#)).ok()?;
    re.captures(body)?.get(1).map(|m| m.as_str().to_string())
}

fn get_section_number(toml: &str, section: &str, key: &str) -> Option<f64> {
    let (_, body_start, body_end) = find_section(toml, section)?;
    let body = &toml[body_start..body_end];
    let esc = regex::escape(key);
    let re = Regex::new(&format!(
        r"(?m)^[ \t]*{esc}[ \t]*=[ \t]*([0-9]+(?:\.[0-9]+)?)"
    ))
    .ok()?;
    let raw = re.captures(body)?.get(1)?.as_str();
    let v = raw.parse::<f64>().ok()?;
    if v.is_finite() {
        Some(v)
    } else {
        None
    }
}

fn set_section_field(toml: &str, section: &str, key: &str, value: &str) -> String {
    let line = format!("{key} = {}", toml_string(value));
    let Some((sec_start, body_start, sec_end)) = find_section(toml, section) else {
        let prefix = if !toml.is_empty() && !toml.ends_with('\n') {
            format!("{toml}\n")
        } else {
            toml.to_string()
        };
        return format!("{prefix}\n[{section}]\n{line}\n");
    };

    let body = &toml[body_start..sec_end];
    let esc = regex::escape(key);
    let next_body = match Regex::new(&format!(r#"(?m)^[ \t]*{esc}[ \t]*=[ \t]*"[^"]*""#)) {
        Ok(re) if re.is_match(body) => re.replace(body, NoExpand(&line)).into_owned(),
        _ => format!("{line}\n{body}"),
    };
    format!(
        "{}[{section}]\n{next_body}{}",
        &toml[..sec_start],
        &toml[sec_end..]
    )
}

fn delete_section_field(toml: &str, section: &str, key: &str) -> String {
    let Some((sec_start, body_start, sec_end)) = find_section(toml, section) else {
        return toml.to_string();
    };
    let body = &toml[body_start..sec_end];
    let esc = regex::escape(key);
    let next_body = match Regex::new(&format!(r"(?m)^[ \t]*{esc}[ \t]*=[^\r\n]*\r?\n?")) {
        Ok(re) => re.replace(body, NoExpand("")).into_owned(),
        Err(_) => body.to_string(),
    };
    if next_body.trim().is_empty() {
        let combined = format!("{}{}", &toml[..sec_start], &toml[sec_end..]);
        collapse_triple_newlines(&combined)
    } else {
        format!(
            "{}[{section}]\n{next_body}{}",
            &toml[..sec_start],
            &toml[sec_end..]
        )
    }
}

fn parse_model_section(toml: &str, slot: &str) -> Option<Value> {
    let section = format!("model.{slot}");
    let (_, body_start, body_end) = find_section(toml, &section)?;
    let body = &toml[body_start..body_end];
    let ctx = get_section_number(toml, &section, "context_window").filter(|&n| n > 0.0);
    let ctx_val = match ctx {
        Some(n) if n.fract() == 0.0 => json!(n as i64),
        Some(n) => json!(n),
        None => Value::Null,
    };
    Some(json!({
        "model": get_section_field(toml, &section, "model"),
        "base_url": get_section_field(toml, &section, "base_url"),
        "name": get_section_field(toml, &section, "name"),
        "api_key": get_section_field(toml, &section, "api_key"),
        "api_backend": get_section_field(toml, &section, "api_backend"),
        "context_window": ctx_val,
        "raw": body,
    }))
}

struct ModelSectionInput<'a> {
    slot: &'a str,
    model: &'a str,
    base_url: &'a str,
    api_key: &'a str,
    context_window: Option<i64>,
    name: &'a str,
}

fn build_model_section(cfg: &ModelSectionInput<'_>) -> String {
    let mut lines = vec![
        format!("[model.{}]", cfg.slot),
        format!("model = {}", toml_string(cfg.model)),
        format!("base_url = {}", toml_string(cfg.base_url)),
        format!("name = {}", toml_string(cfg.name)),
        format!(
            "description = {}",
            toml_string("Routed via 9Router gateway")
        ),
        "api_backend = \"chat_completions\"".to_string(),
    ];
    if !cfg.api_key.is_empty() {
        lines.push(format!("api_key = {}", toml_string(cfg.api_key)));
    }
    if let Some(ctx) = cfg.context_window.filter(|&c| c > 0) {
        lines.push(format!("context_window = {ctx}"));
    }
    format!("{}\n", lines.join("\n"))
}

fn upsert_model_section(toml: &str, cfg: &ModelSectionInput<'_>) -> String {
    let section_name = format!("model.{}", cfg.slot);
    let built = build_model_section(cfg);
    if let Some((sec_start, _, sec_end)) = find_section(toml, &section_name) {
        return format!("{}{built}{}", &toml[..sec_start], &toml[sec_end..]);
    }
    let prefix = if !toml.is_empty() && !toml.ends_with('\n') {
        format!("{toml}\n")
    } else {
        toml.to_string()
    };
    format!("{prefix}\n{built}")
}

fn remove_model_section(toml: &str, slot: &str) -> String {
    let section_name = format!("model.{slot}");
    let Some((sec_start, _, sec_end)) = find_section(toml, &section_name) else {
        return toml.to_string();
    };
    let combined = format!("{}{}", &toml[..sec_start], &toml[sec_end..]);
    collapse_triple_newlines(&combined)
}

fn insert_marker(toml: &str, marker: &str) -> String {
    let main_section = format!("model.{GROK_MAIN_MODEL_SLOT}");
    if let Some((sec_start, _, _)) = find_section(toml, &main_section) {
        return format!("{}{marker}{}", &toml[..sec_start], &toml[sec_start..]);
    }
    let prefix = if !toml.is_empty() && !toml.ends_with('\n') {
        format!("{toml}\n")
    } else {
        toml.to_string()
    };
    format!("{prefix}{marker}")
}

fn remember_previous_default(toml: &str) -> String {
    if PREV_DEFAULT_RE.as_ref().is_some_and(|re| re.is_match(toml)) {
        return toml.to_string();
    }
    let Some(current) = get_section_field(toml, MODELS_SECTION, "default") else {
        return toml.to_string();
    };
    if current.is_empty() || current == GROK_MAIN_MODEL_SLOT {
        return toml.to_string();
    }
    insert_marker(
        toml,
        &format!("# 9router-prev-default = {}\n", toml_string(&current)),
    )
}

fn restore_previous_default(toml: &str) -> String {
    let previous = PREV_DEFAULT_RE
        .as_ref()
        .and_then(|re| re.captures(toml))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(GROK_BUILTIN_DEFAULT)
        .to_string();
    let mut next = match PREV_DEFAULT_RE.as_ref() {
        Some(re) => re.replace(toml, NoExpand("")).into_owned(),
        None => toml.to_string(),
    };
    if get_section_field(&next, MODELS_SECTION, "default").as_deref() == Some(GROK_MAIN_MODEL_SLOT)
    {
        next = set_section_field(&next, MODELS_SECTION, "default", &previous);
    }
    next
}

fn remember_previous_subagent(toml: &str, sub_type: &str) -> String {
    if prev_subagent_re(sub_type).is_some_and(|re| re.is_match(toml)) {
        return toml.to_string();
    }
    let current = get_section_field(toml, SUBAGENT_MODELS_SECTION, sub_type);
    let previous = current.as_deref().unwrap_or(UNSET_SENTINEL);
    insert_marker(
        toml,
        &format!(
            "# 9router-prev-subagent-{sub_type} = {}\n",
            toml_string(previous)
        ),
    )
}

fn restore_previous_subagent(toml: &str, sub_type: &str) -> String {
    let re = prev_subagent_re(sub_type);
    let previous = re
        .as_ref()
        .and_then(|r| r.captures(toml))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(UNSET_SENTINEL)
        .to_string();
    let next = match re.as_ref() {
        Some(r) => r.replace(toml, NoExpand("")).into_owned(),
        None => toml.to_string(),
    };
    let slot = model_slot(sub_type);
    if get_section_field(&next, SUBAGENT_MODELS_SECTION, sub_type).as_deref() != Some(slot.as_str())
    {
        return next;
    }
    if previous == UNSET_SENTINEL {
        delete_section_field(&next, SUBAGENT_MODELS_SECTION, sub_type)
    } else {
        set_section_field(&next, SUBAGENT_MODELS_SECTION, sub_type, &previous)
    }
}

pub fn parse_grok_build_config(toml: &str) -> Value {
    let mut subagent_models = Map::new();
    let mut subagent_mappings = Map::new();
    for &sub_type in GROK_SUBAGENT_TYPES {
        let mapping = get_section_field(toml, SUBAGENT_MODELS_SECTION, sub_type);
        let expected_slot = model_slot(sub_type);
        let parsed_slot = if mapping.as_deref() == Some(expected_slot.as_str()) {
            parse_model_section(toml, &expected_slot).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        subagent_mappings.insert(
            sub_type.to_string(),
            mapping.map(Value::String).unwrap_or(Value::Null),
        );
        subagent_models.insert(sub_type.to_string(), parsed_slot);
    }

    json!({
        "model": parse_model_section(toml, GROK_MAIN_MODEL_SLOT),
        "default": get_section_field(toml, MODELS_SECTION, "default"),
        "subagentModels": Value::Object(subagent_models),
        "subagentMappings": Value::Object(subagent_mappings),
    })
}

pub struct SubagentModelSpec {
    pub model: String,
    pub context_window: i64,
}

pub fn apply_grok_build_config(
    toml: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
    context_window: i64,
    subagent_models: Option<&HashMap<String, SubagentModelSpec>>,
) -> String {
    let mut next = remember_previous_default(toml);
    next = upsert_model_section(
        &next,
        &ModelSectionInput {
            slot: GROK_MAIN_MODEL_SLOT,
            model,
            base_url,
            api_key,
            context_window: Some(context_window),
            name: "9Router",
        },
    );
    next = set_section_field(&next, MODELS_SECTION, "default", GROK_MAIN_MODEL_SLOT);

    if let Some(sub_map) = subagent_models {
        for &sub_type in GROK_SUBAGENT_TYPES {
            let slot = model_slot(sub_type);
            if let Some(selected) = sub_map.get(sub_type).filter(|s| !s.model.is_empty()) {
                next = remember_previous_subagent(&next, sub_type);
                let display_name = format!("9Router {sub_type}");
                next = upsert_model_section(
                    &next,
                    &ModelSectionInput {
                        slot: &slot,
                        model: &selected.model,
                        base_url,
                        api_key,
                        context_window: Some(selected.context_window),
                        name: &display_name,
                    },
                );
                next = set_section_field(&next, SUBAGENT_MODELS_SECTION, sub_type, &slot);
            } else {
                next = restore_previous_subagent(&next, sub_type);
                next = remove_model_section(&next, &slot);
            }
        }
    }

    next
}

pub fn reset_grok_build_config(toml: &str) -> String {
    let mut next = toml.to_string();
    for &sub_type in GROK_SUBAGENT_TYPES {
        next = restore_previous_subagent(&next, sub_type);
        next = remove_model_section(&next, &model_slot(sub_type));
    }
    next = remove_model_section(&next, GROK_MAIN_MODEL_SLOT);
    next = restore_previous_default(&next);
    collapse_triple_newlines(&next)
}

// ── Route helpers & handlers ─────────────────────────────────────────────────

fn get_grok_dir() -> Result<PathBuf, String> {
    Ok(home_dir()?.join(".grok"))
}

fn get_grok_config_path() -> Result<PathBuf, String> {
    Ok(get_grok_dir()?.join("config.toml"))
}

fn get_grok_bin_path() -> Result<PathBuf, String> {
    Ok(get_grok_dir()?.join("bin").join("grok"))
}

async fn check_grok_installed() -> bool {
    if check_binary_in_path("grok", false).await {
        return true;
    }
    if let Ok(bin_path) = get_grok_bin_path() {
        if path_exists(&bin_path).await {
            return true;
        }
    }
    if let Ok(cfg_path) = get_grok_config_path() {
        if path_exists(&cfg_path).await {
            return true;
        }
    }
    false
}

async fn read_config_toml() -> Result<String, String> {
    let path = get_grok_config_path()?;
    match tokio::fs::read_to_string(&path).await {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn value_as_finite_positive_i64(val: Option<&Value>) -> Option<i64> {
    let n = match val? {
        Value::Number(num) => num.as_f64()?,
        Value::String(s) => s.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if n.is_finite() && n > 0.0 {
        Some(n.floor() as i64)
    } else {
        None
    }
}

fn normalize_context_window(value: Option<&Value>, model: &str) -> i64 {
    if let Some(explicit) = value_as_finite_positive_i64(value) {
        return explicit;
    }
    let (provider, model_id) = match model.find('/') {
        Some(slash) if slash > 0 => (&model[..slash], &model[slash + 1..]),
        _ => ("", model),
    };
    get_capabilities_for_model(provider, model_id)
        .context_length
        .unwrap_or(200_000)
}

fn normalize_subagent_models(value: Option<&Value>) -> Option<HashMap<String, SubagentModelSpec>> {
    let raw = value?;
    let Some(obj) = raw.as_object() else {
        return Some(HashMap::new());
    };
    let mut result = HashMap::new();
    for &sub_type in GROK_SUBAGENT_TYPES {
        let Some(entry) = obj.get(sub_type) else {
            continue;
        };
        let model_str = match entry {
            Value::String(s) => s.trim(),
            Value::Object(o) => o
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or(""),
            _ => "",
        };
        if model_str.is_empty() {
            continue;
        }
        let ctx_val = entry.as_object().and_then(|o| o.get("contextWindow"));
        result.insert(
            sub_type.to_string(),
            SubagentModelSpec {
                model: model_str.to_string(),
                context_window: normalize_context_window(ctx_val, model_str),
            },
        );
    }
    Some(result)
}

/// Core GET payload for `grok-build-settings` (also called by `all-statuses`).
pub async fn get_status_value() -> Result<Value, String> {
    if !check_grok_installed().await {
        return Ok(json!({
            "installed": false,
            "settings": null,
            "message": "Grok Build is not installed",
        }));
    }

    let settings = parse_grok_build_config(&read_config_toml().await?);
    let has_9router =
        non_empty_str(settings.get("model").and_then(|m| m.get("base_url"))).is_some();

    Ok(json!({
        "installed": true,
        "settings": settings,
        "has9Router": has_9router,
        "configPath": get_grok_config_path()?.to_string_lossy(),
    }))
}

/// `GET /api/cli-tools/grok-build-settings`
pub async fn get() -> Response {
    match get_status_value().await {
        Ok(val) => json_response(200, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking grok-build settings");
            json_response(
                500,
                &json!({ "error": "Failed to check grok-build settings" }),
                &[],
            )
        }
    }
}

/// `POST /api/cli-tools/grok-build-settings`
pub async fn post(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let selected_model = body
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let Some(base_url) = base_url else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        };
        if selected_model.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        }

        tokio::fs::create_dir_all(get_grok_dir()?)
            .await
            .map_err(|e| e.to_string())?;

        let normalized_base_url = ensure_v1(base_url);
        let api_key = resolve_cli_api_key(&state, body.get("apiKey").and_then(Value::as_str)).await;
        let context_window = normalize_context_window(body.get("contextWindow"), selected_model);
        let subagent_models = normalize_subagent_models(body.get("subagentModels"));

        let current = read_config_toml().await?;
        let next_toml = apply_grok_build_config(
            &current,
            &normalized_base_url,
            &api_key,
            selected_model,
            context_window,
            subagent_models.as_ref(),
        );
        let config_path = get_grok_config_path()?;
        tokio::fs::write(&config_path, next_toml)
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "Grok Build settings applied successfully!",
                "configPath": config_path.to_string_lossy(),
                "modelSlot": GROK_MAIN_MODEL_SLOT,
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating grok-build settings");
            json_response(
                500,
                &json!({ "error": "Failed to update grok-build settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/grok-build-settings`
pub async fn delete() -> Response {
    let result: Result<Response, String> = async {
        let config_path = get_grok_config_path()?;
        let toml = match tokio::fs::read_to_string(&config_path).await {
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

        tokio::fs::write(&config_path, reset_grok_build_config(&toml))
            .await
            .map_err(|e| e.to_string())?;

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": "9router model slots removed from Grok Build",
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting grok-build settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset grok-build settings" }),
                &[],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_CONFIG: &str = "[cli]\ninstaller = \"internal\"\n\n[ui]\nyolo = false\n\n[models]\ndefault = \"grok-4.5\"\ndefault_reasoning_effort = \"high\"\n\n[subagents]\nenabled = true\n\n[subagents.models]\ngeneral-purpose = \"grok-4.5\"\nexplore = \"grok-build\"\nplan = \"grok-4.5\"\n\n[mcp_servers.example]\nurl = \"https://example.com/mcp\"\nenabled = true\n";

    #[test]
    fn grok_build_apply_idempotent_and_reset() {
        let mut subs = HashMap::new();
        subs.insert(
            "general-purpose".to_string(),
            SubagentModelSpec {
                model: "cc/claude-sonnet-5".to_string(),
                context_window: 1_000_000,
            },
        );
        subs.insert(
            "explore".to_string(),
            SubagentModelSpec {
                model: "gemini/gemini-3-flash".to_string(),
                context_window: 1_048_576,
            },
        );

        let applied = apply_grok_build_config(
            BASE_CONFIG,
            "http://127.0.0.1:20128/v1",
            "sk-test",
            "cx/gpt-5.6-sol",
            400_000,
            Some(&subs),
        );
        let parsed = parse_grok_build_config(&applied);
        assert_eq!(parsed["default"], "9router");
        assert_eq!(parsed["model"]["model"], "cx/gpt-5.6-sol");
        assert_eq!(parsed["model"]["context_window"], 400_000);
        assert_eq!(
            parsed["subagentMappings"]["general-purpose"],
            "9router-general-purpose"
        );
        assert_eq!(parsed["subagentMappings"]["explore"], "9router-explore");
        assert_eq!(parsed["subagentMappings"]["plan"], "grok-4.5");
        assert!(parsed["subagentModels"]["plan"].is_null());
        assert!(applied.contains("[mcp_servers.example]"));

        // Reset restores previous default and all previous subagent mappings
        let reset = reset_grok_build_config(&applied);
        let parsed_reset = parse_grok_build_config(&reset);
        assert_eq!(parsed_reset["default"], "grok-4.5");
        assert!(parsed_reset["model"].is_null());
        assert_eq!(
            parsed_reset["subagentMappings"]["general-purpose"],
            "grok-4.5"
        );
        assert_eq!(parsed_reset["subagentMappings"]["explore"], "grok-build");
        assert_eq!(parsed_reset["subagentMappings"]["plan"], "grok-4.5");
        assert!(!reset.contains("[model.9router"));
        assert!(!reset.contains("9router-prev-"));
        assert!(reset.contains("[mcp_servers.example]"));

        assert_eq!(
            get_grok_subagent_slot("general-purpose").as_deref(),
            Some("9router-general-purpose")
        );
        assert_eq!(get_grok_subagent_slot("unknown"), None);
    }

    #[test]
    fn grok_build_removes_originally_unset_subagent_section() {
        let cfg = "[models]\ndefault = \"grok-build\"\n\n[mcp_servers.x]\nenabled = true\n";
        let mut subs = HashMap::new();
        subs.insert(
            "plan".to_string(),
            SubagentModelSpec {
                model: "cc/claude-sonnet-5".to_string(),
                context_window: 1_000_000,
            },
        );
        let applied = apply_grok_build_config(
            cfg,
            "http://127.0.0.1:20128/v1",
            "sk-test",
            "cx/gpt-5.6-sol",
            400_000,
            Some(&subs),
        );
        assert_eq!(
            parse_grok_build_config(&applied)["subagentMappings"]["plan"],
            "9router-plan"
        );
        let reset = reset_grok_build_config(&applied);
        assert!(parse_grok_build_config(&reset)["subagentMappings"]["plan"].is_null());
        assert!(!reset.contains("[subagents.models]"));
        assert!(reset.contains("[mcp_servers.x]"));
    }
}

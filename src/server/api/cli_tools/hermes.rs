//! Hermes Agent settings (`hermes-settings`) and profiles (`hermes-profiles`) routes
//! (reference: `src/app/api/cli-tools/hermes-settings/route.js`,
//! `src/app/api/cli-tools/hermes-settings/hermesYaml.js`,
//! `src/app/api/cli-tools/hermes-settings/hermesProfiles.js`,
//! `src/app/api/cli-tools/hermes-profiles/route.js`).

use super::common::{check_binary_in_path, ensure_v1, home_dir, non_empty_str, path_exists};
use crate::error::json_response;
use axum::body::Bytes;
use axum::extract::Query;
use axum::response::Response;
use regex::{NoExpand, Regex};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const PROVIDER_NAME: &str = "9router";
const API_KEY_ENV: &str = "OPENAI_API_KEY";
const STT_API_KEY_REF: &str = "${OPENAI_API_KEY}";

const IDENTITY_FILES: &[&str] = &[
    "config.yaml",
    ".env",
    "SOUL.md",
    "profile.yaml",
    "auth.json",
    "state.db",
];

// ── hermesYaml.js ────────────────────────────────────────────────────────────

static MODEL_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^model:[ \t]*\r?\n((?:[ \t]+.*\r?\n?|[ \t]*\r?\n)*)").ok());
static MODEL_SCALAR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^model:[ \t]*[^\r\n]*\r?\n?").ok());
static DELEGATION_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^delegation:[ \t]*\r?\n((?:[ \t]+.*\r?\n?|[ \t]*\r?\n)*)").ok()
});
static AUX_BLOCK_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^auxiliary:[ \t]*\r?\n((?:(?:[ \t]+.*\r?\n?)|(?:[ \t]*\r?\n))*)").ok()
});
static AUX_SUB_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^  ([A-Za-z0-9_]+):[ \t]*\r?\n((?:(?:[ \t]{4,}.*\r?\n?)|(?:[ \t]*\r?\n))*)")
        .ok()
});
static STT_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^stt:[ \t]*\r?\n((?:[ \t]+.*\r?\n?|[ \t]*\r?\n)*)").ok());
static LOCAL_ENDPOINT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"localhost|127\.0\.0\.1|0\.0\.0\.0").ok());
static PROFILE_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$").ok());

fn aux_role_re(role: &str) -> Option<Regex> {
    let esc = regex::escape(role);
    Regex::new(&format!(
        r"(?m)^  {esc}:[ \t]*\r?\n(?:(?:[ \t]{{4,}}.*\r?\n?)|(?:[ \t]*\r?\n))*"
    ))
    .ok()
}

fn stt_sub_re(name: &str) -> Option<Regex> {
    let esc = regex::escape(name);
    Regex::new(&format!(
        r"(?m)^  {esc}:[ \t]*\r?\n((?:(?:[ \t]{{4,}}.*\r?\n?)|(?:[ \t]*\r?\n))*)"
    ))
    .ok()
}

pub fn build_model_block(model: &str, base_url: &str) -> String {
    format!(
        "model:\n  default: \"{model}\"\n  provider: \"custom\"\n  base_url: \"{base_url}\"\n  api_key: ${{OPENAI_API_KEY}}\n"
    )
}

pub fn build_delegation_block(model: &str, base_url: &str) -> String {
    format!(
        "delegation:\n  model: \"{model}\"\n  provider: \"custom\"\n  base_url: \"{base_url}\"\n  api_key: ${{OPENAI_API_KEY}}\n"
    )
}

pub fn build_aux_role_block(role: &str, model: &str, base_url: &str) -> String {
    format!(
        "  {role}:\n    provider: \"custom\"\n    model: \"{model}\"\n    base_url: \"{base_url}\"\n    api_key: ${{OPENAI_API_KEY}}\n"
    )
}

fn parse_kv_field(body: &str, key: &str) -> Option<String> {
    let esc = regex::escape(key);
    let re = Regex::new(&format!(r#"(?m)^[ \t]+{esc}:[ \t]*["']?([^"'\r\n]+)["']?"#)).ok()?;
    let caps = re.captures(body)?;
    caps.get(1).map(|m| m.as_str().trim().to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesModelBlock {
    pub default: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

impl HermesModelBlock {
    fn to_json(&self) -> Value {
        json!({
            "default": self.default,
            "provider": self.provider,
            "base_url": self.base_url,
            "api_key": self.api_key,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesRoleBlock {
    pub model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
}

impl HermesRoleBlock {
    fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "provider": self.provider,
            "base_url": self.base_url,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HermesSttBlock {
    pub enabled: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
}

impl HermesSttBlock {
    fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "provider": self.provider,
            "model": self.model,
            "base_url": self.base_url,
            "api_key": self.api_key,
        })
    }
}

pub fn parse_model_block(yaml: &str) -> Option<HermesModelBlock> {
    let caps = MODEL_BLOCK_RE.as_ref()?.captures(yaml)?;
    let body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    Some(HermesModelBlock {
        default: parse_kv_field(body, "default"),
        provider: parse_kv_field(body, "provider"),
        base_url: parse_kv_field(body, "base_url"),
        api_key: parse_kv_field(body, "api_key"),
    })
}

pub fn upsert_model_block(yaml: &str, new_block: &str) -> String {
    if let Some(re) = MODEL_BLOCK_RE.as_ref() {
        if re.is_match(yaml) {
            return re.replace(yaml, NoExpand(new_block)).into_owned();
        }
    }
    if let Some(re) = MODEL_SCALAR_RE.as_ref() {
        if re.is_match(yaml) {
            return re.replace(yaml, NoExpand(new_block)).into_owned();
        }
    }
    if yaml.is_empty() {
        new_block.to_string()
    } else {
        format!("{new_block}\n{yaml}")
    }
}

pub fn remove_model_block(yaml: &str) -> String {
    if let Some(re) = MODEL_BLOCK_RE.as_ref() {
        if re.is_match(yaml) {
            return re
                .replace(yaml, NoExpand(""))
                .trim_start_matches('\n')
                .to_string();
        }
    }
    if let Some(re) = MODEL_SCALAR_RE.as_ref() {
        if re.is_match(yaml) {
            return re
                .replace(yaml, NoExpand(""))
                .trim_start_matches('\n')
                .to_string();
        }
    }
    yaml.to_string()
}

pub fn parse_delegation_block(yaml: &str) -> Option<HermesRoleBlock> {
    let caps = DELEGATION_BLOCK_RE.as_ref()?.captures(yaml)?;
    let body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    Some(HermesRoleBlock {
        model: parse_kv_field(body, "model"),
        provider: parse_kv_field(body, "provider"),
        base_url: parse_kv_field(body, "base_url"),
    })
}

pub fn upsert_delegation_block(yaml: &str, new_block: &str) -> String {
    if let Some(re) = DELEGATION_BLOCK_RE.as_ref() {
        if re.is_match(yaml) {
            return re.replace(yaml, NoExpand(new_block)).into_owned();
        }
    }
    if yaml.is_empty() || yaml.ends_with('\n') {
        format!("{yaml}{new_block}")
    } else {
        format!("{yaml}\n{new_block}")
    }
}

pub fn remove_delegation_block(yaml: &str) -> String {
    match DELEGATION_BLOCK_RE.as_ref() {
        Some(re) => re.replace(yaml, NoExpand("")).into_owned(),
        None => yaml.to_string(),
    }
}

pub fn parse_aux_roles(yaml: &str) -> Vec<(String, HermesRoleBlock)> {
    let mut roles = Vec::new();
    let Some(caps) = AUX_BLOCK_RE.as_ref().and_then(|re| re.captures(yaml)) else {
        return roles;
    };
    let aux_body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let Some(sub_re) = AUX_SUB_RE.as_ref() else {
        return roles;
    };
    for sm in sub_re.captures_iter(aux_body) {
        let Some(role_name) = sm.get(1).map(|m| m.as_str().to_string()) else {
            continue;
        };
        let sub_body = sm.get(2).map(|m| m.as_str()).unwrap_or("");
        let block = HermesRoleBlock {
            model: parse_kv_field(sub_body, "model"),
            provider: parse_kv_field(sub_body, "provider"),
            base_url: parse_kv_field(sub_body, "base_url"),
        };
        if let Some(existing) = roles.iter_mut().find(|(k, _)| k == &role_name) {
            existing.1 = block;
        } else {
            roles.push((role_name, block));
        }
    }
    roles
}

pub fn upsert_aux_role(yaml: &str, role: &str, role_block: &str) -> String {
    let Some(aux_re) = AUX_BLOCK_RE.as_ref() else {
        return yaml.to_string();
    };
    let Some(caps) = aux_re.captures(yaml) else {
        let block = format!("auxiliary:\n{role_block}");
        return if yaml.is_empty() || yaml.ends_with('\n') {
            format!("{yaml}{block}")
        } else {
            format!("{yaml}\n{block}")
        };
    };
    let existing_body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let next_body = match aux_role_re(role) {
        Some(re) if re.is_match(existing_body) => {
            re.replace(existing_body, NoExpand(role_block)).into_owned()
        }
        _ => format!("{existing_body}{role_block}"),
    };
    let replacement = format!("auxiliary:\n{next_body}");
    aux_re.replace(yaml, NoExpand(&replacement)).into_owned()
}

pub fn remove_aux_role(yaml: &str, role: &str) -> String {
    let Some(aux_re) = AUX_BLOCK_RE.as_ref() else {
        return yaml.to_string();
    };
    let Some(caps) = aux_re.captures(yaml) else {
        return yaml.to_string();
    };
    let existing_body = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let next_body = match aux_role_re(role) {
        Some(re) => re.replace(existing_body, NoExpand("")).into_owned(),
        None => existing_body.to_string(),
    };
    if next_body.trim().is_empty() {
        aux_re.replace(yaml, NoExpand("")).into_owned()
    } else {
        let replacement = format!("auxiliary:\n{next_body}");
        aux_re.replace(yaml, NoExpand(&replacement)).into_owned()
    }
}

pub fn upsert_env_var(env_text: &str, key: &str, value: &str) -> String {
    let line = format!("{key}={value}");
    let esc = regex::escape(key);
    if let Ok(re) = Regex::new(&format!("(?m)^{esc}=.*$")) {
        if re.is_match(env_text) {
            return re.replace(env_text, NoExpand(&line)).into_owned();
        }
    }
    if !env_text.is_empty() && !env_text.ends_with('\n') {
        format!("{env_text}\n{line}\n")
    } else {
        format!("{env_text}{line}\n")
    }
}

#[cfg(test)]
pub fn remove_env_var(env_text: &str, key: &str) -> String {
    let esc = regex::escape(key);
    match Regex::new(&format!(r"(?m)^{esc}=.*\r?\n?")) {
        Ok(re) => re.replace(env_text, NoExpand("")).into_owned(),
        Err(_) => env_text.to_string(),
    }
}

pub fn has_9router_fields(provider: Option<&str>, base_url: Option<&str>) -> bool {
    let Some(url) = base_url.filter(|s| !s.is_empty()) else {
        return false;
    };
    provider == Some("custom")
        && LOCAL_ENDPOINT_RE
            .as_ref()
            .is_some_and(|re| re.is_match(url))
}

pub fn is_custom_provider(provider: Option<&str>) -> bool {
    provider == Some("custom")
}

fn strip_yaml_quotes(value: &str) -> String {
    let mut s = value.trim();
    if let Some(rest) = s.strip_prefix('"').or_else(|| s.strip_prefix('\'')) {
        s = rest;
    }
    if let Some(rest) = s.strip_suffix('"').or_else(|| s.strip_suffix('\'')) {
        s = rest;
    }
    s.trim().to_string()
}

pub fn parse_stt_block(yaml: &str) -> Option<HermesSttBlock> {
    static DIRECT_KV_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^  ([A-Za-z0-9_]+):[ \t]*(.*)$").ok());
    static OPENAI_KV_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^ {4,}([A-Za-z0-9_]+):[ \t]*(.*)$").ok());

    let caps = STT_BLOCK_RE.as_ref()?.captures(yaml)?;
    let body = caps.get(1).map(|m| m.as_str()).unwrap_or("");

    let mut direct: HashMap<String, String> = HashMap::new();
    let mut openai: HashMap<String, String> = HashMap::new();
    let mut current: Option<String> = None;

    for raw_line in body.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with("  ")
            && line
                .as_bytes()
                .get(2)
                .is_some_and(|b| !b.is_ascii_whitespace())
        {
            current = None;
            if let Some(kv) = DIRECT_KV_RE.as_ref().and_then(|re| re.captures(line)) {
                let k = kv.get(1).map(|m| m.as_str()).unwrap_or("");
                let v = kv.get(2).map(|m| m.as_str()).unwrap_or("");
                if !v.is_empty() {
                    direct.insert(k.to_string(), strip_yaml_quotes(v));
                } else {
                    current = Some(k.to_string());
                }
            }
        } else if current.as_deref() == Some("openai")
            && line.starts_with("    ")
            && !line.trim_start().is_empty()
        {
            if let Some(kv) = OPENAI_KV_RE.as_ref().and_then(|re| re.captures(line)) {
                let k = kv.get(1).map(|m| m.as_str()).unwrap_or("");
                let v = kv.get(2).map(|m| m.as_str()).unwrap_or("");
                if !v.is_empty() {
                    openai.insert(k.to_string(), strip_yaml_quotes(v));
                }
            }
        }
    }

    Some(HermesSttBlock {
        enabled: direct.remove("enabled"),
        provider: direct.remove("provider"),
        model: openai.remove("model"),
        base_url: openai.remove("base_url"),
        api_key: openai.remove("api_key"),
    })
}

pub fn is_9router_stt(cfg: Option<&HermesSttBlock>) -> bool {
    cfg.is_some_and(|c| {
        c.provider.as_deref() == Some("openai")
            && c.base_url.as_deref().is_some_and(|u| !u.is_empty())
            && c.api_key.as_deref() == Some(STT_API_KEY_REF)
    })
}

pub fn build_stt_block(model: &str, base_url: &str) -> String {
    format!(
        "stt:\n  enabled: true\n  provider: \"openai\"\n  openai:\n    model: \"{model}\"\n    base_url: \"{base_url}\"\n    api_key: {STT_API_KEY_REF}\n"
    )
}

fn upsert_stt_direct(body: &str, key: &str, value: &str) -> String {
    let esc = regex::escape(key);
    let replacement = format!("  {key}: {value}");
    if let Ok(re) = Regex::new(&format!(r"(?m)^  {esc}:[^\r\n]*")) {
        if re.is_match(body) {
            return re.replace(body, NoExpand(&replacement)).into_owned();
        }
    }
    let head = format!("  {key}: {value}\n");
    if !body.is_empty() && !body.ends_with('\n') {
        format!("{body}\n{head}")
    } else {
        format!("{body}{head}")
    }
}

fn upsert_stt_openai(body: &str, key: &str, value: &str) -> String {
    let Some(sub_re) = stt_sub_re("openai") else {
        return body.to_string();
    };
    let Some(sub) = sub_re.captures(body) else {
        let block = format!("  openai:\n    {key}: {value}\n");
        return if !body.is_empty() && !body.ends_with('\n') {
            format!("{body}\n{block}")
        } else {
            format!("{body}{block}")
        };
    };
    let sub_content = sub.get(1).map(|m| m.as_str()).unwrap_or("");
    let esc = regex::escape(key);
    let line = format!("    {key}: {value}");
    let next_sub_body = match Regex::new(&format!(r"(?m)^ {{4}}{esc}:[^\r\n]*")) {
        Ok(re) if re.is_match(sub_content) => re.replace(sub_content, NoExpand(&line)).into_owned(),
        _ if sub_content.is_empty() || sub_content.ends_with('\n') => {
            format!("{sub_content}    {key}: {value}\n")
        }
        _ => format!("{sub_content}\n    {key}: {value}\n"),
    };
    let replacement = format!("  openai:\n{next_sub_body}");
    sub_re.replace(body, NoExpand(&replacement)).into_owned()
}

pub fn upsert_stt_9router(yaml: &str, model: &str, base_url: &str) -> String {
    let Some(stt_re) = STT_BLOCK_RE.as_ref() else {
        return yaml.to_string();
    };
    let Some(caps) = stt_re.captures(yaml) else {
        let prefix = if yaml.is_empty() || yaml.ends_with('\n') {
            yaml.to_string()
        } else {
            format!("{yaml}\n")
        };
        return format!("{prefix}{}", build_stt_block(model, base_url));
    };
    let mut body = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
    body = upsert_stt_direct(&body, "enabled", "true");
    body = upsert_stt_direct(&body, "provider", "\"openai\"");
    body = upsert_stt_openai(&body, "model", &format!("\"{model}\""));
    body = upsert_stt_openai(&body, "base_url", &format!("\"{base_url}\""));
    body = upsert_stt_openai(&body, "api_key", STT_API_KEY_REF);
    let replacement = format!("stt:\n{body}");
    stt_re.replace(yaml, NoExpand(&replacement)).into_owned()
}

pub fn remove_stt_9router(yaml: &str) -> String {
    static ENABLED_TRUE_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?m)^  enabled:[ \t]*["']?true["']?[ \t]*\r?\n?"#).ok());
    static PROVIDER_OPENAI_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?m)^  provider:[ \t]*["']?openai["']?[ \t]*\r?\n?"#).ok());

    let Some(stt_re) = STT_BLOCK_RE.as_ref() else {
        return yaml.to_string();
    };
    let Some(caps) = stt_re.captures(yaml) else {
        return yaml.to_string();
    };
    let mut body = caps.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
    if let Some(re) = ENABLED_TRUE_RE.as_ref() {
        body = re.replace(&body, NoExpand("")).into_owned();
    }
    if let Some(re) = PROVIDER_OPENAI_RE.as_ref() {
        body = re.replace(&body, NoExpand("")).into_owned();
    }
    if let Some(sub_re) = stt_sub_re("openai") {
        if let Some(sub) = sub_re.captures(&body) {
            let mut sub_body = sub.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
            for key in ["model", "base_url", "api_key"] {
                if let Ok(re) = Regex::new(&format!(r"(?m)^ {{4}}{key}:[^\r\n]*\r?\n?")) {
                    sub_body = re.replace(&sub_body, NoExpand("")).into_owned();
                }
            }
            let repl = if sub_body.trim().is_empty() {
                String::new()
            } else {
                format!("  openai:\n{sub_body}")
            };
            body = sub_re.replace(&body, NoExpand(&repl)).into_owned();
        }
    }
    if body.trim().is_empty() {
        return stt_re
            .replace(yaml, NoExpand(""))
            .trim_start_matches('\n')
            .to_string();
    }
    let replacement = format!("stt:\n{body}");
    stt_re.replace(yaml, NoExpand(&replacement)).into_owned()
}

// ── hermesProfiles.js ────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct HermesHome {
    pub name: String,
    pub dir: PathBuf,
    pub config_path: PathBuf,
    pub env_path: PathBuf,
    pub is_default: bool,
}

pub fn is_valid_hermes_profile_name(name: &str) -> bool {
    PROFILE_NAME_RE.as_ref().is_some_and(|re| re.is_match(name))
        && !name.eq_ignore_ascii_case("default")
}

pub fn resolve_hermes_home(
    profile: Option<&str>,
    root: Option<&Path>,
) -> Result<HermesHome, String> {
    let base = match root {
        Some(r) => r.to_path_buf(),
        None => home_dir()?.join(".hermes"),
    };
    let name = profile.map(str::trim).unwrap_or("");
    if name.is_empty() || name == "default" {
        return Ok(HermesHome {
            name: "default".to_string(),
            config_path: base.join("config.yaml"),
            env_path: base.join(".env"),
            dir: base,
            is_default: true,
        });
    }
    if !is_valid_hermes_profile_name(name) {
        return Err(
            "Invalid Hermes profile name (letters, digits, - and _ only, max 64 chars)".into(),
        );
    }
    let profiles_root = base.join("profiles");
    let dir = profiles_root.join(name);
    if !dir.starts_with(&profiles_root) {
        return Err("Invalid Hermes profile path".into());
    }
    Ok(HermesHome {
        name: name.to_string(),
        config_path: dir.join("config.yaml"),
        env_path: dir.join(".env"),
        dir,
        is_default: false,
    })
}

async fn dir_exists(dir: &Path) -> bool {
    tokio::fs::metadata(dir).await.is_ok_and(|m| m.is_dir())
}

pub async fn is_profile_home(dir: &Path) -> bool {
    for file in IDENTITY_FILES {
        if tokio::fs::metadata(dir.join(file)).await.is_ok() {
            return true;
        }
    }
    false
}

async fn read_text_file(file: &Path) -> Result<String, String> {
    match tokio::fs::read_to_string(file).await {
        Ok(s) => Ok(s),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn parse_display_name(yaml: &str) -> Option<String> {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"(?m)^display_name:[ \t]*["']?([^"'\r\n]+)["']?"#).ok());
    RE.as_ref()?
        .captures(yaml)?
        .get(1)
        .map(|m| m.as_str().trim().to_string())
}

async fn build_profile_entry(name: &str, dir: &Path, is_default: bool) -> Result<Value, String> {
    let yaml = read_text_file(&dir.join("config.yaml")).await?;
    let model = parse_model_block(&yaml);
    let delegation = parse_delegation_block(&yaml);
    let auxiliary = parse_aux_roles(&yaml);
    let profile_yaml = read_text_file(&dir.join("profile.yaml")).await?;
    let display_name = parse_display_name(&profile_yaml);

    let has_9router = model
        .as_ref()
        .is_some_and(|m| has_9router_fields(m.provider.as_deref(), m.base_url.as_deref()))
        || delegation
            .as_ref()
            .is_some_and(|d| has_9router_fields(d.provider.as_deref(), d.base_url.as_deref()))
        || auxiliary
            .iter()
            .any(|(_, a)| has_9router_fields(a.provider.as_deref(), a.base_url.as_deref()));

    Ok(json!({
        "name": name,
        "dir": dir.to_string_lossy(),
        "isDefault": is_default,
        "displayName": display_name,
        "command": if is_default { "hermes".to_string() } else { format!("hermes -p {name}") },
        "alias": if is_default { None::<&str> } else { Some(name) },
        "model": model.as_ref().and_then(|m| m.default.as_deref()),
        "baseUrl": model.as_ref().and_then(|m| m.base_url.as_deref()),
        "has9Router": has_9router,
    }))
}

pub async fn list_profiles(root: Option<&Path>) -> Result<Vec<Value>, String> {
    let base = match root {
        Some(r) => r.to_path_buf(),
        None => home_dir()?.join(".hermes"),
    };
    let mut entries = vec![build_profile_entry("default", &base, true).await?];

    let profiles_root = base.join("profiles");
    let mut rd = match tokio::fs::read_dir(&profiles_root).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
        Err(e) => return Err(e.to_string()),
    };

    let mut names: Vec<String> = Vec::new();
    while let Some(entry) = rd.next_entry().await.map_err(|e| e.to_string())? {
        if let Ok(ft) = entry.file_type().await {
            if ft.is_dir() {
                let name = entry.file_name().to_string_lossy().to_string();
                if is_valid_hermes_profile_name(&name) {
                    names.push(name);
                }
            }
        }
    }
    names.sort();

    for name in names {
        let dir = profiles_root.join(&name);
        if !is_profile_home(&dir).await {
            continue;
        }
        entries.push(build_profile_entry(&name, &dir, false).await?);
    }

    Ok(entries)
}

// ── Route handlers ───────────────────────────────────────────────────────────

fn truthy_flag(val: Option<&Value>) -> bool {
    match val {
        Some(Value::Bool(true)) => true,
        Some(Value::String(s)) => s == "true" || s == "1",
        _ => false,
    }
}

fn truthy_query_flag(val: Option<&String>) -> bool {
    val.is_some_and(|s| s == "true" || s == "1")
}

async fn write_home_config(home: &HermesHome, yaml: &str) -> Result<(), String> {
    if home.is_default {
        tokio::fs::create_dir_all(&home.dir)
            .await
            .map_err(|e| e.to_string())?;
    }
    tokio::fs::write(&home.config_path, yaml)
        .await
        .map_err(|e| e.to_string())
}

async fn write_home_env(home: &HermesHome, api_key: Option<&str>) -> Result<(), String> {
    let Some(key) = api_key.filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if home.is_default {
        tokio::fs::create_dir_all(&home.dir)
            .await
            .map_err(|e| e.to_string())?;
    }
    let existing = read_text_file(&home.env_path).await?;
    let next = upsert_env_var(&existing, API_KEY_ENV, key);
    tokio::fs::write(&home.env_path, next)
        .await
        .map_err(|e| e.to_string())
}

async fn check_hermes_installed() -> bool {
    if check_binary_in_path("hermes", false).await {
        return true;
    }
    match resolve_hermes_home(None, None) {
        Ok(home) => path_exists(&home.config_path).await,
        Err(_) => false,
    }
}

/// `GET /api/cli-tools/hermes-profiles`
pub async fn profiles_get() -> Response {
    match list_profiles(None).await {
        Ok(profiles) => json_response(200, &json!({ "profiles": profiles }), &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error listing hermes profiles");
            json_response(
                500,
                &json!({ "error": "Failed to list hermes profiles" }),
                &[],
            )
        }
    }
}

/// Core GET payload for `hermes-settings` (also called by `all-statuses` with `profile = None`).
pub async fn get_status_value(profile: Option<&str>) -> Result<(u16, Value), String> {
    if !check_hermes_installed().await {
        return Ok((
            200,
            json!({
                "installed": false,
                "settings": null,
                "message": "Hermes Agent is not installed",
            }),
        ));
    }

    let home = match resolve_hermes_home(profile, None) {
        Ok(h) => h,
        Err(err_msg) => return Ok((400, json!({ "error": err_msg }))),
    };
    if !home.is_default && !dir_exists(&home.dir).await {
        return Ok((
            404,
            json!({ "error": format!("Hermes profile \"{}\" not found", home.name) }),
        ));
    }

    let yaml = read_text_file(&home.config_path).await?;
    let model = parse_model_block(&yaml);
    let delegation = parse_delegation_block(&yaml);
    let auxiliary = parse_aux_roles(&yaml);
    let stt = parse_stt_block(&yaml);

    let has_9router = model
        .as_ref()
        .is_some_and(|m| has_9router_fields(m.provider.as_deref(), m.base_url.as_deref()))
        || delegation
            .as_ref()
            .is_some_and(|d| has_9router_fields(d.provider.as_deref(), d.base_url.as_deref()))
        || auxiliary
            .iter()
            .any(|(_, a)| has_9router_fields(a.provider.as_deref(), a.base_url.as_deref()));

    let mut aux_map = Map::new();
    for (role, cfg) in &auxiliary {
        aux_map.insert(role.clone(), cfg.to_json());
    }

    Ok((
        200,
        json!({
            "installed": true,
            "profile": {
                "name": home.name,
                "dir": home.dir.to_string_lossy(),
                "isDefault": home.is_default,
            },
            "settings": {
                "model": model.as_ref().map(HermesModelBlock::to_json),
                "delegation": delegation.as_ref().map(HermesRoleBlock::to_json),
                "auxiliary": Value::Object(aux_map),
                "stt": stt.as_ref().map(HermesSttBlock::to_json),
            },
            "has9Router": has_9router,
            "has9RouterStt": is_9router_stt(stt.as_ref()),
            "configPath": home.config_path.to_string_lossy(),
        }),
    ))
}

/// `GET /api/cli-tools/hermes-settings`
pub async fn settings_get(Query(q): Query<HashMap<String, String>>) -> Response {
    let profile = q.get("profile").map(String::as_str);
    match get_status_value(profile).await {
        Ok((status, val)) => json_response(status, &val, &[]),
        Err(e) => {
            tracing::warn!(error = %e, "Error checking hermes settings");
            json_response(
                500,
                &json!({ "error": "Failed to check hermes settings" }),
                &[],
            )
        }
    }
}

async fn apply_to_all_profiles(
    normalized_base_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
) -> Result<Response, String> {
    let profiles = list_profiles(None).await?;
    let mut results: Vec<Value> = Vec::new();
    let mut updated_count = 0usize;

    for profile in profiles {
        let profile_name = profile
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let home = resolve_hermes_home(Some(profile_name), None)?;

        let step: Result<Value, String> = async {
            let mut yaml = read_text_file(&home.config_path).await?;
            let main = parse_model_block(&yaml);

            if let Some(m) = main.as_ref() {
                if let Some(default_model) = m.default.as_deref().filter(|s| !s.is_empty()) {
                    if is_custom_provider(m.provider.as_deref()) {
                        yaml = upsert_model_block(
                            &yaml,
                            &build_model_block(default_model, normalized_base_url),
                        );
                        if let Some(del) = parse_delegation_block(&yaml) {
                            if let Some(del_model) =
                                del.model.as_deref().filter(|s| !s.is_empty())
                            {
                                if is_custom_provider(del.provider.as_deref()) {
                                    yaml = upsert_delegation_block(
                                        &yaml,
                                        &build_delegation_block(del_model, normalized_base_url),
                                    );
                                }
                            }
                        }
                        for (role, cfg) in parse_aux_roles(&yaml) {
                            if let Some(rm) = cfg.model.as_deref().filter(|s| !s.is_empty()) {
                                if is_custom_provider(cfg.provider.as_deref()) {
                                    yaml = upsert_aux_role(
                                        &yaml,
                                        &role,
                                        &build_aux_role_block(&role, rm, normalized_base_url),
                                    );
                                }
                            }
                        }
                        write_home_config(&home, &yaml).await?;
                        write_home_env(&home, api_key).await?;
                        return Ok(json!({
                            "profile": profile_name,
                            "status": "updated",
                            "model": default_model,
                        }));
                    } else {
                        let prov = m.provider.as_deref().unwrap_or("unknown");
                        return Ok(json!({
                            "profile": profile_name,
                            "status": "skipped",
                            "reason": format!("main model uses provider \"{prov}\" — configure this profile individually"),
                        }));
                    }
                }
            }

            if let Some(chosen) = model.filter(|s| !s.is_empty()) {
                yaml = upsert_model_block(&yaml, &build_model_block(chosen, normalized_base_url));
                write_home_config(&home, &yaml).await?;
                write_home_env(&home, api_key).await?;
                Ok(json!({
                    "profile": profile_name,
                    "status": "updated",
                    "model": chosen,
                }))
            } else {
                Ok(json!({
                    "profile": profile_name,
                    "status": "skipped",
                    "reason": "no main model configured",
                }))
            }
        }
        .await;

        match step {
            Ok(entry) => {
                if entry.get("status").and_then(Value::as_str) == Some("updated") {
                    updated_count += 1;
                }
                results.push(entry);
            }
            Err(e) => {
                results.push(json!({
                    "profile": profile_name,
                    "status": "failed",
                    "reason": e,
                }));
            }
        }
    }

    let skipped = results.len().saturating_sub(updated_count);
    Ok(json_response(
        200,
        &json!({
            "success": updated_count > 0,
            "bulk": true,
            "results": results,
            "updated": updated_count,
            "skipped": skipped,
            "message": format!("Updated endpoint on {updated_count} profile(s)"),
        }),
        &[],
    ))
}

/// `POST /api/cli-tools/hermes-settings`
pub async fn settings_post(
    Query(q): Query<HashMap<String, String>>,
    body_bytes: Bytes,
) -> Response {
    let result: Result<Response, String> = async {
        let body: Value = serde_json::from_slice(&body_bytes).map_err(|e| e.to_string())?;
        let base_url = non_empty_str(body.get("baseUrl"));
        let api_key = non_empty_str(body.get("apiKey"));
        let model = non_empty_str(body.get("model"));
        let audio = body
            .get("audio")
            .filter(|v| !v.is_null() && **v != Value::Bool(false));

        let mut sel: Vec<(String, String)> = body
            .get("selections")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        let r = non_empty_str(s.get("role"))?;
                        let m = non_empty_str(s.get("model"))?;
                        Some((r.to_string(), m.to_string()))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        if sel.is_empty() {
            if let Some(m) = model {
                sel.push(("default".to_string(), m.to_string()));
            }
        }

        let default_sel_model = sel
            .iter()
            .find(|(r, _)| r == "default")
            .map(|(_, m)| m.as_str());

        let Some(base_url) = base_url else {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        };
        if default_sel_model.is_none() && audio.is_none() {
            return Ok(json_response(
                400,
                &json!({ "error": "baseUrl and model are required" }),
                &[],
            ));
        }

        let audio_enabled = audio
            .and_then(|a| a.get("enabled"))
            .is_some_and(|v| truthy_flag(Some(v)));
        let audio_model = audio
            .and_then(|a| a.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if audio_enabled && audio_model.is_empty() {
            return Ok(json_response(
                400,
                &json!({ "error": "audio.model is required when enabling audio transcription" }),
                &[],
            ));
        }

        let normalized_base_url = ensure_v1(base_url);

        let apply_all = match body.get("applyToAll") {
            Some(v) if !v.is_null() => truthy_flag(Some(v)),
            _ => truthy_query_flag(q.get("applyToAll")),
        };
        if apply_all {
            return apply_to_all_profiles(&normalized_base_url, api_key, default_sel_model).await;
        }

        let profile_target = body
            .get("profile")
            .and_then(Value::as_str)
            .or_else(|| q.get("profile").map(String::as_str));
        let home = match resolve_hermes_home(profile_target, None) {
            Ok(h) => h,
            Err(err_msg) => {
                return Ok(json_response(400, &json!({ "error": err_msg }), &[]));
            }
        };
        if !home.is_default && !dir_exists(&home.dir).await {
            return Ok(json_response(
                404,
                &json!({ "error": format!("Hermes profile \"{}\" not found", home.name) }),
                &[],
            ));
        }

        let mut new_yaml = read_text_file(&home.config_path).await?;
        for (role, role_model) in &sel {
            if role == "default" {
                new_yaml = upsert_model_block(
                    &new_yaml,
                    &build_model_block(role_model, &normalized_base_url),
                );
            } else if role == "delegation" {
                new_yaml = upsert_delegation_block(
                    &new_yaml,
                    &build_delegation_block(role_model, &normalized_base_url),
                );
            } else {
                new_yaml = upsert_aux_role(
                    &new_yaml,
                    role,
                    &build_aux_role_block(role, role_model, &normalized_base_url),
                );
            }
        }
        if audio.is_some() {
            if audio_enabled {
                new_yaml = upsert_stt_9router(&new_yaml, audio_model, &normalized_base_url);
            } else if is_9router_stt(parse_stt_block(&new_yaml).as_ref()) {
                new_yaml = remove_stt_9router(&new_yaml);
            }
        }

        write_home_config(&home, &new_yaml).await?;
        write_home_env(&home, api_key).await?;

        let message = if home.is_default {
            "Hermes settings applied successfully!".to_string()
        } else {
            format!("Hermes settings applied to profile \"{}\"!", home.name)
        };

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "message": message,
                "profile": {
                    "name": home.name,
                    "dir": home.dir.to_string_lossy(),
                    "isDefault": home.is_default,
                },
                "stt9Router": is_9router_stt(parse_stt_block(&new_yaml).as_ref()),
                "configPath": home.config_path.to_string_lossy(),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error updating hermes settings");
            json_response(
                500,
                &json!({ "error": "Failed to update hermes settings" }),
                &[],
            )
        }
    }
}

/// `DELETE /api/cli-tools/hermes-settings`
pub async fn settings_delete(
    Query(q): Query<HashMap<String, String>>,
    body_bytes: Bytes,
) -> Response {
    let result: Result<Response, String> = async {
        let body = serde_json::from_slice::<Value>(&body_bytes).ok();
        let profile_target = body
            .as_ref()
            .and_then(|b| b.get("profile"))
            .and_then(Value::as_str)
            .or_else(|| q.get("profile").map(String::as_str));

        let home = match resolve_hermes_home(profile_target, None) {
            Ok(h) => h,
            Err(err_msg) => {
                return Ok(json_response(400, &json!({ "error": err_msg }), &[]));
            }
        };
        if !home.is_default && !dir_exists(&home.dir).await {
            return Ok(json_response(
                404,
                &json!({ "error": format!("Hermes profile \"{}\" not found", home.name) }),
                &[],
            ));
        }

        let mut yaml = match tokio::fs::read_to_string(&home.config_path).await {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(json_response(
                    200,
                    &json!({
                        "success": true,
                        "profile": home.name,
                        "message": "No config file to reset",
                    }),
                    &[],
                ));
            }
            Err(e) => return Err(e.to_string()),
        };

        let mut removed_model = false;
        let mut removed_delegation = false;
        let mut removed_aux: Vec<String> = Vec::new();
        let mut removed_stt = false;
        let mut kept: Vec<&str> = Vec::new();

        if let Some(main) = parse_model_block(&yaml) {
            if is_custom_provider(main.provider.as_deref()) {
                yaml = remove_model_block(&yaml);
                removed_model = true;
            } else {
                kept.push("model");
            }
        }

        if let Some(del) = parse_delegation_block(&yaml) {
            if is_custom_provider(del.provider.as_deref()) {
                yaml = remove_delegation_block(&yaml);
                removed_delegation = true;
            } else {
                kept.push("delegation");
            }
        }

        for (role, cfg) in parse_aux_roles(&yaml) {
            if is_custom_provider(cfg.provider.as_deref()) {
                yaml = remove_aux_role(&yaml, &role);
                removed_aux.push(role);
            }
        }

        if let Some(stt_cfg) = parse_stt_block(&yaml) {
            if is_9router_stt(Some(&stt_cfg)) {
                yaml = remove_stt_9router(&yaml);
                removed_stt = true;
                if parse_stt_block(&yaml).is_some() {
                    kept.push("stt");
                }
            } else {
                kept.push("stt");
            }
        }

        let cleaned = yaml.trim_start_matches('\n');
        write_home_config(&home, cleaned).await?;

        let scope = if home.is_default {
            String::new()
        } else {
            format!(" in profile \"{}\"", home.name)
        };

        Ok(json_response(
            200,
            &json!({
                "success": true,
                "profile": home.name,
                "removed": {
                    "model": removed_model,
                    "delegation": removed_delegation,
                    "auxiliary": removed_aux,
                    "stt": removed_stt,
                },
                "kept": kept,
                "message": format!("{PROVIDER_NAME} model blocks removed{scope}"),
            }),
            &[],
        ))
    }
    .await;

    match result {
        Ok(resp) => resp,
        Err(e) => {
            tracing::warn!(error = %e, "Error resetting hermes settings");
            json_response(
                500,
                &json!({ "error": "Failed to reset hermes settings" }),
                &[],
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "http://127.0.0.1:20128/v1";
    const FRESH_INSTALL: &str = "model: \"\"\nagent:\n  reasoning_effort: medium\n";
    const OTHER_STT: &str =
        "stt:\n  enabled: true\n  language: \"id\"\n  echo_transcripts: false\n  local:\n    model: base\n    auto_install: false\n";

    #[test]
    fn yaml_model_delegation_aux_stt_roundtrip() {
        let out = upsert_model_block(
            FRESH_INSTALL,
            &build_model_block("anthropic/claude-sonnet-4-6", BASE),
        );
        assert!(out.contains("default: \"anthropic/claude-sonnet-4-6\""));
        assert!(out.contains("api_key: ${OPENAI_API_KEY}"));
        assert!(!out.contains("model: \"\""));
        assert!(out.contains("reasoning_effort: medium"));

        let parsed = parse_model_block(&out).unwrap();
        assert_eq!(
            parsed.default.as_deref(),
            Some("anthropic/claude-sonnet-4-6")
        );
        assert_eq!(parsed.provider.as_deref(), Some("custom"));
        assert_eq!(parsed.base_url.as_deref(), Some(BASE));
        assert!(has_9router_fields(
            parsed.provider.as_deref(),
            parsed.base_url.as_deref()
        ));

        let mut y = upsert_delegation_block(&out, &build_delegation_block("m2", BASE));
        y = upsert_aux_role(
            &y,
            "vision",
            &build_aux_role_block("vision", "g/flash", BASE),
        );
        y = upsert_aux_role(
            &y,
            "compression",
            &build_aux_role_block("compression", "o/mini", BASE),
        );
        assert_eq!(parse_aux_roles(&y).len(), 2);
        y = remove_aux_role(&y, "vision");
        y = remove_aux_role(&y, "compression");
        assert!(parse_aux_roles(&y).is_empty());
        assert!(!y.contains("auxiliary:"));

        // STT preserves sibling settings
        let stt_y = upsert_stt_9router(OTHER_STT, "groq/whisper-large-v3", BASE);
        let stt_p = parse_stt_block(&stt_y).unwrap();
        assert!(is_9router_stt(Some(&stt_p)));
        assert_eq!(stt_p.model.as_deref(), Some("groq/whisper-large-v3"));
        assert!(stt_y.contains("language: \"id\""));
        assert!(stt_y.contains("model: base"));

        let stt_removed = remove_stt_9router(&stt_y);
        assert!(!is_9router_stt(parse_stt_block(&stt_removed).as_ref()));
        assert!(stt_removed.contains("language: \"id\""));
        assert!(stt_removed.contains("model: base"));
        assert!(!stt_removed.contains("${OPENAI_API_KEY}"));

        // Env upsert/remove
        let env = upsert_env_var("A=1\nOPENAI_API_KEY=old\nB=2\n", "OPENAI_API_KEY", "new");
        assert!(env.contains("OPENAI_API_KEY=new"));
        let env2 = remove_env_var(&env, "OPENAI_API_KEY");
        assert_eq!(env2, "A=1\nB=2\n");
    }

    #[tokio::test]
    async fn profiles_discovery() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        tokio::fs::write(
            root.join("config.yaml"),
            build_model_block("cc/sonnet", BASE),
        )
        .await
        .unwrap();

        let coder = root.join("profiles").join("coder");
        tokio::fs::create_dir_all(&coder).await.unwrap();
        tokio::fs::write(
            coder.join("config.yaml"),
            "model:\n  provider: openrouter\n  default: anthropic/claude-opus-4.7\n",
        )
        .await
        .unwrap();
        tokio::fs::write(coder.join("profile.yaml"), "display_name: Coder Bot\n")
            .await
            .unwrap();

        let bare = root.join("profiles").join("bare");
        tokio::fs::create_dir_all(&bare).await.unwrap();
        tokio::fs::write(bare.join("out.log"), "noise")
            .await
            .unwrap();

        let profiles = list_profiles(Some(root)).await.unwrap();
        let names: Vec<&str> = profiles
            .iter()
            .filter_map(|p| p.get("name").and_then(Value::as_str))
            .collect();
        assert_eq!(names, vec!["default", "coder"]);
        assert_eq!(profiles[0]["has9Router"], true);
        assert_eq!(profiles[1]["displayName"], "Coder Bot");
        assert_eq!(profiles[1]["command"], "hermes -p coder");
        assert_eq!(profiles[1]["has9Router"], false);
    }
}

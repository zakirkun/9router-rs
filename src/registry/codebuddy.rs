//! Live CodeBuddy product-config catalog (`open-sse/services/codebuddyModels.js`
//! and `open-sse/providers/codebuddyCatalog.js`).
//!
//! The gateway's `/v3/config` payload is authoritative: it publishes every
//! model's `maxInputTokens`/`maxOutputTokens`, image/reasoning/tool support,
//! `reasoning.canDisableThinking` and `reasoning.supportedEfforts`. Static
//! tables drift, so the resolver refreshes this per account (short TTL) and
//! writes the parsed metadata into a process-global store that
//! `capabilities::get_capabilities_for_model` and
//! `capabilities::get_thinking_levels` read synchronously.

use crate::registry::capabilities::{Capabilities, CapsPatch, EMPTY};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

/// `CODEBUDDY_PROVIDER_IDS`.
pub const CODEBUDDY_PROVIDER_IDS: &[&str] = &["codebuddy-cn", "codebuddy-intl"];

/// The gateway rejects these with `11102 "model service info not found"`.
const UNAVAILABLE_MODEL_IDS: &[&str] = &["glm-5.0", "glm-4.7", "hy4-preview-x"];

/// The published `maxInputTokens` ceiling is not always the default context:
/// `kimi-k2.8-preview` publishes `supportedLengths [300000, 1000000]` and only
/// reaches 1M when the request opts in, which the executor never does.
const EFFECTIVE_CONTEXT_OVERRIDES: &[(&str, i64)] = &[("kimi-k2.8-preview", 300_000)];

/// `LEGACY_ALIASES` — ids the gateway still accepts but no longer publishes.
const LEGACY_ALIASES: &[(&str, &str)] = &[
    ("hy4", "hy4std"),
    ("hy4-flash", "hy4flash"),
    ("hy4-preview", "hy4-preview-x"),
];

/// `LEGACY_PUBLISHED_MODELS` — previously published ids kept selectable.
const LEGACY_PUBLISHED_CN: &[(&str, &str)] = &[
    ("glm-5.2", "GLM-5.2"),
    ("glm-5.1", "GLM-5.1"),
    ("minimax-m3", "MiniMax-M3"),
    ("hy3", "Hy3"),
    ("hy4-preview", "Hy4-Preview"),
    ("glm-5.3", "GLM-5.3"),
    ("glm-5.3-flash", "GLM-5.3-Flash"),
    ("kimi-k3-1", "Kimi-K3"),
    ("kimi-k2.8-preview", "Kimi-K2.8-Preview"),
    ("deepseek-v4-pro", "DeepSeek-V4-Pro"),
    ("deepseek-v4.1-flash", "DeepSeek-V4.1-Flash"),
];

const LEGACY_PUBLISHED_INTL: &[(&str, &str)] = &[
    ("glm-5.2", "GLM-5.2"),
    ("glm-5.1", "GLM-5.1"),
    ("glm-5.0-turbo", "GLM-5.0-Turbo"),
    ("glm-5v-turbo", "GLM-5v-Turbo"),
    ("minimax-m3", "MiniMax-M3"),
    ("minimax-m2.7", "MiniMax-M2.7"),
    ("kimi-k2.7", "Kimi-K2.7-Code"),
    ("kimi-k2.6", "Kimi-K2.6"),
    ("kimi-k2.5", "Kimi-K2.5"),
    ("hy3-preview", "Hy3 Preview"),
    ("deepseek-v4-pro", "DeepSeek-V4-Pro"),
    ("deepseek-v4.1-flash", "DeepSeek-V4.1-Flash"),
    ("deepseek-v3-2-volc", "DeepSeek-V3.2"),
];

/// `normalizeCodeBuddyProvider(provider)` — `cbcn`/`cbai` are dashboard aliases.
pub fn normalize_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "codebuddy-cn" | "cbcn" => Some("codebuddy-cn"),
        "codebuddy-intl" | "cbai" => Some("codebuddy-intl"),
        _ => None,
    }
}

/// `normalizeCodeBuddyModelId(model)` — vendor prefix and `(level)` suffix stripped.
pub fn normalize_model_id(model: &str) -> String {
    let base = model.rsplit('/').next().unwrap_or(model);
    let trimmed = base.trim();
    match trimmed.rfind('(') {
        Some(i) if trimmed.ends_with(')') => trimmed[..i].trim().to_string(),
        _ => trimmed.to_string(),
    }
}

/// One product-config row (`normalizeCodeBuddyModel`).
#[derive(Debug, Clone)]
pub struct CodeBuddyModel {
    pub id: String,
    pub name: String,
    pub aliases: Vec<String>,
    pub caps: Capabilities,
    pub thinking_levels: Option<Vec<String>>,
}

/// `normalizeCodeBuddyModel(raw)` — `None` when the row has no usable id.
pub fn normalize_model(raw: &Value) -> Option<CodeBuddyModel> {
    let id = raw.get("id").and_then(Value::as_str)?.to_string();
    let reasoning = raw.get("reasoning").filter(|v| v.is_object());
    let reasoning_enabled = raw.get("supportsReasoning").and_then(Value::as_bool) == Some(true);
    let mut can_disable = true;
    if reasoning_enabled {
        match reasoning.and_then(|r| r.get("canDisableThinking")) {
            Some(Value::Bool(v)) => can_disable = *v,
            _ => {
                if raw.get("onlyReasoning").and_then(Value::as_bool) == Some(true) {
                    can_disable = false;
                }
            }
        }
    }

    let ctx = raw
        .get("maxInputTokens")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .map(|v| {
            EFFECTIVE_CONTEXT_OVERRIDES
                .iter()
                .find(|(id, _)| *id == raw.get("id").and_then(Value::as_str).unwrap_or(""))
                .map(|(_, over)| *over)
                .unwrap_or(v)
        });
    let max_output = raw
        .get("maxOutputTokens")
        .and_then(Value::as_i64)
        .filter(|v| *v > 0);

    let patch = CapsPatch {
        tools: (raw.get("supportsToolCall").and_then(Value::as_bool) == Some(false))
            .then_some(false),
        vision: Some(raw.get("supportsImages").and_then(Value::as_bool) == Some(true)),
        reasoning: Some(reasoning_enabled),
        thinking_format: reasoning_enabled.then_some("openai"),
        thinking_can_disable: reasoning_enabled.then_some(can_disable),
        context_window: ctx,
        max_output,
        ..EMPTY
    };

    let efforts: Vec<String> = reasoning
        .and_then(|r| r.get("supportedEfforts"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Some(CodeBuddyModel {
        name: raw
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string(),
        aliases: raw
            .get("aliases")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default(),
        // `thinkingLevels: reasoningEnabled && supportedEfforts.length ? ... : null`
        thinking_levels: (reasoning_enabled && !efforts.is_empty()).then_some(efforts),
        caps: patch.apply_over_default(),
        id,
    })
}

/// `isCodeBuddyChatModel(raw)` — media-only and unavailable rows are rejected.
pub fn is_chat_model(raw: &Value) -> bool {
    let id = raw.get("id").and_then(Value::as_str).unwrap_or_default();
    !id.is_empty()
        && id != "default"
        && !UNAVAILABLE_MODEL_IDS.contains(&id)
        && raw.get("supportsToolCall").and_then(Value::as_bool) == Some(true)
        && raw
            .get("maxInputTokens")
            .and_then(Value::as_i64)
            .is_some_and(|v| v > 0)
        && raw
            .get("maxOutputTokens")
            .and_then(Value::as_i64)
            .is_some_and(|v| v > 0)
}

/// `getCodeBuddyLegacyPublishedModels(provider)`.
pub fn legacy_published_models(provider: &str) -> Vec<(String, String)> {
    let table = match normalize_provider(provider) {
        Some("codebuddy-intl") => LEGACY_PUBLISHED_INTL,
        _ => LEGACY_PUBLISHED_CN,
    };
    table
        .iter()
        .filter(|(id, _)| !UNAVAILABLE_MODEL_IDS.contains(id))
        .map(|(id, name)| ((*id).to_string(), (*name).to_string()))
        .collect()
}

/// Parsed live catalog for one provider, with its alias index.
#[derive(Debug, Default, Clone)]
struct Catalog {
    by_model: HashMap<String, CodeBuddyModel>,
    alias_to_model: HashMap<String, String>,
}

impl Catalog {
    fn find(&self, model: &str) -> Option<&CodeBuddyModel> {
        let id = normalize_model_id(model);
        if id.is_empty() {
            return None;
        }
        let real = self.alias_to_model.get(&id).unwrap_or(&id);
        self.by_model.get(real)
    }
}

/// `__9rCodeBuddyLiveMetadata.providers` — process-global, filled by the resolver.
static STORE: LazyLock<RwLock<HashMap<String, Catalog>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// `restoreCodeBuddyCatalog(providerId, entries)`.
pub fn restore_catalog(provider: &str, entries: Vec<CodeBuddyModel>) {
    let Some(provider) = normalize_provider(provider) else {
        return;
    };
    let mut catalog = Catalog::default();
    for entry in entries {
        catalog
            .alias_to_model
            .insert(entry.id.clone(), entry.id.clone());
        for alias in &entry.aliases {
            catalog
                .alias_to_model
                .insert(alias.clone(), entry.id.clone());
        }
        catalog.by_model.insert(entry.id.clone(), entry);
    }
    for (alias, id) in LEGACY_ALIASES {
        if catalog.by_model.contains_key(*id) {
            catalog
                .alias_to_model
                .insert((*alias).to_string(), (*id).to_string());
        }
    }
    if let Ok(mut store) = STORE.write() {
        store.insert(provider.to_string(), catalog);
    }
}

/// `getCodeBuddyModelMetadata(provider, model)` — live caps and levels, if any.
pub fn model_metadata(provider: &str, model: &str) -> Option<(Capabilities, Option<Vec<String>>)> {
    let provider = normalize_provider(provider)?;
    let store = STORE.read().ok()?;
    let mut catalog = store.get(provider);
    // The intl gateway exposes the same lineup; fall back to the CN metadata
    // instead of stale static data when its config endpoint returns nothing.
    if catalog.is_none_or(|c| c.by_model.is_empty()) && provider == "codebuddy-intl" {
        catalog = store.get("codebuddy-cn");
    }
    let entry = catalog?.find(model)?;
    Some((entry.caps.clone(), entry.thinking_levels.clone()))
}

//! Provider registry: transports, model tables and alias resolution
//! (reference: `open-sse/providers/index.js`, `open-sse/config/providerModels.js`,
//! `open-sse/services/model.js`).
//!
//! The data is a compile-time snapshot of the reference registry produced by
//! `scripts/export_registry.mjs` (see MIGRATION_AUDIT.md §6.1).

pub mod capabilities;
pub mod codebuddy;
pub mod models;
pub mod replay;

use crate::formats::Format;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

pub use models::{
    find_model, get_model_strip, get_model_supported_formats, get_model_target_format,
    get_model_type, get_model_upstream_id, ModelEntry,
};

const SNAPSHOT: &str = include_str!("../../assets/registry.json");

/// Runtime HTTP transport of a provider (`PROVIDERS[id]`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Transport {
    pub base_url: Option<String>,
    pub base_urls: Vec<String>,
    pub format: Option<String>,
    pub headers: IndexMap<String, String>,
    pub quirks: Map<String, Value>,
    pub retry: Map<String, Value>,
    pub auth: Option<Value>,
    pub force_stream: bool,
    pub url_suffix: Option<String>,
    pub timeout_ms: Option<u64>,
    pub stall_timeout_ms: Option<u64>,
    pub transports: Vec<Value>,
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub token_url: Option<String>,
    pub refresh_url: Option<String>,
    pub thinking_format: Option<String>,
    /// `thinkingReplay` policy overrides (`open-sse/providers/schema.js`).
    pub thinking_replay: Map<String, Value>,
    pub no_auth: bool,
    /// Every other transport key, untouched.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Transport {
    /// Parsed wire format (`format` defaults to `openai` in the reference).
    pub fn wire_format(&self) -> Format {
        self.format
            .as_deref()
            .and_then(|f| f.parse().ok())
            .unwrap_or(Format::OpenAi)
    }

    pub fn quirk(&self, name: &str) -> bool {
        crate::translator::concerns::truthy(self.quirks.get(name))
    }
}

/// Raw registry entry metadata (`registry/{id}.js` minus transport/models/oauth).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RegistryEntry {
    pub id: String,
    pub alias: Option<String>,
    pub aliases: Vec<String>,
    pub ui_alias: Option<String>,
    pub category: Option<String>,
    pub auth_type: Option<String>,
    pub no_auth: bool,
    pub passthrough_models: bool,
    pub priority: Option<i64>,
    pub display: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Snapshot {
    registry: Vec<RegistryEntry>,
    providers: HashMap<String, Transport>,
    provider_models: HashMap<String, Vec<ModelEntry>>,
    provider_oauth: HashMap<String, Value>,
    no_auth_providers: Vec<String>,
}

/// Parsed registry with derived lookup tables.
#[derive(Debug, Default)]
pub struct Registry {
    pub entries: Vec<RegistryEntry>,
    pub providers: HashMap<String, Transport>,
    pub provider_models: HashMap<String, Vec<ModelEntry>>,
    pub provider_oauth: HashMap<String, Value>,
    alias_to_id: HashMap<String, String>,
    id_to_alias: HashMap<String, String>,
    reserved_prefixes: HashSet<String>,
    no_auth: HashSet<String>,
}

/// Media-only aliases without a registry transport entry (`MEDIA_ONLY_ALIASES`).
const MEDIA_ONLY_ALIASES: &[(&str, &str)] = &[
    ("el", "elevenlabs"),
    ("jina", "jina-ai"),
    ("jina-ai", "jina-ai"),
    ("polly", "aws-polly"),
    ("aws-polly", "aws-polly"),
];

/// App-side alias overrides (`LOCAL_PROVIDER_ALIASES` in src/sse/services/model.js).
pub const LOCAL_PROVIDER_ALIASES: &[(&str, &str)] = &[
    ("xmtp", "xiaomi-tokenplan"),
    ("xiaomi-tokenplan", "xiaomi-tokenplan"),
];

impl Registry {
    fn build(snapshot: Snapshot) -> Self {
        let mut alias_to_id: HashMap<String, String> = MEDIA_ONLY_ALIASES
            .iter()
            .map(|(a, i)| (a.to_string(), i.to_string()))
            .collect();
        let mut id_to_alias = HashMap::new();
        let mut reserved: HashSet<String> = LOCAL_PROVIDER_ALIASES
            .iter()
            .map(|(a, _)| a.to_string())
            .collect();
        for e in &snapshot.registry {
            alias_to_id.insert(e.id.clone(), e.id.clone());
            reserved.insert(e.id.clone());
            if let Some(a) = &e.alias {
                alias_to_id.insert(a.clone(), e.id.clone());
                reserved.insert(a.clone());
            }
            for a in &e.aliases {
                alias_to_id.insert(a.clone(), e.id.clone());
                reserved.insert(a.clone());
            }
            id_to_alias.insert(
                e.id.clone(),
                e.alias.clone().unwrap_or_else(|| e.id.clone()),
            );
        }
        let no_auth = snapshot.no_auth_providers.into_iter().collect();
        Self {
            entries: snapshot.registry,
            providers: snapshot.providers,
            provider_models: snapshot.provider_models,
            provider_oauth: snapshot.provider_oauth,
            alias_to_id,
            id_to_alias,
            reserved_prefixes: reserved,
            no_auth,
        }
    }
}

static REGISTRY: LazyLock<Registry> =
    LazyLock::new(|| match serde_json::from_str::<Snapshot>(SNAPSHOT) {
        Ok(s) => Registry::build(s),
        Err(err) => {
            tracing::error!(error = %err, "embedded provider registry failed to parse");
            Registry::default()
        }
    });

/// The embedded registry.
pub fn registry() -> &'static Registry {
    &REGISTRY
}

/// `PROVIDERS[provider]`.
pub fn transport(provider: &str) -> Option<&'static Transport> {
    REGISTRY.providers.get(provider)
}

/// `resolveProviderAlias(aliasOrId)` (open-sse/services/model.js).
pub fn resolve_provider_alias(alias_or_id: &str) -> String {
    REGISTRY
        .alias_to_id
        .get(alias_or_id)
        .cloned()
        .unwrap_or_else(|| alias_or_id.to_string())
}

/// `PROVIDER_ID_TO_ALIAS[id] || id`.
pub fn provider_alias(provider_id: &str) -> String {
    REGISTRY
        .id_to_alias
        .get(provider_id)
        .cloned()
        .unwrap_or_else(|| provider_id.to_string())
}

/// Built-in provider ids/aliases that user-defined node prefixes must not shadow.
pub fn is_reserved_prefix(prefix: &str) -> bool {
    REGISTRY.reserved_prefixes.contains(prefix)
}

/// `FREE_PROVIDERS[id]?.noAuth`.
pub fn is_no_auth_provider(provider_id: &str) -> bool {
    REGISTRY.no_auth.contains(provider_id)
}

/// `PROVIDER_OAUTH[id]`.
pub fn oauth_config(provider_id: &str) -> Option<&'static Value> {
    REGISTRY.provider_oauth.get(provider_id)
}

/// Registry entry by id.
pub fn entry(provider_id: &str) -> Option<&'static RegistryEntry> {
    REGISTRY.entries.iter().find(|e| e.id == provider_id)
}

/// All registered built-in provider IDs.
pub fn provider_ids() -> Vec<&'static str> {
    REGISTRY.entries.iter().map(|e| e.id.as_str()).collect()
}

/// `provider.startsWith("openai-compatible-")`.
pub fn is_openai_compatible(provider: &str) -> bool {
    provider.starts_with("openai-compatible-")
}

/// `provider.startsWith("anthropic-compatible-")`.
pub fn is_anthropic_compatible(provider: &str) -> bool {
    provider.starts_with("anthropic-compatible-")
}

/// `provider.startsWith("custom-embedding-")`.
pub fn is_custom_embedding(provider: &str) -> bool {
    provider.starts_with("custom-embedding-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_parses() {
        let r = registry();
        assert!(
            r.entries.len() > 100,
            "registry entries: {}",
            r.entries.len()
        );
        assert!(r.providers.len() > 80);
        let openai = transport("openai").unwrap();
        assert_eq!(
            openai.base_url.as_deref(),
            Some("https://api.openai.com/v1/chat/completions")
        );
        assert!(openai.force_stream);
        assert_eq!(
            transport("anthropic").unwrap().wire_format(),
            Format::Claude
        );
        assert_eq!(transport("gemini").unwrap().wire_format(), Format::Gemini);
    }

    #[test]
    fn aliases() {
        assert_eq!(resolve_provider_alias("openai"), "openai");
        assert_eq!(resolve_provider_alias("el"), "elevenlabs");
        assert_eq!(resolve_provider_alias("no-such"), "no-such");
        assert!(is_reserved_prefix("openai"));
        assert!(is_reserved_prefix("xmtp"));
        assert!(is_no_auth_provider("opencode"));
    }
}

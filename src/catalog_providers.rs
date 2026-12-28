//! Per-provider live model catalogs: discovery, 6h cache in `kv(providerModels)` and the
//! `/api/providers?include=models` payload (reference: `src/lib/modelCatalog/{discovery,sync}.js`,
//! `src/shared/utils/selectableModels.js`).

use crate::db::{Connection, Db, DbError};
use crate::state::AppState;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

/// `kv` scope holding one saved catalog per provider (`CATALOG_SCOPE`).
pub const CATALOG_SCOPE: &str = "providerModels";

/// Re-run discovery for one provider at most every 6 hours.
pub const PROVIDER_SYNC_MS: i64 = 6 * 60 * 60 * 1000;

/// How often the scheduler looks for due providers.
pub const SYNC_SCAN_MS: u64 = 60 * 1000;

/// Back-off after a failed discovery (`RETRY_DELAY_MS`).
pub const RETRY_DELAY_MS: i64 = 30 * 60 * 1000;

/// `REGISTRY_MODEL_ENDPOINTS` — registry `validateUrl`s that are also OpenAI-style catalogs.
pub const REGISTRY_MODEL_ENDPOINTS: &[&str] = &[
    "api-airforce",
    "baidu",
    "bazaarlink",
    "bluesminds",
    "deeprelay",
    "featherless",
    "kilo-gateway",
    "llm7",
    "morph",
    "opendesign-go",
    "poolside",
    "qwencloud",
    "sambanova",
    "sensenova",
    "sensenova-intl",
    "tencent",
    "tokenrouter",
    "venice",
    "xiaomi-mimo",
];

/// Remainder of `LIVE_CATALOG_PROVIDERS`.
const OTHER_LIVE_PROVIDERS: &[&str] = &[
    "cursor",
    "cline",
    "clinepass",
    "zed",
    "claude",
    "commandcode",
    "codebuddy-cn",
    "codebuddy-intl",
    "antigravity",
    "codex",
    "gemini-cli",
    "github",
    "grok-cli",
    "kiro",
    "kimchi",
    "qoder",
    "qoder-cn",
    "agnes",
    "alicode",
    "alicode-intl",
    "alims-intl",
    "anthropic",
    "atria",
    "bai",
    "byteplus",
    "cerebras",
    "chutes",
    "cohere",
    "dahl",
    "deepseek",
    "fireworks",
    "gemini",
    "groq",
    "hyperbolic",
    "minimax",
    "mistral",
    "muse",
    "nebius",
    "nous",
    "nvidia",
    "ollama",
    "ollama-local",
    "openai",
    "openrouter",
    "perplexity",
    "perplexity-agent",
    "siliconflow",
    "synthetic",
    "together",
    "tokenharbor",
    "vercel-ai-gateway",
    "volcengine-ark",
    "xai",
    "blackbox",
    "xiaomi-tokenplan",
    "glm",
    "glm-cn",
    "kimi",
    "minimax-code",
    "minimax-code-global",
    "opencode-go",
    "opencode-zen",
    "kilocode",
    "alitp-intl",
];

/// `supportsLiveCatalog(connection)`.
pub fn supports_live_catalog(conn: &Connection) -> bool {
    static SET: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
        REGISTRY_MODEL_ENDPOINTS
            .iter()
            .chain(OTHER_LIVE_PROVIDERS)
            .copied()
            .collect()
    });
    conn.is_active && SET.contains(conn.provider.as_str())
}

/// One provider's saved catalog (`kv(providerModels)` row value).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCatalog {
    pub provider: String,
    pub models: Vec<Value>,
    pub synced_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routable: Option<Vec<String>>,
}

impl ProviderCatalog {
    /// Parsed row, or `None` when it is not a usable entry for `provider`.
    fn parse(provider: &str, raw: Value) -> Option<Self> {
        if raw.get("provider").and_then(Value::as_str)? != provider
            || raw.get("models").and_then(Value::as_array)?.is_empty()
        {
            return None;
        }
        serde_json::from_value(raw).ok()
    }
}

impl Db {
    /// `readProviderCatalogs(providers)`.
    pub async fn read_provider_catalogs(
        &self,
        providers: &HashSet<String>,
    ) -> Result<HashMap<String, ProviderCatalog>, DbError> {
        if providers.is_empty() {
            return Ok(HashMap::new());
        }
        let mut out = HashMap::new();
        for (key, value) in self.kv_get_all(CATALOG_SCOPE).await? {
            if providers.contains(&key) {
                if let Some(entry) = ProviderCatalog::parse(&key, value) {
                    out.insert(key, entry);
                }
            }
        }
        Ok(out)
    }

    /// `listCatalogProviders()` — `providers` of every active connection.
    pub async fn list_catalog_providers(&self) -> Result<HashSet<String>, DbError> {
        self.call(|c| {
            let mut stmt =
                c.prepare("SELECT DISTINCT provider FROM providerConnections WHERE isActive = 1")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            Ok(rows.collect::<Result<HashSet<_>, _>>()?)
        })
        .await
    }

    /// `saveProviderCatalog(conn, catalog)` — false when the connection changed meanwhile.
    pub async fn save_provider_catalog(
        &self,
        conn: &Connection,
        catalog: &ProviderCatalog,
    ) -> Result<bool, DbError> {
        let Some(current) = self.get_provider_connection_by_id(&conn.id).await? else {
            return Ok(false);
        };
        if !current.is_active || catalog_source_changed(conn, &current) {
            return Ok(false);
        }
        let value = serde_json::to_value(catalog)?;
        self.kv_set(CATALOG_SCOPE, &catalog.provider, value).await?;
        Ok(true)
    }

    /// `forget(provider)` — drop a provider's saved catalog.
    pub async fn forget_provider_catalog(&self, provider: &str) -> Result<(), DbError> {
        self.kv_remove(CATALOG_SCOPE, provider).await
    }
}

/// `catalogSourceChanged(before, after)`: credentials or endpoint identity moved.
pub fn catalog_source_changed(before: &Connection, after: &Connection) -> bool {
    const PSD_KEYS: &[&str] = &[
        "baseUrl",
        "region",
        "kimchiEndpoint",
        "chatgptAccountId",
        "projectId",
        "antigravityAccountBinding",
    ];
    before.provider != after.provider
        || before.api_key() != after.api_key()
        || before.email != after.email
        || before.auth_type != after.auth_type
        || before.data.get("projectId") != after.data.get("projectId")
        || (before.auth_type == "access_token" && before.access_token() != after.access_token())
        || PSD_KEYS.iter().any(|k| {
            before.provider_specific_data().get(*k) != after.provider_specific_data().get(*k)
        })
}

/// Non-chat kinds the pickers must not offer as chat (`nonChatKind`).
fn non_chat_kind(model: &Value, id: &str) -> Option<&'static str> {
    match model
        .get("kind")
        .or_else(|| model.get("type"))
        .and_then(Value::as_str)
    {
        Some("image") => return Some("image"),
        Some("embedding") => return Some("embedding"),
        Some("stt") => return Some("stt"),
        Some("tts") => return Some("tts"),
        Some("video") => return Some("video"),
        Some("systemone") => return Some("systemone"),
        Some("imageToText") => return Some("imageToText"),
        _ => {}
    }
    let lower = id.to_ascii_lowercase();
    if lower.contains("embed") {
        return Some("embedding");
    }
    if lower.starts_with("whisper") || (lower.starts_with("gpt-") && lower.contains("-transcribe"))
    {
        return Some("stt");
    }
    if lower.starts_with("tts-") || (lower.starts_with("gpt-") && lower.contains("-tts")) {
        return Some("tts");
    }
    if ["gpt-image", "dall-e", "imagen-", "flux-"]
        .iter()
        .any(|p| lower.starts_with(p))
        || lower.ends_with("-image")
        || lower.ends_with("-image-preview")
    {
        return Some("image");
    }
    None
}

fn is_moderation_like(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    ["omni-moderation", "text-moderation", "sora-"]
        .iter()
        .any(|p| lower.starts_with(p))
        || (lower.starts_with("gpt-") && lower.contains("-realtime"))
}

/// `MODEL_FIELDS` — flat row fields carried straight through.
const MODEL_FIELDS: &[&str] = &[
    "upstreamModelId",
    "quotaFamily",
    "contextLength",
    "maxOutputTokens",
    "rateMultiplier",
    "description",
    "isVL",
    "isReasoning",
    "provider",
    "contextLengthInMaxMode",
    "supportsTools",
    "supportsImages",
    "supportsThinking",
    "supportsDisablingThinking",
    "supportsFastMode",
    "supportsServerSideCompaction",
    "supportedEffortLevels",
    "supportsStreamingTools",
    "supportsParallelToolCalls",
];

/// `normalizeCatalog(provider, rows)` — live rows the pickers may see.
pub fn normalize_catalog(provider: &str, rows: &[Value]) -> Vec<Value> {
    let alias = crate::registry::provider_alias(provider);
    let known: IndexMap<&str, &crate::registry::models::ModelEntry> =
        crate::registry::models::models_for_provider(&alias)
            .iter()
            .map(|m| (m.id.as_str(), m))
            .collect();

    let mut models: IndexMap<String, Value> = IndexMap::new();
    for row in rows {
        let raw = row
            .as_str()
            .or_else(|| {
                row.get("id")
                    .or_else(|| row.get("slug"))
                    .or_else(|| row.get("model"))
                    .or_else(|| row.get("name"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(raw) = raw else { continue };
        if models.contains_key(raw) || raw.chars().any(char::is_control) {
            continue;
        }
        if ["isDisabled", "disabled", "hidden"]
            .iter()
            .any(|k| crate::translator::concerns::truthy(row.get(*k)))
        {
            continue;
        }

        let original = known.get(raw).copied();
        // `original?.kind || original?.type || nonChatKind(m, id)` — a static row without
        // either falls through to the heuristics, not to an implicit `llm`.
        let kind = original
            .and_then(|m| m.kind.as_deref().or(m.model_type.as_deref()))
            .map(str::to_string)
            .or_else(|| non_chat_kind(row, raw).map(str::to_string));
        if kind.is_none() {
            if let Some(outputs) = row
                .pointer("/architecture/output_modalities")
                .and_then(Value::as_array)
            {
                if !outputs.iter().any(|v| v.as_str() == Some("text")) {
                    continue;
                }
            }
            if matches!(
                row.get("type").and_then(Value::as_str),
                Some("rerank" | "moderation" | "audio" | "realtime" | "fine-tuning")
            ) || (original.is_none() && is_moderation_like(raw))
            {
                continue;
            }
        }

        let name = [
            row.get("display_name"),
            row.get("displayName"),
            row.get("name"),
        ]
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .find(|v| !v.trim().is_empty())
        .or_else(|| original.and_then(|m| m.name.as_deref()))
        .unwrap_or(raw);

        let mut entry = Map::new();
        entry.insert("id".into(), json!(raw));
        entry.insert("name".into(), json!(name));
        if row.get("isFree") == Some(&Value::Bool(true)) {
            entry.insert("isFree".into(), json!(true));
        }
        if let Some(kind) = kind {
            entry.insert("kind".into(), json!(kind));
        }
        for key in MODEL_FIELDS {
            match row.get(*key) {
                Some(v @ (Value::String(_) | Value::Number(_) | Value::Bool(_))) => {
                    entry.insert((*key).to_string(), v.clone());
                }
                Some(Value::Array(items)) if *key == "supportedEffortLevels" => {
                    let levels: Vec<&Value> = items.iter().filter(|v| v.is_string()).collect();
                    entry.insert((*key).to_string(), json!(levels));
                }
                _ => {}
            }
        }
        if provider == "nous" {
            entry.insert("upstreamModelId".into(), json!(raw));
        }
        if (provider == "kiro" || provider == "kimchi") && row.get("capabilities").is_some() {
            entry.insert("capabilities".into(), row["capabilities"].clone());
        }
        if provider == "zed" && crate::translator::concerns::truthy(row.get("supportsTools")) {
            entry.insert("capabilities".into(), json!({ "tools": true }));
        }

        fill_catalog_limits(row, &mut entry);
        models.insert(raw.to_string(), Value::Object(entry));
    }

    // `withModelCapabilities(provider, rows)` at the tail of `normalizeCatalog`: saved rows
    // carry the registry's flat caps so consumers do not have to re-derive them.
    models
        .into_values()
        .map(|mut model| {
            let Some(obj) = model.as_object_mut() else {
                return model;
            };
            let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_string) else {
                return model;
            };
            let caps = crate::registry::capabilities::get_capabilities_for_model(provider, &id);
            if !obj.contains_key("contextLength") {
                if let Some(ctx) = caps.context_length {
                    obj.insert("contextLength".into(), json!(ctx));
                }
            }
            if provider == "minimax" && !obj.contains_key("maxOutputTokens") {
                if let Some(mo) = caps.max_output_tokens {
                    obj.insert("maxOutputTokens".into(), json!(mo));
                }
            }
            if !obj.contains_key("isVL") {
                obj.insert("isVL".into(), json!(caps.vision));
            }
            if !obj.contains_key("isReasoning") {
                obj.insert("isReasoning".into(), json!(caps.reasoning));
            }
            if let Some(levels) =
                crate::registry::capabilities::get_thinking_levels(Some(provider), &id)
            {
                if !levels.is_empty() {
                    obj.insert("thinking_levels".into(), json!(levels));
                }
            }
            model
        })
        .collect()
}

/// `model.isVL ??=` / `contextLength ??=` with the "drop non-positive" rules.
fn fill_catalog_limits(row: &Value, entry: &mut Map<String, Value>) {
    let first_num = |paths: &[&str]| {
        paths.iter().find_map(|p| {
            row.pointer(p)
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        })
    };
    fn put(entry: &mut Map<String, Value>, key: &str, value: Option<i64>) {
        match value {
            Some(v) if v > 0 => {
                entry.insert(key.to_string(), json!(v));
            }
            _ => {
                entry.remove(key);
            }
        }
    }

    let mut bool_field = |key: &str, row_key: &str, fallback: Option<&str>| {
        if entry.get(key).and_then(Value::as_bool).is_some() {
            return;
        }
        let v = row
            .get(row_key)
            .and_then(Value::as_bool)
            .or_else(|| fallback.and_then(|f| row.get(f).and_then(Value::as_bool)));
        match v {
            Some(v) => {
                entry.insert(key.to_string(), json!(v));
            }
            None => {
                entry.remove(key);
            }
        }
    };
    bool_field("isVL", "supportsImages", None);
    bool_field("isReasoning", "supportsThinking", Some("supportsReasoning"));

    // Present-but-invalid values are dropped, exactly like the `??=` + `delete` pass.
    if entry.contains_key("contextLength") {
        let v = entry.get("contextLength").and_then(Value::as_i64);
        put(entry, "contextLength", v);
    } else {
        put(
            entry,
            "contextLength",
            first_num(&[
                "/context_length",
                "/context_window",
                "/maxInputTokens",
                "/limit/context",
            ]),
        );
    }
    if entry.contains_key("maxOutputTokens") {
        let v = entry.get("maxOutputTokens").and_then(Value::as_i64);
        put(entry, "maxOutputTokens", v);
    } else {
        put(
            entry,
            "maxOutputTokens",
            first_num(&[
                "/max_output_tokens",
                "/top_provider/max_completion_tokens",
                "/limit/output",
            ]),
        );
    }
}

/// `mergeCatalogModels(provider, models)` — saved rows plus known non-chat/upstream siblings.
pub fn merge_catalog_models(provider: &str, models: &[Value]) -> Vec<Value> {
    let alias = crate::registry::provider_alias(provider);
    let mut by_id: IndexMap<String, Value> = models
        .iter()
        .filter_map(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .map(|id| (id.to_string(), m.clone()))
        })
        .collect();
    if by_id.is_empty() {
        return Vec::new();
    }
    for model in crate::registry::models::models_for_provider(&alias) {
        if by_id.contains_key(&model.id) {
            continue;
        }
        let base = model
            .upstream_model_id
            .clone()
            .or_else(|| model.id.strip_suffix("[1m]").map(str::to_string));
        if model.kind_or_default() != "llm" || base.is_some_and(|b| by_id.contains_key(&b)) {
            let name = model.name.clone().unwrap_or_else(|| model.id.clone());
            by_id.insert(model.id.clone(), json!({ "id": model.id, "name": name }));
        }
    }
    by_id.into_values().collect()
}

/// `catalogModelsByProvider(catalogs)` — the `/api/providers?include=models` payload.
pub fn catalog_models_by_provider(
    catalogs: &HashMap<String, ProviderCatalog>,
) -> Map<String, Value> {
    let mut ordered: Vec<(&String, &ProviderCatalog)> = catalogs.iter().collect();
    ordered.sort_by(|a, b| a.0.cmp(b.0));
    ordered
        .into_iter()
        .map(|(provider, entry)| {
            (
                provider.clone(),
                Value::Array(merge_catalog_models(provider, &entry.models)),
            )
        })
        .collect()
}

// ═════════════════════════════════════════════════════════════════════════════
// Scheduler + per-provider cache (`sync.js` provider pool)
// ═════════════════════════════════════════════════════════════════════════════

#[derive(Default)]
struct ProviderPool {
    synced_at: Mutex<HashMap<String, i64>>,
    retry_after: Mutex<HashMap<String, i64>>,
    last_failed: Mutex<HashMap<String, String>>,
}

static POOL: LazyLock<ProviderPool> = LazyLock::new(ProviderPool::default);
static SCHEDULER_STARTED: AtomicBool = AtomicBool::new(false);

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn map_get(map: &Mutex<HashMap<String, i64>>, key: &str) -> i64 {
    map.lock()
        .ok()
        .and_then(|m| m.get(key).copied())
        .unwrap_or(0)
}

fn map_set(map: &Mutex<HashMap<String, i64>>, key: &str, value: i64) {
    if let Ok(mut m) = map.lock() {
        m.insert(key.to_string(), value);
    }
}

fn map_remove(map: &Mutex<HashMap<String, i64>>, key: &str) {
    if let Ok(mut m) = map.lock() {
        m.remove(key);
    }
}

/// `dueForSync(provider, syncedAt)`.
fn due_for_sync(provider: &str, synced_at: Option<i64>) -> bool {
    map_get(&POOL.retry_after, provider) <= now_ms()
        && synced_at.is_none_or(|t| now_ms() - t >= PROVIDER_SYNC_MS)
}

/// `selectCatalogAccount` — healthy tier first, round-robin past the account that failed.
fn select_catalog_account(conns: &[Connection], last_failed: Option<&str>) -> Option<Connection> {
    let now = now_ms();
    let usable: Vec<&Connection> = conns
        .iter()
        .filter(|c| c.is_active)
        .filter(|c| {
            !matches!(
                c.str_field("testStatus"),
                Some("error" | "expired" | "failed" | "invalid")
            )
        })
        .filter(|c| crate::routing::fallback::earliest_model_lock_until_ms(c, now).is_none())
        .filter(|c| {
            let expires = c
                .str_field("expiresAt")
                .or_else(|| c.str_field("tokenExpiresAt"));
            let has_refresh = c.data.get("refreshToken").is_some_and(|v| !v.is_null());
            !(c.api_key().is_none()
                && !has_refresh
                && expires
                    .is_some_and(|t| crate::util::parse_iso_ms(t).is_some_and(|ms| ms <= now)))
        })
        .collect();
    let healthy = |c: &Connection| matches!(c.str_field("testStatus"), Some("active" | "success"));
    let mut ordered: Vec<&Connection> = usable.iter().copied().filter(|c| healthy(c)).collect();
    ordered.extend(usable.iter().copied().filter(|c| !healthy(c)));
    let start = last_failed
        .and_then(|id| ordered.iter().position(|c| c.id == id))
        .map_or(0, |i| if i + 1 < ordered.len() { i + 1 } else { 0 });
    ordered.get(start).map(|c| (*c).clone())
}

/// `refreshProvider(provider)` — discover with the chosen account and persist the result.
async fn refresh_provider(state: &AppState, provider: &str) -> Option<ProviderCatalog> {
    let connections = state
        .db
        .get_provider_connections(crate::db::ConnectionFilter {
            provider: Some(provider.to_string()),
            is_active: Some(true),
        })
        .await
        .ok()?;
    let last_failed = POOL
        .last_failed
        .lock()
        .ok()
        .and_then(|m| m.get(provider).cloned());
    let conn = select_catalog_account(&connections, last_failed.as_deref())?;
    if let Ok(mut m) = POOL.last_failed.lock() {
        m.insert(provider.to_string(), conn.id.clone());
    }

    let creds = crate::types::Credentials::from_connection(&conn);
    let (models, warning) =
        crate::server::api::providers_ext::discover_live_models(state, &conn, creds).await?;
    // A warning means the resolver fell back to its static seed: nothing worth persisting.
    if models.is_empty() || warning.is_some() {
        return None;
    }
    let models = normalize_catalog(provider, &models);
    let entry = ProviderCatalog {
        provider: provider.to_string(),
        models,
        synced_at: now_ms(),
        routable: None,
    };
    match state.db.save_provider_catalog(&conn, &entry).await {
        Ok(true) => {
            map_set(&POOL.synced_at, provider, entry.synced_at);
            if let Ok(mut m) = POOL.last_failed.lock() {
                m.remove(provider);
            }
            map_remove(&POOL.retry_after, provider);
            Some(entry)
        }
        Ok(false) => None,
        Err(err) => {
            tracing::warn!(provider, error = %err, "[modelCatalog] could not save models");
            None
        }
    }
}

/// `getProviderCatalog(provider, force)` — saved catalog, refreshed when due.
pub async fn get_provider_catalog(
    state: &AppState,
    provider: &str,
    force: bool,
) -> Option<ProviderCatalog> {
    let mut set = HashSet::new();
    set.insert(provider.to_string());
    let previous = state
        .db
        .read_provider_catalogs(&set)
        .await
        .ok()
        .and_then(|mut map| map.remove(provider));
    if let Some(prev) = &previous {
        map_set(&POOL.synced_at, provider, prev.synced_at);
    }
    if !force && !due_for_sync(provider, previous.as_ref().map(|p| p.synced_at)) {
        return previous;
    }

    // Concurrent callers for one provider share the single in-flight discovery.
    static LOCKS: LazyLock<Mutex<HashMap<String, std::sync::Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    let lock = LOCKS
        .lock()
        .ok()
        .map(|mut m| {
            std::sync::Arc::clone(
                m.entry(provider.to_string())
                    .or_insert_with(|| std::sync::Arc::new(tokio::sync::Mutex::new(()))),
            )
        })
        .unwrap_or_else(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));
    let _guard = lock.lock().await;

    if !force && now_ms() - map_get(&POOL.synced_at, provider) < PROVIDER_SYNC_MS {
        if let Ok(mut map_outer) = state.db.read_provider_catalogs(&set).await {
            if let Some(fresh) = map_outer.remove(provider) {
                return Some(fresh);
            }
        }
    }

    match refresh_provider(state, provider).await {
        Some(entry) => Some(entry),
        None => {
            map_set(&POOL.retry_after, provider, now_ms() + RETRY_DELAY_MS);
            previous
        }
    }
}

/// `startProviderModelSync()` - rescan for due providers every minute.
pub fn start_provider_catalog_sync(state: AppState) {
    if SCHEDULER_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        loop {
            if let Ok(active) = state.db.list_catalog_providers().await {
                let active: Vec<String> = active
                    .into_iter()
                    .filter(|p| {
                        REGISTRY_MODEL_ENDPOINTS.contains(&p.as_str())
                            || OTHER_LIVE_PROVIDERS.contains(&p.as_str())
                    })
                    .collect();
                for provider in active {
                    let synced = map_get(&POOL.synced_at, &provider);
                    if due_for_sync(&provider, Some(synced).filter(|&t| t > 0)) {
                        let _ = get_provider_catalog(&state, &provider, false).await;
                    }
                }
            }
            tokio::select! {
                _ = state.shutdown_notify.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(SYNC_SCAN_MS)) => {}
            }
        }
        SCHEDULER_STARTED.store(false, Ordering::Release);
    });
}

/// `__routerModelSync.forget(provider)` — drop the in-memory freshness markers so the next
/// read re-discovers. (`enqueue` is unnecessary: the scheduler rescans every 60s and
/// `GET /api/providers/{id}/models` refreshes any provider that is due.)
pub fn forget_provider(provider: &str) {
    map_remove(&POOL.synced_at, provider);
    map_remove(&POOL.retry_after, provider);
    if let Ok(mut m) = POOL.last_failed.lock() {
        m.remove(provider);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_chat_kind_matches_reference_heuristics() {
        let row = json!({});
        assert_eq!(non_chat_kind(&row, "text-embedding-3"), Some("embedding"));
        assert_eq!(non_chat_kind(&row, "whisper-1"), Some("stt"));
        assert_eq!(non_chat_kind(&row, "gpt-4o-transcribe"), Some("stt"));
        assert_eq!(non_chat_kind(&row, "tts-1"), Some("tts"));
        assert_eq!(non_chat_kind(&row, "gpt-image-1"), Some("image"));
        assert_eq!(non_chat_kind(&row, "dall-e-3"), Some("image"));
        assert_eq!(non_chat_kind(&row, "flux-pro"), Some("image"));
        assert_eq!(non_chat_kind(&row, "gpt-4o"), None);
        assert_eq!(
            non_chat_kind(&json!({ "kind": "video" }), "veo-3"),
            Some("video")
        );
    }

    #[test]
    fn normalize_drops_hidden_duplicates_and_unkinded_non_chat_rows() {
        let rows = vec![
            json!({ "id": "glm-5.4" }),
            json!({ "id": "glm-5.4" }),
            json!({ "id": "hidden-model", "hidden": true }),
            // Kinded rows survive with their kind, they are not chat.
            json!({ "id": "text-embedding-3-large" }),
            // Unkinded moderation/realtime rows are dropped.
            json!({ "id": "omni-moderation-latest" }),
            json!({ "id": "qwen3.8-27b", "display_name": "Qwen 3.8 27B", "contextLength": 262144 }),
        ];
        let out = normalize_catalog("groq", &rows);
        let ids: Vec<&str> = out.iter().filter_map(|m| m["id"].as_str()).collect();
        assert_eq!(
            ids,
            vec!["glm-5.4", "text-embedding-3-large", "qwen3.8-27b"]
        );
        assert_eq!(out[1]["kind"], json!("embedding"));
        assert_eq!(out[2]["name"], json!("Qwen 3.8 27B"));
        assert_eq!(out[2]["contextLength"], json!(262144));
    }

    #[test]
    fn normalize_maps_openai_shaped_limits() {
        let rows = vec![json!({
            "id": "some-vision-model",
            "supportsImages": true,
            "supportsThinking": true,
            "context_length": 200000,
            "top_provider": { "max_completion_tokens": 64000 },
        })];
        let out = normalize_catalog("openrouter", &rows);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["name"], json!("some-vision-model"));
        assert_eq!(out[0]["isVL"], json!(true));
        assert_eq!(out[0]["isReasoning"], json!(true));
        assert_eq!(out[0]["contextLength"], json!(200000));
        assert_eq!(out[0]["maxOutputTokens"], json!(64000));
    }

    #[test]
    fn provider_catalog_round_trips_through_kv_shape() {
        let entry = ProviderCatalog {
            provider: "groq".into(),
            models: vec![json!({ "id": "qwen/qwen3.8-27b" })],
            synced_at: 42,
            routable: Some(vec!["qwen/qwen3.8-27b".into()]),
        };
        let value = serde_json::to_value(&entry).expect("serialize");
        let parsed = ProviderCatalog::parse("groq", value.clone()).expect("parse");
        assert_eq!(parsed.synced_at, 42);
        assert_eq!(parsed.routable, Some(vec!["qwen/qwen3.8-27b".to_string()]));
        // Rows keyed for another provider, or without models, are ignored.
        assert!(ProviderCatalog::parse("openai", value).is_none());
        assert!(
            ProviderCatalog::parse("groq", json!({ "provider": "groq", "models": [] })).is_none()
        );
    }

    #[test]
    fn merge_keeps_non_chat_and_upstream_siblings_only() {
        let saved = vec![json!({ "id": "glm-5.4", "name": "GLM 5.4" })];
        let merged = merge_catalog_models("unknown-provider-xyz", &saved);
        assert_eq!(merged.len(), 1);
        let merged = merge_catalog_models("groq", &saved);
        assert!(merged.iter().any(|m| m["id"] == json!("glm-5.4")));
    }

    #[test]
    fn due_for_sync_honours_interval_and_backoff() {
        let provider = "test-provider-due";
        map_remove(&POOL.retry_after, provider);
        assert!(due_for_sync(provider, None));
        assert!(due_for_sync(
            provider,
            Some(now_ms() - PROVIDER_SYNC_MS - 1)
        ));
        assert!(!due_for_sync(provider, Some(now_ms())));
        map_set(&POOL.retry_after, provider, now_ms() + 60_000);
        assert!(!due_for_sync(provider, None));
        map_remove(&POOL.retry_after, provider);
    }
}

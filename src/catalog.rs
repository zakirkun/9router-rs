//! Daily model catalog sync from `models.dev` plus runtime capability/pricing overrides
//! (`model-catalog.json`) and user-declared custom model capabilities (`customModels` KV)
//! (reference: `src/lib/modelCatalog/sync.js`, `open-sse/providers/catalogOverride.js`,
//! `open-sse/providers/customCapsOverride.js`).

use crate::db::Db;
use crate::pricing::{LongContextTier, ModelPricing};
use crate::registry;
use crate::state::AppState;
use arc_swap::ArcSwap;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, SystemTime};
use tokio::sync::Notify;

/// Upstream catalog endpoint.
pub const CATALOG_URL: &str = "https://models.dev/api.json";

/// Schema version written into `model-catalog.json`.
/// Older versions are rebuilt even when the upstream ETag is unchanged;
/// v3 also carries per-provider list prices read by pricing resolution.
pub const CATALOG_VERSION: u32 = 3;

/// Daily refresh interval (24 hours).
pub const SYNC_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;

/// Initial delay after server boot before the first sync (60 seconds).
pub const STARTUP_DELAY_MS: u64 = 60 * 1000;

/// Retry delay after a failed sync attempt (30 minutes).
pub const RETRY_DELAY_MS: u64 = 30 * 60 * 1000;

/// HTTP fetch timeout for downloading `models.dev/api.json` (60 seconds).
pub const FETCH_TIMEOUT_MS: u64 = 60_000;

/// Ignore context/output limit differences below 10%: gateways round 200000 vs 202752.
pub const LIMIT_TOLERANCE: f64 = 0.1;

/// Synced delta catalog filename stored in `<data_dir>/model-catalog.json`.
pub const CATALOG_FILENAME: &str = "model-catalog.json";

/// Trimmed upstream catalog filename stored in `<data_dir>/model-catalog-raw.json`.
pub const CATALOG_RAW_FILENAME: &str = "model-catalog-raw.json";

/// 9router provider id -> models.dev provider id (exact 13 entries from `sync.js`).
pub const PROVIDER_ALIASES: &[(&str, &str)] = &[
    ("github", "github-copilot"),
    ("glm", "zai"),
    ("glm-cn", "zhipuai"),
    ("claude", "anthropic"),
    ("gemini", "google"),
    ("kimi", "moonshotai"),
    ("kimi-cn", "moonshotai-cn"),
    ("qwen", "alibaba"),
    ("qwen-cn", "alibaba-cn"),
    ("zhipu", "zhipuai"),
    ("hunyuan", "tencent"),
    ("doubao", "volcengine"),
    ("cloudflare-ai", "cloudflare-workers-ai"),
];

/// `models.dev` input modality name -> 9router capability key.
pub const MODALITY_BY_INPUT: &[(&str, &str)] = &[
    ("image", "vision"),
    ("pdf", "pdf"),
    ("audio", "audioInput"),
    ("video", "videoInput"),
];

/// Look up the upstream `models.dev` provider id for a local 9router provider id.
pub fn provider_upstream_alias(local_provider: &str) -> Option<&'static str> {
    PROVIDER_ALIASES
        .iter()
        .find_map(|&(local, upstream)| (local == local_provider).then_some(upstream))
}

/// Normalize a model id to its bare lowercase base id:
/// `"zai-org/GLM-4.6V:free"` -> `"glm-4.6v"`.
pub fn base_id(model_id: &str) -> String {
    if model_id.is_empty() {
        return String::new();
    }
    let without_vendor = model_id.rsplit('/').next().unwrap_or(model_id);
    let lower = without_vendor.to_lowercase();
    lower.split(':').next().unwrap_or(&lower).to_string()
}

/// Modality flags declared by a gateway in `model-catalog.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct CatalogModalities {
    #[serde(skip_serializing_if = "is_false")]
    pub vision: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub pdf: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub audio_input: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub video_input: bool,
}

impl CatalogModalities {
    pub fn is_empty(&self) -> bool {
        !self.vision && !self.pdf && !self.audio_input && !self.video_input
    }
}

/// Context and output token limits recorded per provider+model in `model-catalog.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct CatalogLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output: Option<i64>,
}

impl CatalogLimits {
    pub fn is_empty(&self) -> bool {
        self.context_window.is_none() && self.max_output.is_none()
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Parsed runtime view of `model-catalog.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CatalogData {
    pub models: IndexMap<String, CatalogModalities>,
    pub providers: IndexMap<String, IndexMap<String, CatalogLimits>>,
    pub prices: IndexMap<String, ModelPricing>,
}

/// On-disk envelope for `model-catalog.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogFileEnvelope {
    pub v: u32,
    pub etag: Option<String>,
    pub synced_at: i64,
    pub models: IndexMap<String, CatalogModalities>,
    pub providers: IndexMap<String, IndexMap<String, CatalogLimits>>,
    pub prices: IndexMap<String, ModelPricing>,
}

/// Snapshot of one registered model's static baseline capabilities for delta computation.
#[derive(Debug, Clone)]
pub struct CatalogEntrySnapshot {
    pub provider: String,
    pub model: String,
    pub context_length: Option<i64>,
    pub current_context_window: i64,
    pub current_max_output: i64,
}

/// Result summary of one `sync_model_catalog` run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum CatalogSyncResult {
    Unchanged,
    Updated {
        etag: Option<String>,
        bytes: usize,
        models: usize,
        providers: usize,
    },
}

/// Snapshot returned by `GET /api/models/catalog-sync`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSyncState {
    pub running: bool,
    pub last_sync: Option<i64>,
    pub last_error: Option<String>,
    pub last_result: Option<CatalogSyncResult>,
    pub etag: Option<String>,
    pub file_version: Option<u32>,
    pub file: String,
    pub url: String,
    pub interval_ms: u64,
}

/// File-level summary nested under `catalog` in `GET /api/models/catalog-sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogFileSummary {
    pub synced_at: Option<i64>,
    pub models: usize,
    pub providers: usize,
    pub bytes: u64,
}

/// User-declared capabilities for a custom model (`customModels` KV).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomCaps {
    pub vision: bool,
    pub pdf: bool,
    pub audio_input: bool,
    pub video_input: bool,
    pub image_output: bool,
    pub audio_output: bool,
    pub search: bool,
    pub tools: bool,
    pub reasoning: bool,
    pub context_window: Option<i64>,
    pub max_output: Option<i64>,
}

impl CustomCaps {
    pub fn is_empty(&self) -> bool {
        !self.vision
            && !self.pdf
            && !self.audio_input
            && !self.video_input
            && !self.image_output
            && !self.audio_output
            && !self.search
            && !self.tools
            && !self.reasoning
            && self.context_window.is_none()
            && self.max_output.is_none()
    }

    pub fn from_json_object(obj: &Map<String, Value>) -> Option<Self> {
        let mut caps = Self::default();
        // Only an explicit `true` turns a boolean capability on: untouched `false`
        // checkboxes mean "not declared", matching `customCapsOverride.js`.
        if obj.get("vision") == Some(&Value::Bool(true)) {
            caps.vision = true;
        }
        if obj.get("pdf") == Some(&Value::Bool(true)) {
            caps.pdf = true;
        }
        if obj.get("audioInput") == Some(&Value::Bool(true)) {
            caps.audio_input = true;
        }
        if obj.get("videoInput") == Some(&Value::Bool(true)) {
            caps.video_input = true;
        }
        if obj.get("imageOutput") == Some(&Value::Bool(true)) {
            caps.image_output = true;
        }
        if obj.get("audioOutput") == Some(&Value::Bool(true)) {
            caps.audio_output = true;
        }
        if obj.get("search") == Some(&Value::Bool(true)) {
            caps.search = true;
        }
        if obj.get("tools") == Some(&Value::Bool(true)) {
            caps.tools = true;
        }
        if obj.get("reasoning") == Some(&Value::Bool(true))
            || obj.get("thinking") == Some(&Value::Bool(true))
        {
            caps.reasoning = true;
        }
        if let Some(cw) = positive_i64(obj.get("contextWindow")) {
            caps.context_window = Some(cw);
        }
        if let Some(mo) = positive_i64(obj.get("maxOutput")) {
            caps.max_output = Some(mo);
        }
        if caps.is_empty() {
            None
        } else {
            Some(caps)
        }
    }
}

fn positive_i64(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_f64().filter(|f| f.is_finite() && *f > 0.0)?;
    Some(n as i64)
}

#[derive(Debug, Default)]
struct CustomCapsIndex {
    providers: HashMap<String, HashMap<String, CustomCaps>>,
    prefixes: HashMap<String, HashMap<String, CustomCaps>>,
}

#[derive(Debug, Default)]
struct SyncInnerState {
    running: bool,
    last_sync: Option<i64>,
    last_error: Option<String>,
    last_result: Option<CatalogSyncResult>,
    etag: Option<String>,
    file_version: Option<u32>,
}

#[derive(Default)]
struct CatalogDiskCache {
    data: CatalogData,
    file: Option<PathBuf>,
    mtime: Option<SystemTime>,
}

static CATALOG_DIR: LazyLock<RwLock<Option<PathBuf>>> = LazyLock::new(|| RwLock::new(None));
static CATALOG_CACHE: LazyLock<ArcSwap<CatalogDiskCache>> =
    LazyLock::new(|| ArcSwap::from_pointee(CatalogDiskCache::default()));
static CATALOG_DIRTY: AtomicBool = AtomicBool::new(false);
static CATALOG_SOURCE_ENABLED: AtomicBool = AtomicBool::new(true);

static CUSTOM_CAPS_CACHE: LazyLock<ArcSwap<CustomCapsIndex>> =
    LazyLock::new(|| ArcSwap::from_pointee(CustomCapsIndex::default()));

static SYNC_STATE: LazyLock<Mutex<SyncInnerState>> =
    LazyLock::new(|| Mutex::new(SyncInnerState::default()));

static SYNC_TASK_STARTED: AtomicBool = AtomicBool::new(false);
static SYNC_STOP_NOTIFY: LazyLock<Arc<Notify>> = LazyLock::new(|| Arc::new(Notify::new()));
static SYNC_TASK_HANDLE: LazyLock<Mutex<Option<tokio::task::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(None));

/// Full path to `<data_dir>/model-catalog.json`.
pub fn catalog_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CATALOG_FILENAME)
}

/// Full path to `<data_dir>/model-catalog-raw.json`.
pub fn catalog_raw_file_path(data_dir: &Path) -> PathBuf {
    data_dir.join(CATALOG_RAW_FILENAME)
}

/// Atomic file write (`<file>.tmp` + `rename`) matching `writeAtomic` in `sync.js`.
pub fn write_atomic(file: &Path, contents: &str) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = PathBuf::from(format!("{}.tmp", file.display()));
    std::fs::write(&tmp, contents)?;
    std::fs::rename(&tmp, file)?;
    Ok(())
}

/// Trimmed copy of the upstream `models.dev` catalog for `model-catalog-raw.json`
/// (`slim(catalog)` in `sync.js`).
pub fn slim(catalog: &Value) -> Value {
    let mut out = Map::new();
    let Some(providers) = catalog.as_object() else {
        return Value::Object(out);
    };
    for (provider_id, provider) in providers {
        let mut models_out = Map::new();
        if let Some(models) = provider.get("models").and_then(Value::as_object) {
            for (model_id, model) in models {
                let mut m_obj = Map::new();
                let inputs: Vec<Value> = model
                    .pointer("/modalities/input")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter(|x| x.as_str() != Some("text"))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                m_obj.insert("i".into(), Value::Array(inputs));
                if let Some(ctx) = model.pointer("/limit/context") {
                    m_obj.insert("c".into(), ctx.clone());
                }
                if let Some(out_lim) = model.pointer("/limit/output") {
                    m_obj.insert("o".into(), out_lim.clone());
                }
                if let Some(reasoning) = model.get("reasoning") {
                    if crate::translator::concerns::truthy(Some(reasoning)) {
                        m_obj.insert("r".into(), reasoning.clone());
                    }
                }
                models_out.insert(model_id.clone(), Value::Object(m_obj));
            }
        }
        out.insert(provider_id.clone(), Value::Object(models_out));
    }
    Value::Object(out)
}

fn finite_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// Convert a `models.dev` `cost` object (USD per 1M tokens) into `ModelPricing`
/// (`toPricing(cost)` in `sync.js`).
pub fn to_pricing(cost: &Value) -> Option<ModelPricing> {
    let obj = cost.as_object()?;
    let input = finite_f64(obj.get("input"))?;
    let output = finite_f64(obj.get("output"))?;
    let reasoning = finite_f64(obj.get("reasoning")).unwrap_or(output);
    let cached = finite_f64(obj.get("cache_read"));
    let cache_creation = finite_f64(obj.get("cache_write"));

    let long_context = obj
        .get("tiers")
        .and_then(Value::as_array)
        .and_then(|tiers| {
            tiers.iter().find_map(|t| {
                let t_obj = t.as_object()?;
                let tier_meta = t_obj.get("tier")?.as_object()?;
                if tier_meta.get("type").and_then(Value::as_str) != Some("context") {
                    return None;
                }
                let threshold = finite_f64(tier_meta.get("size"))?;
                let t_input = finite_f64(t_obj.get("input"))?;
                let t_output = finite_f64(t_obj.get("output"))?;
                let t_reasoning = finite_f64(t_obj.get("reasoning")).unwrap_or(t_output);
                Some(LongContextTier {
                    threshold,
                    input: Some(t_input),
                    output: Some(t_output),
                    cached: finite_f64(t_obj.get("cache_read")),
                    reasoning: Some(t_reasoning),
                    cache_creation: finite_f64(t_obj.get("cache_write")),
                    cache_creation_1h: None,
                })
            })
        });

    Some(ModelPricing {
        input,
        output,
        cached,
        reasoning: Some(reasoning),
        cache_creation,
        cache_creation_1h: None,
        long_context,
    })
}

/// Compute the compact capability/limit/price delta against hand-written registry entries
/// (`build(catalog, entries)` in `sync.js`).
pub fn build_catalog_delta(catalog: &Value, entries: &[CatalogEntrySnapshot]) -> CatalogData {
    let Some(catalog_obj) = catalog.as_object() else {
        return CatalogData::default();
    };

    // Upstream provider id -> local ids backed by it.
    let mut local_ids: HashMap<String, Vec<String>> = HashMap::new();
    let mut registry_ids: HashSet<&str> = HashSet::new();
    for entry in entries {
        registry_ids.insert(entry.provider.as_str());
        let upstream_id = provider_upstream_alias(&entry.provider).unwrap_or(&entry.provider);
        let locals = local_ids.entry(upstream_id.to_string()).or_default();
        if !locals.iter().any(|existing| existing == &entry.provider) {
            locals.push(entry.provider.clone());
        }
    }

    let mut by_provider: HashMap<&str, IndexMap<String, &Value>> = HashMap::new();
    let mut providers: IndexMap<String, IndexMap<String, CatalogLimits>> = IndexMap::new();
    let mut models: IndexMap<String, CatalogModalities> = IndexMap::new();
    let mut prices: IndexMap<String, ModelPricing> = IndexMap::new();

    for (provider_id, provider) in catalog_obj {
        let default_locals = [provider_id.clone()];
        let locals: &[String] = local_ids
            .get(provider_id.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&default_locals);
        let mut models_by_id: IndexMap<String, &Value> = IndexMap::new();
        let mut seen: HashSet<String> = HashSet::new();

        if let Some(provider_models) = provider.get("models").and_then(Value::as_object) {
            for (model_id, model) in provider_models {
                let id = base_id(model_id);
                models_by_id.insert(id.clone(), model);

                // Custom gateways can use an unlisted catalog provider ID as their public prefix.
                if !registry_ids.contains(provider_id.as_str()) {
                    let context = positive_i64(model.pointer("/limit/context"));
                    let output = positive_i64(model.pointer("/limit/output"));
                    let limits = CatalogLimits {
                        context_window: context,
                        max_output: output,
                    };
                    if !limits.is_empty() {
                        providers
                            .entry(provider_id.clone())
                            .or_default()
                            .insert(model_id.clone(), limits);
                    }
                }

                // Deduplicate variants normalizing to the same base id (e.g. `:1024`, `:8192`).
                if !seen.insert(id.clone()) {
                    continue;
                }

                if let Some(pricing) = model.get("cost").and_then(to_pricing) {
                    for local in locals {
                        prices.insert(format!("{local}:{id}"), pricing.clone());
                    }
                    if !locals.iter().any(|l| l == provider_id) {
                        prices.insert(format!("{provider_id}:{id}"), pricing);
                    }
                }

                let mut declared = CatalogModalities::default();
                if let Some(inputs) = model.pointer("/modalities/input").and_then(Value::as_array) {
                    for input in inputs {
                        if let Some(s) = input.as_str() {
                            match s {
                                "image" => declared.vision = true,
                                "pdf" => declared.pdf = true,
                                "audio" => declared.audio_input = true,
                                "video" => declared.video_input = true,
                                _ => {}
                            }
                        }
                    }
                }
                if !declared.is_empty() {
                    for local in locals {
                        models.insert(format!("{local}:{id}"), declared.clone());
                    }
                    if !locals.iter().any(|l| l == provider_id) {
                        models.insert(format!("{provider_id}:{id}"), declared);
                    }
                }
            }
        }
        by_provider.insert(provider_id.as_str(), models_by_id);
    }

    // Per-provider limit deltas against hand-written registry capabilities.
    for entry in entries {
        let alias = provider_upstream_alias(&entry.provider);
        let upstream = if catalog_obj.contains_key(&entry.provider) {
            Some(entry.provider.as_str())
        } else {
            alias.filter(|a| catalog_obj.contains_key(*a))
        };
        let Some(up_id) = upstream else {
            continue;
        };
        let Some(up_entry) = by_provider
            .get(up_id)
            .and_then(|m| m.get(&base_id(&entry.model)))
        else {
            continue;
        };

        let mut delta = CatalogLimits::default();
        if let Some(ctx) = finite_f64(up_entry.pointer("/limit/context")).filter(|&v| v > 0.0) {
            let cur = entry.current_context_window as f64;
            let diff_exceeds = if cur > 0.0 {
                (ctx - cur).abs() / cur > LIMIT_TOLERANCE
            } else {
                true
            };
            if entry.context_length.is_none() && diff_exceeds {
                delta.context_window = Some(ctx as i64);
            }
        }
        if let Some(out) = finite_f64(up_entry.pointer("/limit/output")).filter(|&v| v > 0.0) {
            let cur = entry.current_max_output as f64;
            let diff_exceeds = if cur > 0.0 {
                (out - cur).abs() / cur > LIMIT_TOLERANCE
            } else {
                true
            };
            if diff_exceeds {
                delta.max_output = Some(out as i64);
            }
        }
        if !delta.is_empty() {
            providers
                .entry(entry.provider.clone())
                .or_default()
                .insert(entry.model.clone(), delta);
        }
    }

    // Unlisted MiniMax models inherit limits from MiniMax itself.
    let registered_minimax: HashSet<String> = entries
        .iter()
        .filter(|e| e.provider == "minimax")
        .map(|e| base_id(&e.model))
        .collect();
    if let Some(mm_models) = by_provider.get("minimax") {
        for (id, entry) in mm_models {
            if registered_minimax.contains(id) {
                continue;
            }
            let limits = CatalogLimits {
                context_window: positive_i64(entry.pointer("/limit/context")),
                max_output: positive_i64(entry.pointer("/limit/output")),
            };
            if !limits.is_empty() {
                providers
                    .entry("minimax".to_string())
                    .or_default()
                    .insert(id.clone(), limits);
            }
        }
    }

    CatalogData {
        models,
        providers,
        prices,
    }
}

/// Snapshot every built-in registry model with its purely static (hand-written)
/// capabilities so repeated syncs never erase previous deltas (`collectEntries` in `sync.js`).
pub fn collect_registry_entries() -> Vec<CatalogEntrySnapshot> {
    let mut entries = Vec::new();
    for provider in &registry::registry().entries {
        let alias = provider.alias.as_deref().unwrap_or(provider.id.as_str());
        for model in registry::models::models_for_provider(alias) {
            let caps =
                registry::capabilities::get_capabilities_for_model_static(&provider.id, &model.id);
            let context_length = model
                .extra
                .get("contextLength")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0);
            entries.push(CatalogEntrySnapshot {
                provider: provider.id.clone(),
                model: model.id.clone(),
                context_length,
                current_context_window: caps.context_length.unwrap_or(200_000),
                current_max_output: caps.max_output_tokens.unwrap_or(64_000),
            });
        }
    }
    entries
}

// ── Runtime catalog override cache (catalogOverride.js) ──────────────────────

/// Configure the catalog data directory, load `<data_dir>/model-catalog.json` if present,
/// and restore persisted ETag / schema version metadata.
pub fn init_catalog(data_dir: &Path) {
    if let Ok(mut guard) = CATALOG_DIR.write() {
        *guard = Some(data_dir.to_path_buf());
    }
    CATALOG_SOURCE_ENABLED.store(true, Ordering::Release);
    load_catalog_from_dir(data_dir);
    restore_etag(data_dir);
}

/// Enable or disable the installed runtime catalog source (mirrors `setCatalogSource`).
pub fn set_catalog_source_enabled(enabled: bool) {
    CATALOG_SOURCE_ENABLED.store(enabled, Ordering::Release);
}

/// Force the next lookup (or reload) to re-read `model-catalog.json` from disk.
pub fn invalidate_catalog() {
    CATALOG_DIRTY.store(true, Ordering::Release);
}

/// Replace the in-memory catalog override cache directly (used after sync and in tests).
pub fn set_catalog_data(data: CatalogData) {
    CATALOG_DIRTY.store(false, Ordering::Release);
    CATALOG_CACHE.store(Arc::new(CatalogDiskCache {
        data,
        file: CATALOG_DIR
            .read()
            .ok()
            .and_then(|g| g.as_ref().map(|d| catalog_file_path(d))),
        mtime: None,
    }));
}

/// Load `<data_dir>/model-catalog.json` into the global `ArcSwap` cache.
pub fn load_catalog_from_dir(data_dir: &Path) -> bool {
    let file = catalog_file_path(data_dir);
    let Ok(meta) = std::fs::metadata(&file) else {
        CATALOG_DIRTY.store(false, Ordering::Release);
        CATALOG_CACHE.store(Arc::new(CatalogDiskCache {
            data: CatalogData::default(),
            file: Some(file),
            mtime: None,
        }));
        return false;
    };
    let mtime = meta.modified().ok();
    let parsed = std::fs::read_to_string(&file)
        .ok()
        .and_then(|raw| serde_json::from_str::<CatalogData>(&raw).ok())
        .unwrap_or_default();
    CATALOG_DIRTY.store(false, Ordering::Release);
    CATALOG_CACHE.store(Arc::new(CatalogDiskCache {
        data: parsed,
        file: Some(file),
        mtime,
    }));
    true
}

fn load_catalog_cache() -> arc_swap::Guard<Arc<CatalogDiskCache>> {
    if CATALOG_DIRTY.swap(false, Ordering::AcqRel) {
        if let Some(dir) = CATALOG_DIR.read().ok().and_then(|g| g.clone()) {
            let file = catalog_file_path(&dir);
            let current = CATALOG_CACHE.load();
            let disk_mtime = std::fs::metadata(&file)
                .ok()
                .and_then(|m| m.modified().ok());
            if current.file.as_ref() != Some(&file) || current.mtime != disk_mtime {
                load_catalog_from_dir(&dir);
            }
        }
    }
    CATALOG_CACHE.load()
}

/// Look up synced input modalities for `(provider, model)` (`getCatalogModalities`).
pub fn get_catalog_modalities(provider: &str, model: &str) -> Option<CatalogModalities> {
    if provider.is_empty() || !CATALOG_SOURCE_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let cache = load_catalog_cache();
    if cache.data.models.is_empty() {
        return None;
    }
    let key = format!("{provider}:{}", base_id(model));
    cache.data.models.get(&key).cloned()
}

/// Look up synced context/output limits for `(provider, model)` (`getCatalogLimits`).
pub fn get_catalog_limits(provider: &str, model: &str) -> Option<CatalogLimits> {
    if provider.is_empty() || !CATALOG_SOURCE_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let cache = load_catalog_cache();
    let by_provider = cache.data.providers.get(provider)?;
    by_provider
        .get(model)
        .or_else(|| by_provider.get(&base_id(model)))
        .cloned()
}

/// Look up synced USD/1M list price for `(provider, model)` (`getCatalogPricing`).
pub fn get_catalog_pricing(provider: &str, model: &str) -> Option<ModelPricing> {
    if provider.is_empty() || model.is_empty() || !CATALOG_SOURCE_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let cache = load_catalog_cache();
    if cache.data.prices.is_empty() {
        return None;
    }
    let bid = base_id(model);
    let exact_key = format!("{provider}:{bid}");
    if let Some(p) = cache.data.prices.get(&exact_key) {
        return Some(p.clone());
    }
    let resolved = registry::resolve_provider_alias(provider);
    if resolved != provider {
        let resolved_key = format!("{resolved}:{bid}");
        if let Some(p) = cache.data.prices.get(&resolved_key) {
            return Some(p.clone());
        }
    }
    None
}

// ── Custom model capabilities override cache (customCapsOverride.js) ─────────

/// Reload user-declared custom model capabilities from SQLite (`customModels` KV + `providerNodes`)
/// into the lock-free global cache.
pub async fn refresh_custom_caps_from_db(db: &Db) {
    let (custom_models, nodes) = tokio::join!(db.get_custom_models(), db.get_provider_nodes(None));
    let Ok(custom_list) = custom_models else {
        return;
    };
    let node_list = nodes.unwrap_or_default();
    let index = build_custom_caps_index(&custom_list, &node_list);
    CUSTOM_CAPS_CACHE.store(Arc::new(index));
}

fn build_custom_caps_index(
    custom_models: &[Value],
    nodes: &[Map<String, Value>],
) -> CustomCapsIndex {
    let mut providers: HashMap<String, HashMap<String, CustomCaps>> = HashMap::new();
    for custom in custom_models {
        let Some(provider_alias) = custom
            .get("providerAlias")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(model_id) = custom
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(caps_obj) = custom.get("caps").and_then(Value::as_object) else {
            continue;
        };
        let Some(caps) = CustomCaps::from_json_object(caps_obj) else {
            continue;
        };
        providers
            .entry(provider_alias.to_string())
            .or_default()
            .insert(model_id.to_string(), caps.clone());

        // Also index under canonical provider id when a built-in alias (e.g. "cc") was used.
        let resolved = registry::resolve_provider_alias(provider_alias);
        if resolved != provider_alias {
            providers
                .entry(resolved)
                .or_default()
                .entry(model_id.to_string())
                .or_insert(caps);
        }
    }

    // Index custom provider nodes under both `node.id` and `node.prefix`
    // (chatCore queries with node id; capacityAdapter queries with prefix).
    let mut prefixes: HashMap<String, HashMap<String, CustomCaps>> = HashMap::new();
    for node in nodes {
        let node_id = node
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let prefix = node
            .get("prefix")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let (Some(nid), Some(pfx)) = (node_id, prefix) else {
            continue;
        };
        if let Some(models) = providers.get(nid).cloned() {
            prefixes.insert(pfx.to_string(), models);
        } else if let Some(models) = providers.get(pfx).cloned() {
            providers.insert(nid.to_string(), models);
        }
    }

    CustomCapsIndex {
        providers,
        prefixes,
    }
}

/// Look up user-declared capabilities for a custom model (`getDeclaredCaps`).
pub fn get_declared_caps(provider: &str, model: &str) -> Option<CustomCaps> {
    if provider.is_empty() || model.is_empty() {
        return None;
    }
    let cache = CUSTOM_CAPS_CACHE.load();
    cache
        .providers
        .get(provider)
        .or_else(|| cache.prefixes.get(provider))
        .and_then(|by_model| by_model.get(model))
        .cloned()
}

/// Clear the in-memory custom capabilities cache (mainly for isolated tests).
pub fn clear_custom_caps() {
    CUSTOM_CAPS_CACHE.store(Arc::new(CustomCapsIndex::default()));
}

// ── Sync state, ETag restoration, HTTP fetch, and background scheduler ───────

/// Restore `etag`, `fileVersion`, and `lastSync` from an existing `model-catalog.json`.
pub fn restore_etag(data_dir: &Path) {
    let file = catalog_file_path(data_dir);
    let restored = (|| -> Option<(Option<String>, u32, Option<i64>)> {
        let raw = std::fs::read_to_string(&file).ok()?;
        let parsed: Value = serde_json::from_str(&raw).ok()?;
        let etag = parsed
            .get("etag")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let version = parsed
            .get("v")
            .and_then(Value::as_u64)
            .map(|v| v as u32)
            .unwrap_or(1);
        let mtime_ms = std::fs::metadata(&file)
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as i64);
        Some((etag, version, mtime_ms))
    })();

    if let Ok(mut st) = SYNC_STATE.lock() {
        match restored {
            Some((etag, version, mtime_ms)) => {
                st.etag = etag;
                st.file_version = Some(version);
                if let Some(ms) = mtime_ms {
                    st.last_sync = Some(ms);
                }
            }
            None => {
                st.etag = None;
                st.file_version = None;
            }
        }
    }
}

/// Return current sync state matching `getSyncState()` in `sync.js`.
pub fn get_sync_state(data_dir: &Path) -> CatalogSyncState {
    let file = catalog_file_path(data_dir).to_string_lossy().into_owned();
    let st = SYNC_STATE.lock().ok();
    match st {
        Some(g) => CatalogSyncState {
            running: g.running,
            last_sync: g.last_sync,
            last_error: g.last_error.clone(),
            last_result: g.last_result.clone(),
            etag: g.etag.clone(),
            file_version: g.file_version,
            file,
            url: CATALOG_URL.to_string(),
            interval_ms: SYNC_INTERVAL_MS,
        },
        None => CatalogSyncState {
            file,
            url: CATALOG_URL.to_string(),
            interval_ms: SYNC_INTERVAL_MS,
            ..CatalogSyncState::default()
        },
    }
}

/// Inspect `<data_dir>/model-catalog.json` for `GET /api/models/catalog-sync`.
pub fn read_catalog_file_summary(data_dir: &Path) -> Option<CatalogFileSummary> {
    let file = catalog_file_path(data_dir);
    let raw = std::fs::read_to_string(&file).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    let bytes = std::fs::metadata(&file).ok()?.len();
    let synced_at = parsed.get("syncedAt").and_then(Value::as_i64);
    let models = parsed
        .get("models")
        .and_then(Value::as_object)
        .map(Map::len)
        .unwrap_or(0);
    let providers = parsed
        .get("providers")
        .and_then(Value::as_object)
        .map(Map::len)
        .unwrap_or(0);
    Some(CatalogFileSummary {
        synced_at,
        models,
        providers,
        bytes,
    })
}

/// Build the exact JSON response payload for `GET /api/models/catalog-sync`.
pub fn build_catalog_sync_get_payload(data_dir: &Path) -> Value {
    let state = get_sync_state(data_dir);
    let catalog = read_catalog_file_summary(data_dir);
    let mut map = match serde_json::to_value(&state) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    map.insert(
        "catalog".into(),
        catalog
            .and_then(|c| serde_json::to_value(c).ok())
            .unwrap_or(Value::Null),
    );
    Value::Object(map)
}

/// Drop guard that ensures `SYNC_STATE.running` is always cleared on exit or task cancellation.
struct RunningGuard;

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Ok(mut st) = SYNC_STATE.lock() {
            st.running = false;
        }
    }
}

/// Run a single sync against `https://models.dev/api.json`.
/// Returns `Some(result)` on success (200 or 304), or `None` when already running or on error.
pub async fn sync_model_catalog(state: &AppState) -> Option<CatalogSyncResult> {
    sync_model_catalog_from_url(state, CATALOG_URL).await
}

/// Internal sync entrypoint parameterized by URL so unit tests can point at a mock server.
pub async fn sync_model_catalog_from_url(state: &AppState, url: &str) -> Option<CatalogSyncResult> {
    let if_none_match = {
        let Ok(mut st) = SYNC_STATE.lock() else {
            return None;
        };
        if st.running {
            return None;
        }
        st.running = true;
        if st.file_version == Some(CATALOG_VERSION) {
            st.etag.clone()
        } else {
            None
        }
    };
    let _guard = RunningGuard;

    let run_res: Result<CatalogSyncResult, String> = async {
        let client = state
            .http
            .client_for(url, None)
            .map_err(|e| format!("http client error: {e}"))?;
        let mut req = client.get(url).header("accept", "application/json");
        if let Some(etag) = if_none_match.as_deref() {
            req = req.header("if-none-match", etag);
        }
        let resp = tokio::time::timeout(Duration::from_millis(FETCH_TIMEOUT_MS), req.send())
            .await
            .map_err(|_| "catalog fetch timed out".to_string())?
            .map_err(|e| e.to_string())?;

        let status = resp.status().as_u16();
        if status == 304 {
            return Ok(CatalogSyncResult::Unchanged);
        }
        if !resp.status().is_success() {
            return Err(format!("HTTP {status}"));
        }

        let etag = resp
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let catalog: Value = tokio::time::timeout(
            Duration::from_millis(FETCH_TIMEOUT_MS),
            resp.json::<Value>(),
        )
        .await
        .map_err(|_| "catalog body read timed out".to_string())?
        .map_err(|e| e.to_string())?;

        let data_dir = state.config.data_dir.clone();
        let (result, data, new_etag) = tokio::task::spawn_blocking(move || -> Result<_, String> {
            let entries = collect_registry_entries();
            let delta = build_catalog_delta(&catalog, &entries);
            let synced_at = chrono::Utc::now().timestamp_millis();
            let envelope = CatalogFileEnvelope {
                v: CATALOG_VERSION,
                etag: etag.clone(),
                synced_at,
                models: delta.models.clone(),
                providers: delta.providers.clone(),
                prices: delta.prices.clone(),
            };
            let serialized = serde_json::to_string(&envelope).map_err(|e| e.to_string())?;
            let raw_serialized =
                serde_json::to_string(&slim(&catalog)).map_err(|e| e.to_string())?;

            let catalog_file = catalog_file_path(&data_dir);
            let raw_file = catalog_raw_file_path(&data_dir);
            write_atomic(&catalog_file, &serialized).map_err(|e| e.to_string())?;
            write_atomic(&raw_file, &raw_serialized).map_err(|e| e.to_string())?;

            let bytes = serialized.len();
            let models_count = delta.models.len();
            let providers_count = delta.providers.len();
            Ok((
                CatalogSyncResult::Updated {
                    etag: etag.clone(),
                    bytes,
                    models: models_count,
                    providers: providers_count,
                },
                delta,
                etag,
            ))
        })
        .await
        .map_err(|e| format!("catalog build task failed: {e}"))??;

        if !load_catalog_from_dir(&state.config.data_dir) {
            set_catalog_data(data);
        }

        if let Ok(mut st) = SYNC_STATE.lock() {
            st.etag = new_etag;
            st.file_version = Some(CATALOG_VERSION);
        }
        if let CatalogSyncResult::Updated {
            bytes,
            models,
            providers,
            ..
        } = &result
        {
            tracing::info!(
                models = *models,
                providers = *providers,
                kb = format!("{:.1}", (*bytes as f64) / 1024.0),
                "[modelCatalog] synced model catalog"
            );
        }
        Ok(result)
    }
    .await;

    match run_res {
        Ok(result) => {
            if let Ok(mut st) = SYNC_STATE.lock() {
                st.last_sync = Some(chrono::Utc::now().timestamp_millis());
                st.last_error = None;
                st.last_result = Some(result.clone());
            }
            Some(result)
        }
        Err(err) => {
            if let Ok(mut st) = SYNC_STATE.lock() {
                st.last_error = Some(err.clone());
            }
            tracing::warn!(error = %err, "[modelCatalog] sync failed");
            None
        }
    }
}

/// Schedule recurring background catalog sync (honors `MODEL_CATALOG_SYNC=off`).
pub fn start_model_catalog_sync(state: AppState) {
    if std::env::var("MODEL_CATALOG_SYNC")
        .ok()
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("off"))
    {
        tracing::info!("[modelCatalog] sync disabled via MODEL_CATALOG_SYNC=off");
        return;
    }
    if SYNC_TASK_STARTED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    restore_etag(&state.config.data_dir);
    let stop = Arc::clone(&SYNC_STOP_NOTIFY);
    let handle = tokio::spawn(async move {
        let mut delay_ms = STARTUP_DELAY_MS;
        loop {
            tokio::select! {
                _ = state.shutdown_notify.notified() => break,
                _ = stop.notified() => break,
                _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            }
            let result = sync_model_catalog(&state).await;
            delay_ms = if result.is_some() {
                SYNC_INTERVAL_MS
            } else {
                RETRY_DELAY_MS
            };
        }
        SYNC_TASK_STARTED.store(false, Ordering::Release);
        tracing::debug!("[modelCatalog] sync scheduler exited cleanly");
    });
    if let Ok(mut guard) = SYNC_TASK_HANDLE.lock() {
        *guard = Some(handle);
    }
}

/// Stop the background catalog sync scheduler if running.
pub async fn stop_model_catalog_sync() {
    SYNC_STOP_NOTIFY.notify_waiters();
    let handle = SYNC_TASK_HANDLE.lock().ok().and_then(|mut g| g.take());
    if let Some(h) = handle {
        if tokio::time::timeout(Duration::from_secs(2), h)
            .await
            .is_err()
        {
            tracing::debug!("[modelCatalog] timed out waiting for sync task");
        }
    }
    SYNC_TASK_STARTED.store(false, Ordering::Release);
}

#[cfg(test)]
pub(crate) static GLOBAL_CATALOG_TEST_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use serde_json::json;

    #[test]
    fn base_id_strips_vendor_and_tag() {
        assert_eq!(base_id("zai-org/GLM-4.6V:free"), "glm-4.6v");
        assert_eq!(
            base_id("claude-opus-4-thinking:8192"),
            "claude-opus-4-thinking"
        );
        assert_eq!(base_id("GPT-5.4"), "gpt-5.4");
        assert_eq!(base_id(""), "");
    }

    #[test]
    fn to_pricing_maps_rates_and_long_context_tier() {
        assert!(to_pricing(&json!(null)).is_none());
        assert!(to_pricing(&json!({ "input": 1.0 })).is_none());

        let basic = to_pricing(&json!({
            "input": 2.5,
            "output": 10.0,
            "cache_read": 0.25,
            "cache_write": 3.125
        }))
        .unwrap();
        assert!((basic.input - 2.5).abs() < 1e-9);
        assert!((basic.output - 10.0).abs() < 1e-9);
        assert_eq!(basic.reasoning, Some(10.0));
        assert_eq!(basic.cached, Some(0.25));
        assert_eq!(basic.cache_creation, Some(3.125));
        assert!(basic.long_context.is_none());

        let tiered = to_pricing(&json!({
            "input": 0.1,
            "output": 0.5,
            "cache_read": 0.01,
            "cache_write": 0.125,
            "tiers": [
                { "tier": { "type": "batch", "size": 1000 }, "input": 0.05, "output": 0.25 },
                {
                    "tier": { "type": "context", "size": 100000 },
                    "input": 0.5,
                    "output": 2.5,
                    "cache_read": 0.05,
                    "cache_write": 0.625
                }
            ]
        }))
        .unwrap();
        let lc = tiered.long_context.unwrap();
        assert_eq!(lc.threshold, 100_000.0);
        assert_eq!(lc.input, Some(0.5));
        assert_eq!(lc.output, Some(2.5));
        assert_eq!(lc.reasoning, Some(2.5));
        assert_eq!(lc.cached, Some(0.05));
        assert_eq!(lc.cache_creation, Some(0.625));
    }

    #[test]
    fn slim_trims_catalog_and_omits_falsy_reasoning() {
        let catalog = json!({
            "anthropic": {
                "models": {
                    "claude-sonnet-4": {
                        "modalities": { "input": ["text", "image", "pdf"] },
                        "limit": { "context": 200000, "output": 64000 },
                        "reasoning": true
                    },
                    "plain-model": {
                        "modalities": { "input": ["text"] },
                        "limit": { "context": 32000 },
                        "reasoning": false
                    }
                }
            }
        });
        let s = slim(&catalog);
        assert_eq!(
            s["anthropic"]["claude-sonnet-4"]["i"],
            json!(["image", "pdf"])
        );
        assert_eq!(s["anthropic"]["claude-sonnet-4"]["c"], json!(200000));
        assert_eq!(s["anthropic"]["claude-sonnet-4"]["o"], json!(64000));
        assert_eq!(s["anthropic"]["claude-sonnet-4"]["r"], json!(true));

        assert_eq!(s["anthropic"]["plain-model"]["i"], json!([]));
        assert_eq!(s["anthropic"]["plain-model"]["c"], json!(32000));
        assert!(s["anthropic"]["plain-model"].get("o").is_none());
        assert!(s["anthropic"]["plain-model"].get("r").is_none());
    }

    #[test]
    fn build_catalog_delta_handles_aliases_tolerance_unlisted_and_minimax() {
        let catalog = json!({
            "github-copilot": {
                "models": {
                    "claude-sonnet-4": {
                        "modalities": { "input": ["text", "image"] },
                        "limit": { "context": 202000, "output": 32000 },
                        "cost": { "input": 3.0, "output": 15.0 }
                    },
                    "claude-sonnet-4:8192": {
                        "modalities": { "input": ["text", "image", "video"] },
                        "limit": { "context": 202000, "output": 32000 },
                        "cost": { "input": 99.0, "output": 99.0 }
                    }
                }
            },
            "custom-gw": {
                "models": {
                    "vendor/special-1": {
                        "modalities": { "input": ["text", "image", "audio"] },
                        "limit": { "context": 512000, "output": 16384 },
                        "cost": { "input": 1.2, "output": 4.8 }
                    }
                }
            },
            "minimax": {
                "models": {
                    "MiniMax-M9": {
                        "modalities": { "input": ["text", "image"] },
                        "limit": { "context": 400000, "output": 65536 }
                    }
                }
            }
        });

        let entries = vec![
            CatalogEntrySnapshot {
                provider: "github".into(),
                model: "claude-sonnet-4".into(),
                context_length: None,
                current_context_window: 200_000, // 202000 is within 10% tolerance -> omitted
                current_max_output: 64_000,      // 32000 differs by 50% -> delta recorded
            },
            CatalogEntrySnapshot {
                provider: "minimax".into(),
                model: "MiniMax-M2.5".into(),
                context_length: Some(200_000),
                current_context_window: 200_000,
                current_max_output: 64_000,
            },
        ];

        let delta = build_catalog_delta(&catalog, &entries);

        // Deduplicated modalities filed under both local id ("github") and upstream id ("github-copilot").
        let gh_mod = delta.models.get("github:claude-sonnet-4").unwrap();
        assert!(gh_mod.vision);
        assert!(
            !gh_mod.video_input,
            "second variant must not stack modalities"
        );
        assert!(delta.models.contains_key("github-copilot:claude-sonnet-4"));

        // Prices filed under both local id and upstream id, keeping first variant only.
        assert_eq!(delta.prices["github:claude-sonnet-4"].input, 3.0);
        assert_eq!(delta.prices["github-copilot:claude-sonnet-4"].input, 3.0);

        // Limit delta respects 10% tolerance on contextWindow, records maxOutput change.
        let gh_lim = &delta.providers["github"]["claude-sonnet-4"];
        assert_eq!(gh_lim.context_window, None);
        assert_eq!(gh_lim.max_output, Some(32_000));

        // Unlisted provider keeps raw limits keyed by full modelId.
        let cg_lim = &delta.providers["custom-gw"]["vendor/special-1"];
        assert_eq!(cg_lim.context_window, Some(512_000));
        assert_eq!(cg_lim.max_output, Some(16_384));

        // Unlisted MiniMax model recorded under minimax by base id.
        let mm_lim = &delta.providers["minimax"]["minimax-m9"];
        assert_eq!(mm_lim.context_window, Some(400_000));
        assert_eq!(mm_lim.max_output, Some(65_536));
    }

    #[test]
    fn atomic_persistence_and_catalog_override_lookups() {
        let _lock = GLOBAL_CATALOG_TEST_LOCK.blocking_lock();
        let dir = tempfile::tempdir().unwrap();
        let delta = CatalogData {
            models: IndexMap::from([(
                "openrouter:mystery-model".to_string(),
                CatalogModalities {
                    vision: true,
                    pdf: true,
                    audio_input: false,
                    video_input: false,
                },
            )]),
            providers: IndexMap::from([(
                "openrouter".to_string(),
                IndexMap::from([(
                    "vendor/mystery-model".to_string(),
                    CatalogLimits {
                        context_window: Some(333_000),
                        max_output: Some(42_000),
                    },
                )]),
            )]),
            prices: IndexMap::from([(
                "openrouter:mystery-model".to_string(),
                ModelPricing {
                    input: 1.25,
                    output: 5.5,
                    cached: Some(0.125),
                    reasoning: Some(5.5),
                    cache_creation: None,
                    cache_creation_1h: None,
                    long_context: None,
                },
            )]),
        };

        let envelope = CatalogFileEnvelope {
            v: CATALOG_VERSION,
            etag: Some("\"etag-123\"".into()),
            synced_at: 1_700_000_000_000,
            models: delta.models.clone(),
            providers: delta.providers.clone(),
            prices: delta.prices.clone(),
        };
        let file = catalog_file_path(dir.path());
        write_atomic(&file, &serde_json::to_string(&envelope).unwrap()).unwrap();
        assert!(file.exists());
        assert!(!PathBuf::from(format!("{}.tmp", file.display())).exists());

        init_catalog(dir.path());
        let st = get_sync_state(dir.path());
        assert_eq!(st.etag.as_deref(), Some("\"etag-123\""));
        assert_eq!(st.file_version, Some(CATALOG_VERSION));

        let summary = read_catalog_file_summary(dir.path()).unwrap();
        assert_eq!(summary.models, 1);
        assert_eq!(summary.providers, 1);
        assert_eq!(summary.synced_at, Some(1_700_000_000_000));

        // Capabilities & pricing lookups observe synced overrides.
        let caps = registry::capabilities::get_capabilities_for_model(
            "openrouter",
            "vendor/mystery-model",
        );
        assert!(caps.vision);
        assert!(caps.pdf);
        assert_eq!(caps.context_length, Some(333_000));
        assert_eq!(caps.max_output_tokens, Some(42_000));

        // Static lookup ignores runtime catalog overrides so repeated syncs never erase themselves.
        let static_caps = registry::capabilities::get_capabilities_for_model_static(
            "openrouter",
            "vendor/mystery-model",
        );
        assert!(!static_caps.vision);
        assert_eq!(static_caps.context_length, Some(200_000));

        let price =
            crate::pricing::get_model_pricing(Some("openrouter"), "vendor/mystery-model").unwrap();
        assert!((price.input - 1.25).abs() < 1e-9);
        assert!((price.output - 5.5).abs() < 1e-9);

        // Clean up global cache for other tests.
        set_catalog_data(CatalogData::default());
    }

    #[tokio::test]
    async fn custom_caps_override_from_sqlite_by_node_id_and_prefix() {
        let _lock = GLOBAL_CATALOG_TEST_LOCK.lock().await;
        let db = Db::open_in_memory().unwrap();
        let node = db
            .create_provider_node(
                json!({
                    "id": "openai-compatible-chat-custom1",
                    "type": "openai-compatible",
                    "name": "Local VLM",
                    "prefix": "my-vlm",
                    "apiType": "chat",
                    "baseUrl": "http://127.0.0.1:8000/v1"
                })
                .as_object()
                .cloned()
                .unwrap(),
            )
            .await
            .unwrap();
        let node_id = node["id"].as_str().unwrap().to_string();

        db.add_custom_model(json!({
            "providerAlias": node_id,
            "id": "acme-opaque-1",
            "type": "llm",
            "caps": {
                "vision": true,
                "pdf": false,
                "reasoning": true,
                "contextWindow": 131072,
                "maxOutput": 16384
            }
        }))
        .await
        .unwrap();

        refresh_custom_caps_from_db(&db).await;

        // Lookup by provider node ID
        let caps_by_id =
            registry::capabilities::get_capabilities_for_model(&node_id, "acme-opaque-1");
        assert!(caps_by_id.vision);
        assert!(!caps_by_id.pdf);
        assert!(caps_by_id.reasoning);
        assert_eq!(caps_by_id.context_length, Some(131_072));
        assert_eq!(caps_by_id.max_output_tokens, Some(16_384));

        // Lookup by user-defined prefix
        let caps_by_prefix =
            registry::capabilities::get_capabilities_for_model("my-vlm", "acme-opaque-1");
        assert!(caps_by_prefix.vision);
        assert!(caps_by_prefix.reasoning);
        assert_eq!(caps_by_prefix.context_length, Some(131_072));
        assert_eq!(caps_by_prefix.max_output_tokens, Some(16_384));

        // Deleting the custom model and refreshing clears the override
        db.delete_custom_model(&node_id, "acme-opaque-1", "llm")
            .await
            .unwrap();
        refresh_custom_caps_from_db(&db).await;
        let cleared = registry::capabilities::get_capabilities_for_model("my-vlm", "acme-opaque-1");
        assert!(!cleared.vision);
        assert!(!cleared.reasoning);

        clear_custom_caps();
    }

    #[tokio::test]
    async fn sync_model_catalog_fetches_writes_and_honors_etag_304() {
        use axum::http::{HeaderMap, StatusCode};
        use axum::response::IntoResponse;
        use axum::routing::get;

        let _lock = GLOBAL_CATALOG_TEST_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::config::RuntimeConfig::for_test(dir.path().to_path_buf());
        let db = Db::open_in_memory().unwrap();
        let http = crate::executor::HttpClients::from_config(&cfg).unwrap();
        let machine = crate::auth::machine_id::MachineIdentity::load_or_create(
            dir.path(),
            &cfg.machine_id_salt,
        )
        .unwrap();
        let state = AppState::new(cfg, db, http, machine);

        // Reset sync state before test
        if let Ok(mut st) = SYNC_STATE.lock() {
            *st = SyncInnerState::default();
        }
        init_catalog(dir.path());

        let app = axum::Router::new().route(
            "/api.json",
            get(|headers: HeaderMap| async move {
                if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some("\"v1-etag\"")
                {
                    return StatusCode::NOT_MODIFIED.into_response();
                }
                let body = json!({
                    "custom-sync-gw": {
                        "models": {
                            "sync-vision-1": {
                                "modalities": { "input": ["text", "image"] },
                                "limit": { "context": 256000, "output": 32768 },
                                "reasoning": true,
                                "cost": { "input": 0.4, "output": 1.6 }
                            }
                        }
                    }
                });
                (
                    StatusCode::OK,
                    [
                        ("etag", "\"v1-etag\""),
                        ("content-type", "application/json"),
                    ],
                    body.to_string(),
                )
                    .into_response()
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let url = format!("http://{addr}/api.json");
        let first = sync_model_catalog_from_url(&state, &url).await.unwrap();
        assert!(matches!(
            first,
            CatalogSyncResult::Updated {
                ref etag,
                models: 1,
                providers: 1,
                ..
            } if etag.as_deref() == Some("\"v1-etag\"")
        ));
        assert!(catalog_file_path(dir.path()).exists());
        assert!(catalog_raw_file_path(dir.path()).exists());

        // Capabilities & pricing immediately reflect synced catalog
        let caps =
            registry::capabilities::get_capabilities_for_model("custom-sync-gw", "sync-vision-1");
        assert!(caps.vision);
        assert_eq!(caps.context_length, Some(256_000));
        assert_eq!(caps.max_output_tokens, Some(32_768));

        let payload = build_catalog_sync_get_payload(dir.path());
        assert_eq!(payload["etag"], json!("\"v1-etag\""));
        assert_eq!(payload["fileVersion"], json!(CATALOG_VERSION));
        assert_eq!(payload["catalog"]["models"], json!(1));
        assert_eq!(payload["catalog"]["providers"], json!(1));

        // Second sync sends If-None-Match and receives 304 Unchanged
        let second = sync_model_catalog_from_url(&state, &url).await.unwrap();
        assert_eq!(second, CatalogSyncResult::Unchanged);

        server_task.abort();
        set_catalog_data(CatalogData::default());
    }
}

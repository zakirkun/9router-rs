//! Extended provider & model management endpoints:
//! - `GET /api/providers/{id}/models`
//! - `POST /api/providers/{id}/test-models`
//! - `GET /api/providers/client`
//! - `GET /api/providers/kilo/free-models`
//! - `GET /api/providers/suggested-models`
//! - Kind-dispatched `POST /api/models/test` (`llm`, `embedding`, `image`, `stt`, `systemone`)
//!
//! Reference: `src/app/api/providers/{[id]/models,[id]/test-models,client,kilo/free-models,suggested-models}/route.js`,
//! `src/app/api/models/test/route.js`.

use crate::auth::machine_id::CLI_TOKEN_HEADER;
use crate::db::{Connection, ConnectionFilter};
use crate::error::json_response;
use crate::executor::providers::build_kiro_identity_headers;
use crate::executor::qoder_zed::{
    build_cosy_headers, is_qoder_pat, qoder_inference_base, qoder_region_of, resolve_zed_models,
    CosyCreds, QODER_CLIENT_TYPE, QODER_IDE_VERSION,
};
use crate::executor::rpc_providers::{build_cursor_headers, decode_message, ProtoValue};
use crate::executor::{
    persist_refreshed_credentials_to_db, DefaultExecutor, HttpClients, RefreshedCredentials,
};
use crate::registry;
use crate::secret::Secret;
use crate::state::AppState;
use crate::translator::concerns::web_tools::unwrap_cline_envelope;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue};
use axum::response::Response;
use base64::Engine;
use futures_util::future::join_all;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

static CODEX_BACKFILL_DONE: AtomicBool = AtomicBool::new(false);

type KiloFreeCache = Mutex<Option<(Instant, Vec<Value>)>>;

static KILO_FREE_CACHE: LazyLock<KiloFreeCache> = LazyLock::new(|| Mutex::new(None));

// ─────────────────────────────────────────────────────────────────────────────
// Shared Provider Constants, Auth Helpers & Proxy/Relay Hydration
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub(crate) const ANTIGRAVITY_IDE_VERSION: &str = "2.33.0";
pub(crate) const ANTIGRAVITY_IDE_BASE_URL: &str = "https://daily-cloudcode-pa.googleapis.com";
pub(crate) const ANTIGRAVITY_IDE_USER_AGENT: &str = "antigravity/hub/2.33.0 darwin/arm64";
pub(crate) const GOOGLE_AI_PLAN_USER_AGENT: &str = "opencode/2.5.1";
pub(crate) const GROK_CLI_VERSION: &str = "1.0.44";
pub(crate) const GROK_CLI_MODEL: &str = "grok-build";
pub(crate) const GROK_CLI_BASE_URL: &str = "https://cli-chat-proxy.grok.com/v1";
pub(crate) const GROK_CLI_CLIENT_IDENTIFIER: &str = "grok-shell";
pub(crate) const GROK_CLI_USER_AGENT: &str = "grok-shell/1.0.44 (linux; x86_64)";
pub(crate) const GROK_CLI_PAGER_USER_AGENT: &str =
    "grok-pager/1.0.44 grok-shell/1.0.44 (linux; x86_64)";
pub(crate) const KIMCHI_API: &str = "https://llm.kimchi.dev";
pub(crate) const KIMCHI_USER_AGENT: &str = "kimchi/0.1.40";
pub(crate) const NOUS_CHAT_COMPLETIONS_URL: &str =
    "https://inference-api.nousresearch.com/v1/chat/completions";
pub(crate) const NOUS_MODELS_URL: &str = "https://inference-api.nousresearch.com/v1/models";
pub(crate) const NOUS_VALIDATION_MODEL: &str = "poolside/laguna-xs-2.1:free";
pub(crate) const KIMI_PLATFORM_MODELS_URL: &str = "https://api.moonshot.ai/v1/models";
pub(crate) const KIMI_VALIDATION_MODEL: &str = "kimi-latest";
pub(crate) const COMMANDCODE_MODELS_URL: &str =
    "https://api.commandcode.ai/provider/v1/models?view=client";
const CLINEPASS_MODELS_ENDPOINT: &str = "https://api.cline.bot/api/v1/models";
const CLINE_RECOMMENDED_MODELS_ENDPOINT: &str =
    "https://api.cline.bot/api/v1/ai/cline/recommended-models";
const COPILOT_MODELS_URL: &str = "https://api.githubcopilot.com/models";
const CURSOR_MODELS_URL: &str =
    "https://agent.api5.cursor.sh/agent.v1.AgentService/GetUsableModels";
const GEMINI_CLI_MODELS_URL: &str =
    "https://cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";

fn sha256_hex_str(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// Resolve `proxyPoolId` → `proxyPools` row into `creds.provider_specific_data`
/// (`resolveConnectionProxyConfig` in `src/lib/network/connectionProxy.js`).
/// Pass `force_non_strict = true` for quota/usage reads so a broken pool degrades cleanly.
pub(crate) async fn hydrate_creds_proxy(
    db: &crate::db::Db,
    creds: &mut Credentials,
    force_non_strict: bool,
) {
    let psd = &mut creds.provider_specific_data;
    let raw_pool_id = psd
        .get("proxyPoolId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let pool_id = if raw_pool_id == "__none__" {
        String::new()
    } else {
        raw_pool_id
    };

    let legacy_enabled = psd.get("connectionProxyEnabled") == Some(&Value::Bool(true));
    let legacy_url = psd
        .get("connectionProxyUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let legacy_no_proxy = psd
        .get("connectionNoProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let mut pool_strict_proxy = false;
    if !pool_id.is_empty() {
        if let Ok(Some(pool)) = db.get_proxy_pool_by_id(&pool_id).await {
            let strict = pool.get("strictProxy") == Some(&Value::Bool(true));
            pool_strict_proxy = strict;
            let is_active = pool.get("isActive") == Some(&Value::Bool(true));
            let proxy_url = pool
                .get("proxyUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let no_proxy = pool
                .get("noProxy")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let pool_type = pool.get("type").and_then(Value::as_str).unwrap_or("http");

            if is_active && !proxy_url.is_empty() {
                if matches!(pool_type, "vercel" | "cloudflare" | "deno" | "netlify") {
                    psd.insert("connectionProxyEnabled".into(), json!(false));
                    psd.insert("connectionProxyUrl".into(), json!(""));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("connectionProxyPoolId".into(), json!(pool_id));
                    psd.insert("vercelRelayUrl".into(), json!(proxy_url));
                    psd.insert(
                        "strictProxy".into(),
                        json!(if force_non_strict { false } else { strict }),
                    );
                } else {
                    psd.insert("connectionProxyEnabled".into(), json!(true));
                    psd.insert("connectionProxyUrl".into(), json!(proxy_url));
                    psd.insert("connectionNoProxy".into(), json!(no_proxy));
                    psd.insert("connectionProxyPoolId".into(), json!(pool_id));
                    psd.insert("vercelRelayUrl".into(), json!(""));
                    psd.insert(
                        "strictProxy".into(),
                        json!(if force_non_strict { false } else { strict }),
                    );
                }
                return;
            }
        }
    }

    psd.insert("connectionProxyEnabled".into(), json!(legacy_enabled));
    psd.insert("connectionProxyUrl".into(), json!(legacy_url));
    psd.insert("connectionNoProxy".into(), json!(legacy_no_proxy));
    psd.insert(
        "connectionProxyPoolId".into(),
        if pool_id.is_empty() {
            Value::Null
        } else {
            json!(pool_id)
        },
    );
    psd.insert("vercelRelayUrl".into(), json!(""));
    psd.insert(
        "strictProxy".into(),
        json!(if force_non_strict {
            false
        } else {
            pool_strict_proxy
        }),
    );
}

/// Rewrite `url` through `vercelRelayUrl` if configured on `creds`, setting
/// `x-relay-target` and `x-relay-path` headers.
pub(crate) fn apply_relay_url(
    url: &str,
    headers: &mut IndexMap<String, String>,
    creds: &Credentials,
) -> String {
    if let Some(relay_url) = creds
        .psd_str("vercelRelayUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(parsed) = url::Url::parse(url) {
            let origin = parsed.origin().ascii_serialization();
            let mut path = parsed.path().to_string();
            if let Some(q) = parsed.query() {
                path.push('?');
                path.push_str(q);
            }
            headers.insert("x-relay-target".into(), origin);
            headers.insert("x-relay-path".into(), path);
            return relay_url.to_string();
        }
    }
    url.to_string()
}

/// Normalize a Cline/ClinePass token: WorkOS JWTs (`eyJ...`) get `workos:` prefix;
/// API keys (`clp_...`) and already-prefixed tokens pass through verbatim
/// (`getClineAccessToken` in `open-sse/shared/clineAuth.js`).
pub(crate) fn get_cline_access_token(token: &str) -> String {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("workos:"))
    {
        return trimmed.to_string();
    }
    let is_workos_jwt = trimmed.starts_with("eyJ")
        && trimmed.split_once('.').is_some_and(|(a, b)| {
            !a.is_empty()
                && !b.is_empty()
                && a.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                && b.split('.').next().is_some_and(|seg| {
                    !seg.is_empty()
                        && seg
                            .bytes()
                            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
                })
        });
    if is_workos_jwt {
        format!("workos:{trimmed}")
    } else {
        trimmed.to_string()
    }
}

/// Build Cline / ClinePass OAuth request headers (`buildClineHeaders` in `clineAuth.js`).
pub(crate) fn build_cline_headers(token: &str, extra: &[(&str, &str)]) -> IndexMap<String, String> {
    let access_token = get_cline_access_token(token);
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    };
    let mut headers = IndexMap::new();
    headers.insert("HTTP-Referer".into(), "https://cline.bot".into());
    headers.insert("X-Title".into(), "Cline".into());
    headers.insert("User-Agent".into(), format!("9Router/{APP_VERSION}"));
    headers.insert("X-PLATFORM".into(), platform.into());
    headers.insert("X-PLATFORM-VERSION".into(), "v22.0.0".into());
    headers.insert("X-CLIENT-TYPE".into(), "9router".into());
    headers.insert("X-CLIENT-VERSION".into(), APP_VERSION.into());
    headers.insert("X-CORE-VERSION".into(), APP_VERSION.into());
    headers.insert("X-IS-MULTIROOT".into(), "false".into());
    for &(k, v) in extra {
        headers.insert(k.to_string(), v.to_string());
    }
    if !access_token.is_empty() {
        headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    }
    headers
}

/// Build Grok CLI headers (`buildGrokCliHeaders` in `grokCliModels.js` / `usage/grok-cli.js`).
pub(crate) fn build_grok_cli_headers(
    access_token: &str,
    psd: &Map<String, Value>,
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("User-Agent".into(), GROK_CLI_USER_AGENT.into());
    headers.insert("x-xai-token-auth".into(), "xai-grok-cli".into());
    headers.insert("x-grok-client-version".into(), GROK_CLI_VERSION.into());
    headers.insert(
        "x-grok-client-identifier".into(),
        GROK_CLI_CLIENT_IDENTIFIER.into(),
    );
    headers.insert("x-grok-client-mode".into(), "headless".into());
    if let Some(email) = psd
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        headers.insert("x-email".into(), email.to_string());
    }
    if let Some(uid) = psd
        .get("userId")
        .or_else(|| psd.get("principalId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        headers.insert("x-userid".into(), uid.to_string());
    }
    headers
}

/// Build CommandCode headers (`buildCommandCodeHeaders` in `commandCodeHeaders.js`).
pub(crate) fn build_commandcode_headers(
    api_key: Option<&str>,
    session_id: Option<&str>,
    accept: Option<&str>,
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".into(), "application/json".into());
    if let Some(transport) = registry::transport("commandcode") {
        for (k, v) in &transport.headers {
            headers.insert(k.clone(), v.clone());
        }
    }
    let cwd = std::env::current_dir()
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let slug = crate::executor::providers::slugify_path(&cwd);
    headers.insert("x-project-slug".into(), slug);
    headers.insert(
        "x-session-id".into(),
        session_id
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
    );
    if let Some(key) = api_key.filter(|s| !s.is_empty()) {
        headers.insert("Authorization".into(), format!("Bearer {key}"));
    }
    if let Some(acc) = accept.filter(|s| !s.is_empty()) {
        headers.insert("Accept".into(), acc.to_string());
    }
    headers
}

/// Resolve Ollama Local host (`resolveOllamaLocalHost` in `open-sse/config/providers.js`).
pub(crate) fn resolve_ollama_local_host(psd: &Map<String, Value>) -> String {
    psd.get("baseUrl")
        .or_else(|| psd.get("ollamaHost"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("http://localhost:11434")
        .trim_end_matches('/')
        .to_string()
}

/// Resolve Xiaomi TokenPlan regional base URL (`resolveXiaomiTokenplanBaseUrl`).
pub(crate) fn resolve_xiaomi_tokenplan_base_url(psd: &Map<String, Value>) -> String {
    if let Some(transport) = registry::transport("xiaomi-tokenplan") {
        if let Some(regions) = transport.extra.get("regions").and_then(Value::as_object) {
            let default_region = transport
                .extra
                .get("defaultRegion")
                .and_then(Value::as_str)
                .unwrap_or("sgp");
            let chosen = psd
                .get("region")
                .and_then(Value::as_str)
                .filter(|r| regions.contains_key(*r))
                .unwrap_or(default_region);
            if let Some(base) = regions.get(chosen).and_then(Value::as_str) {
                return base.trim_end_matches('/').to_string();
            }
        }
    }
    "https://token-plan-sgp.xiaomimimo.com/v1".to_string()
}

/// Default model ID for a provider (`getDefaultModel` in `providerModels.js`).
pub(crate) fn default_model_for_provider(provider: &str) -> Option<String> {
    let alias = registry::provider_alias(provider);
    registry::models::models_for_provider(&alias)
        .first()
        .map(|m| m.id.clone())
}

/// Normalize Nous Portal model catalog (`normalizeNousModels` in `open-sse/services/nous.js`).
pub(crate) fn normalize_nous_models(payload: &Value) -> Vec<Value> {
    let raw = match payload {
        Value::Array(arr) => arr.as_slice(),
        _ => payload
            .get("data")
            .or_else(|| payload.get("models"))
            .or_else(|| payload.get("results"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]),
    };
    let mut out: Vec<Value> = raw
        .iter()
        .filter(|m| {
            let mods = m
                .pointer("/architecture/output_modalities")
                .and_then(Value::as_array);
            match mods {
                None => true,
                Some(arr) if arr.is_empty() => true,
                Some(arr) => arr.iter().any(|v| v.as_str() == Some("text")),
            }
        })
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let ctx = m
                .get("context_length")
                .or_else(|| m.pointer("/top_provider/context_length"))
                .and_then(Value::as_i64)
                .filter(|&n| n > 0);
            let max_out = m
                .pointer("/top_provider/max_completion_tokens")
                .and_then(Value::as_i64)
                .filter(|&n| n > 0);
            let mut obj = Map::new();
            obj.insert("id".into(), json!(id));
            obj.insert(
                "name".into(),
                json!(m.get("name").and_then(Value::as_str).unwrap_or(id)),
            );
            if let Some(c) = ctx {
                obj.insert("contextLength".into(), json!(c));
            }
            if let Some(mo) = max_out {
                obj.insert("maxOutputTokens".into(), json!(mo));
            }
            if let Some(desc) = m
                .get("description")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                obj.insert("description".into(), json!(desc));
            }
            Some(Value::Object(obj))
        })
        .collect();
    out.sort_by_key(|m| {
        !m.get("id")
            .and_then(Value::as_str)
            .is_some_and(|s| s.starts_with("nousresearch/"))
    });
    out
}

fn normalize_routed_nous_models(payload: &Value) -> Vec<Value> {
    normalize_nous_models(payload)
        .into_iter()
        .map(|mut v| {
            if let Some(obj) = v.as_object_mut() {
                if let Some(raw_id) = obj.get("id").and_then(Value::as_str).map(str::to_string) {
                    obj.insert("id".into(), json!(format!("nous/{raw_id}")));
                    obj.insert("upstreamModelId".into(), json!(raw_id));
                }
            }
            v
        })
        .collect()
}

/// Apply `RefreshedCredentials` onto an in-memory `Credentials` struct.
pub(crate) fn apply_refreshed_to_creds(creds: &mut Credentials, refreshed: &RefreshedCredentials) {
    if let Some(at) = &refreshed.access_token {
        creds.access_token = Some(at.clone());
    }
    if let Some(rt) = &refreshed.refresh_token {
        creds.refresh_token = Some(rt.clone());
    }
    if let Some(id) = &refreshed.id_token {
        creds.id_token = Some(id.clone());
    }
    if let Some(ak) = &refreshed.api_key {
        creds.api_key = Some(ak.clone());
    }
    if let Some(ct) = &refreshed.copilot_token {
        creds.copilot_token = Some(ct.clone());
        creds
            .provider_specific_data
            .insert("copilotToken".into(), json!(ct.expose()));
    }
    if let Some(ce) = &refreshed.copilot_token_expires_at {
        creds
            .provider_specific_data
            .insert("copilotTokenExpiresAt".into(), json!(ce));
    }
    for (k, v) in &refreshed.psd_updates {
        creds.provider_specific_data.insert(k.clone(), v.clone());
    }
    if let Some(ei) = refreshed.expires_in {
        let exp = (chrono::Utc::now() + chrono::Duration::seconds(ei))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        creds.expires_at = Some(exp);
        creds.expires_in = Some(ei);
    }
}

fn build_reqwest_headers(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            out.insert(hn, hv);
        }
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// 10 Live `*Models.js` Catalog Services (with TTL Caching)
// ─────────────────────────────────────────────────────────────────────────────

// 1. Qoder PAT → Job Token Exchange & COSY Live Catalog (`qoderModels.js`)

#[derive(Clone)]
struct QoderPatJobEntry {
    access_token: String,
    user_id: String,
    expires_at_ms: i64,
}

#[derive(Clone)]
struct TimedModelsEntry {
    expires_at_ms: i64,
    models: Vec<Value>,
}

const QODER_PAT_REFRESH_BUFFER_MS: i64 = 5 * 60 * 1000;
const QODER_PAT_DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const QODER_CATALOG_TTL_MS: i64 = 60 * 60 * 1000;
const STANDARD_CATALOG_TTL_MS: i64 = 5 * 60 * 1000;
const MINIMAX_CATALOG_TTL_MS: i64 = 10 * 60 * 1000;
const MINIMAX_PARTIAL_TTL_MS: i64 = 30 * 1000;

static QODER_PAT_JOB_CACHE: LazyLock<Mutex<HashMap<String, QoderPatJobEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static QODER_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, TimedModelsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static COPILOT_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, TimedModelsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CURSOR_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, TimedModelsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static KIMCHI_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, TimedModelsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static KIRO_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, TimedModelsEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct MiniMaxCatalogEntry {
    expires_at_ms: i64,
    openai: Option<Vec<Value>>,
    anthropic: Option<Vec<Value>>,
    models: Option<Vec<Value>>,
}

static MINIMAX_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, MiniMaxCatalogEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn qoder_openapi_base(region: &str) -> &'static str {
    if region == "cn" {
        "https://openapi.qoder.com.cn"
    } else {
        "https://openapi.qoder.sh"
    }
}

/// Exchange a Qoder PAT (`pt-...`) to a COSY-signable job token (`jt-...`) + `userId`
/// (`resolveQoderCredentials` in `open-sse/services/qoderModels.js`).
pub(crate) async fn resolve_qoder_credentials(
    clients: &HttpClients,
    provider: &str,
    creds: &Credentials,
) -> Result<Credentials, String> {
    let raw = creds.api_key_str().or_else(|| creds.access_token_str());
    if !is_qoder_pat(raw) {
        return Ok(creds.clone());
    }
    let pat = raw.unwrap_or("");
    let region = qoder_region_of(provider);
    let cache_key = format!("{region}:{pat}");
    let now_ms = chrono::Utc::now().timestamp_millis();

    let cached = QODER_PAT_JOB_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&cache_key).cloned())
        .filter(|e| e.expires_at_ms - now_ms > QODER_PAT_REFRESH_BUFFER_MS);

    let entry = if let Some(hit) = cached {
        hit
    } else {
        let exchange_url = format!("{}/api/v1/jobToken/exchange", qoder_openapi_base(region));
        let mut ex_headers = IndexMap::new();
        ex_headers.insert("Content-Type".into(), "application/json".into());
        ex_headers.insert("Accept".into(), "application/json".into());
        ex_headers.insert("User-Agent".into(), "qodercli/1.0.0".into());
        ex_headers.insert("Cosy-Version".into(), QODER_IDE_VERSION.into());
        ex_headers.insert("Cosy-ClientType".into(), QODER_CLIENT_TYPE.into());
        let target_url = apply_relay_url(&exchange_url, &mut ex_headers, creds);
        let client = clients.client_for(&target_url, Some(creds))?;
        let resp = tokio::time::timeout(
            Duration::from_secs(15),
            client
                .post(&target_url)
                .headers(build_reqwest_headers(&ex_headers))
                .json(&json!({ "personal_token": pat }))
                .send(),
        )
        .await
        .map_err(|_| "qoder PAT exchange timed out".to_string())?
        .map_err(|e| format!("qoder PAT exchange failed: {e}"))?;

        if !resp.status().is_success() {
            let st = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!(
                "qoder PAT exchange failed: {st} {}",
                truncate_chars(&text, 200)
            ));
        }
        let data: Value = resp
            .json()
            .await
            .map_err(|e| format!("qoder PAT exchange invalid JSON: {e}"))?;
        let Some(job_token) = data
            .get("token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return Err("qoder PAT exchange returned no job token".to_string());
        };
        let mut expires_at_ms = chrono::Utc::now().timestamp_millis() + QODER_PAT_DEFAULT_TTL_MS;
        if let Some(exp_str) = data.get("expires_at").and_then(Value::as_str) {
            if let Some(ms) = crate::util::parse_iso_ms(exp_str) {
                expires_at_ms = ms;
            }
        } else if let Some(exp_in) = data.get("expires_in").and_then(Value::as_i64) {
            if exp_in > 0 {
                expires_at_ms = chrono::Utc::now().timestamp_millis() + exp_in;
            }
        }

        // Best-effort userinfo fetch for COSY signing userId
        let user_id = fetch_qoder_userinfo_id(clients, &job_token, region, creds).await;
        let resolved = QoderPatJobEntry {
            access_token: job_token,
            user_id,
            expires_at_ms,
        };
        if let Ok(mut g) = QODER_PAT_JOB_CACHE.lock() {
            if g.len() > 256 {
                g.clear();
            }
            g.insert(cache_key, resolved.clone());
        }
        resolved
    };

    let mut next = creds.clone();
    next.access_token = Some(Secret::new(entry.access_token));
    next.api_key = None;
    next.provider_specific_data
        .insert("authMethod".into(), json!("pat"));
    if !entry.user_id.is_empty() {
        next.provider_specific_data
            .insert("userId".into(), json!(entry.user_id));
    }
    Ok(next)
}

async fn fetch_qoder_userinfo_id(
    clients: &HttpClients,
    job_token: &str,
    region: &str,
    creds: &Credentials,
) -> String {
    let url = format!("{}/api/v1/userinfo", qoder_openapi_base(region));
    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Bearer {job_token}"));
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("User-Agent".into(), "qodercli/1.0.0".into());
    let target = apply_relay_url(&url, &mut headers, creds);
    let Ok(client) = clients.client_for(&target, Some(creds)) else {
        return String::new();
    };
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    else {
        return String::new();
    };
    if !resp.status().is_success() {
        return String::new();
    }
    let Ok(data) = resp.json::<Value>().await else {
        return String::new();
    };
    data.get("id")
        .or_else(|| data.get("userId"))
        .or_else(|| data.get("user_id"))
        .and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default()
}

/// Resolve live COSY-signed Qoder model catalog (`resolveQoderModels` in `qoderModels.js`).
pub(crate) async fn resolve_qoder_models(
    clients: &HttpClients,
    provider: &str,
    creds: &Credentials,
    force_refresh: bool,
) -> Option<Vec<Value>> {
    let resolved = resolve_qoder_credentials(clients, provider, creds)
        .await
        .ok()?;
    let token = resolved.access_token_str()?;
    let user_id = resolved
        .psd_str("userId")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            resolved
                .connection
                .as_ref()
                .and_then(|c| c.get("userId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })?;
    let region = qoder_region_of(provider);
    let seed = resolved
        .psd_str("userId")
        .or_else(|| resolved.refresh_token.as_ref().map(Secret::expose))
        .unwrap_or(token);
    let cache_key = sha256_hex_str(&format!("qoder:{region}:{seed}"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    if !force_refresh {
        if let Some(hit) = QODER_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.models);
        }
    }

    let list_url = format!(
        "{}/algo/api/v2/model/list",
        qoder_inference_base(&resolved, region)
    );
    let display_name = resolved
        .connection
        .as_ref()
        .and_then(|c| c.get("displayName"))
        .and_then(Value::as_str)
        .or_else(|| resolved.psd_str("displayName"))
        .unwrap_or("");
    let email = resolved
        .connection
        .as_ref()
        .and_then(|c| c.get("email"))
        .and_then(Value::as_str)
        .or_else(|| resolved.psd_str("email"))
        .unwrap_or("");
    let machine_id = resolved.psd_str("machineId").unwrap_or("");
    let cosy_creds = CosyCreds {
        user_id,
        auth_token: token,
        name: display_name,
        email,
        machine_id,
    };
    let mut headers = build_cosy_headers(&[], &list_url, &cosy_creds, None).ok()?;
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("Accept-Encoding".into(), "identity".into());
    let target = apply_relay_url(&list_url, &mut headers, &resolved);
    let client = clients.client_for(&target, Some(&resolved)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: Value = resp.json().await.ok()?;
    let chat = body.get("chat").and_then(Value::as_array)?;
    let mut models = Vec::new();
    for entry in chat {
        let Some(key) = entry
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let display = entry
            .get("display_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(key);
        let ctx = entry
            .get("max_input_tokens")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(131_072);
        let max_out = entry
            .get("max_output_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        models.push(json!({
            "id": key,
            "name": display,
            "contextLength": ctx,
            "isVL": entry.get("is_vl").and_then(Value::as_bool).unwrap_or(false),
            "isReasoning": entry.get("is_reasoning").and_then(Value::as_bool).unwrap_or(false),
            "maxOutputTokens": max_out,
            "description": entry.get("description").and_then(Value::as_str).unwrap_or(""),
        }));
    }
    if models.is_empty() {
        return None;
    }
    if let Ok(mut g) = QODER_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            TimedModelsEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + QODER_CATALOG_TTL_MS,
                models: models.clone(),
            },
        );
    }
    Some(models)
}

// 2. Cline & ClinePass Live Catalog (`clinepassModels.js`)

async fn fetch_cline_raw_models(clients: &HttpClients, creds: &Credentials) -> Option<Vec<Value>> {
    let is_api_key = creds.api_key_str().is_some();
    let token = if is_api_key {
        creds.api_key_str()?
    } else {
        creds.access_token_str()?
    };
    let mut headers = if is_api_key {
        let mut h = IndexMap::new();
        h.insert("Accept".into(), "application/json".into());
        h.insert("Authorization".into(), format!("Bearer {}", token.trim()));
        h
    } else {
        build_cline_headers(token, &[("Accept", "application/json")])
    };
    let target = apply_relay_url(CLINEPASS_MODELS_ENDPOINT, &mut headers, creds);
    let client = clients.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    match val {
        Value::Array(arr) => Some(arr),
        Value::Object(mut obj) => obj.remove("data").and_then(|v| match v {
            Value::Array(a) => Some(a),
            _ => None,
        }),
        _ => None,
    }
}

async fn fetch_cline_free_tier_models(clients: &HttpClients, creds: &Credentials) -> Vec<Value> {
    let mut headers = IndexMap::new();
    headers.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(CLINE_RECOMMENDED_MODELS_ENDPOINT, &mut headers, creds);
    let Ok(client) = clients.client_for(&target, Some(creds)) else {
        return Vec::new();
    };
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(val) = resp.json::<Value>().await else {
        return Vec::new();
    };
    val.get("free")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
                    Some(json!({ "id": id, "name": name }))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(crate) async fn resolve_clinepass_models(
    clients: &HttpClients,
    creds: &Credentials,
) -> Option<Vec<Value>> {
    let raw = fetch_cline_raw_models(clients, creds).await?;
    let models: Vec<Value> = raw
        .into_iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            if !id.starts_with("cline-pass/") {
                return None;
            }
            let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
            Some(json!({ "id": id, "name": name }))
        })
        .collect();
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

pub(crate) async fn resolve_cline_models(
    clients: &HttpClients,
    creds: &Credentials,
) -> Option<Vec<Value>> {
    let raw = fetch_cline_raw_models(clients, creds).await?;
    let mut seen = HashSet::new();
    let mut merged = Vec::new();
    for m in raw {
        let Some(id) = m
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if seen.insert(id.to_string()) {
            let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
            merged.push(json!({ "id": id, "name": name }));
        }
    }
    for free in fetch_cline_free_tier_models(clients, creds).await {
        if let Some(id) = free.get("id").and_then(Value::as_str) {
            if seen.insert(id.to_string()) {
                merged.push(free);
            }
        }
    }
    if merged.is_empty() {
        None
    } else {
        Some(merged)
    }
}

// 3. CommandCode Live Catalog (`commandcodeModels.js`)

pub(crate) fn parse_commandcode_models(data: &Value) -> Vec<Value> {
    let Some(arr) = data.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|m| {
            if m.get("hidden").and_then(Value::as_bool) == Some(true) {
                return None;
            }
            let id = m
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            let name = m
                .pointer("/display/label")
                .or_else(|| m.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(id);
            let modalities = m
                .get("inputModalities")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let efforts = m
                .get("reasoningEfforts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut obj = Map::new();
            obj.insert("id".into(), json!(id));
            obj.insert("name".into(), json!(name));
            obj.insert(
                "description".into(),
                m.pointer("/display/description")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            if let Some(ctx) = m.get("context_length").filter(|v| !v.is_null()) {
                obj.insert("contextLength".into(), ctx.clone());
            }
            if let Some(mo) = m.get("maxOutputTokens").filter(|v| !v.is_null()) {
                obj.insert("maxOutputTokens".into(), mo.clone());
            }
            obj.insert(
                "isVL".into(),
                json!(modalities.iter().any(|v| v.as_str() == Some("image"))),
            );
            obj.insert("isReasoning".into(), json!(!efforts.is_empty()));
            Some(Value::Object(obj))
        })
        .collect()
}

pub(crate) async fn resolve_commandcode_models(
    clients: &HttpClients,
    creds: &Credentials,
) -> Option<Vec<Value>> {
    let mut headers = IndexMap::new();
    if let Some(t) = registry::transport("commandcode") {
        for (k, v) in &t.headers {
            headers.insert(k.clone(), v.clone());
        }
    }
    headers.insert("Accept".into(), "application/json".into());
    let target = apply_relay_url(COMMANDCODE_MODELS_URL, &mut headers, creds);
    let client = clients.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    let models = parse_commandcode_models(&data);
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

// 4. GitHub Copilot Live Catalog (`copilotModels.js`)

fn copilot_catalog_headers(token: &str) -> IndexMap<String, String> {
    let copilot_cfg = registry::transport("github").and_then(|t| t.extra.get("copilot"));
    let vscode_ver = copilot_cfg
        .and_then(|c| c.get("vscodeVersion"))
        .and_then(Value::as_str)
        .unwrap_or("1.107.1");
    let chat_ver = copilot_cfg
        .and_then(|c| c.get("chatVersion"))
        .and_then(Value::as_str)
        .unwrap_or("0.26.7");
    let ua = copilot_cfg
        .and_then(|c| c.get("userAgent"))
        .and_then(Value::as_str)
        .unwrap_or("GitHubCopilotChat/0.26.7");
    let api_ver = copilot_cfg
        .and_then(|c| c.get("apiVersion"))
        .and_then(Value::as_str)
        .unwrap_or("2025-04-01");

    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Bearer {token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Copilot-Integration-Id".into(), "vscode-chat".into());
    headers.insert("editor-version".into(), format!("vscode/{vscode_ver}"));
    headers.insert(
        "editor-plugin-version".into(),
        format!("copilot-chat/{chat_ver}"),
    );
    headers.insert("user-agent".into(), ua.to_string());
    headers.insert("x-github-api-version".into(), api_ver.to_string());
    headers
}

fn parse_copilot_catalog(data: &Value) -> Vec<Value> {
    let Some(arr) = data.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for m in arr {
        if m.pointer("/capabilities/type").and_then(Value::as_str) != Some("chat") {
            continue;
        }
        if let Some(policy) = m.get("policy").and_then(Value::as_object) {
            if policy.get("state").and_then(Value::as_str) != Some("enabled") {
                continue;
            }
        }
        let Some(id) = m
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("id".into(), json!(id));
        obj.insert(
            "name".into(),
            json!(m.get("name").and_then(Value::as_str).unwrap_or(id)),
        );
        if let Some(v) = m.get("version").filter(|v| !v.is_null()) {
            obj.insert("version".into(), v.clone());
        }
        if let Some(c) = m.get("capabilities").filter(|v| !v.is_null()) {
            obj.insert("capabilities".into(), c.clone());
        }
        obj.insert(
            "isDefault".into(),
            json!(m.get("model_picker_enabled") == Some(&Value::Bool(true))),
        );
        models.push(Value::Object(obj));
    }
    models
}

async fn resolve_copilot_models(
    state: &AppState,
    conn_id: &str,
    creds: &mut Credentials,
    force_refresh: bool,
) -> Option<Vec<Value>> {
    let copilot_tok = creds
        .psd_str("copilotToken")
        .map(str::to_string)
        .or_else(|| creds.copilot_token.as_ref().map(|s| s.expose().to_string()))
        .or_else(|| creds.access_token_str().map(str::to_string))?;
    let cache_key = sha256_hex_str(&format!("copilot:{copilot_tok}"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    if !force_refresh {
        if let Some(hit) = COPILOT_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.models);
        }
    }

    let fetch_once = |tok: &str, c: &Credentials| {
        let mut hdrs = copilot_catalog_headers(tok);
        let target = apply_relay_url(COPILOT_MODELS_URL, &mut hdrs, c);
        let clients = state.http.clone();
        let c_clone = c.clone();
        async move {
            let client = clients.client_for(&target, Some(&c_clone)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(10),
                client
                    .get(&target)
                    .headers(build_reqwest_headers(&hdrs))
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            let status = resp.status().as_u16();
            let body = if resp.status().is_success() {
                resp.json::<Value>().await.ok()
            } else {
                None
            };
            Some((status, body))
        }
    };

    let (status, mut body) = fetch_once(&copilot_tok, creds).await?;
    if matches!(status, 401 | 403) && creds.access_token_str().is_some() {
        let exec = DefaultExecutor::new("github");
        if let Some(refreshed) = exec.refresh_credentials(&state.http, creds).await {
            if refreshed.has_credential_update() {
                let _ = persist_refreshed_credentials_to_db(&state.db, conn_id, &refreshed).await;
                apply_refreshed_to_creds(creds, &refreshed);
                if let Some(new_tok) = refreshed
                    .copilot_token
                    .as_ref()
                    .or(refreshed.access_token.as_ref())
                    .map(Secret::expose)
                {
                    if let Some((_, retry_body)) = fetch_once(new_tok, creds).await {
                        body = retry_body;
                    }
                }
            }
        }
    }

    let data = body?;
    let models = parse_copilot_catalog(&data);
    if models.is_empty() {
        return None;
    }
    if let Ok(mut g) = COPILOT_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            TimedModelsEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + STANDARD_CATALOG_TTL_MS,
                models: models.clone(),
            },
        );
    }
    Some(models)
}

// 5. Cursor Live ConnectRPC Catalog (`cursorModels.js`)

fn proto_first_str(fields: &std::collections::BTreeMap<u32, Vec<ProtoValue>>, num: u32) -> String {
    fields
        .get(&num)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_str)
        .unwrap_or_default()
}

fn proto_first_bool(fields: &std::collections::BTreeMap<u32, Vec<ProtoValue>>, num: u32) -> bool {
    fields
        .get(&num)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_varint)
        == Some(1)
}

/// Decode Cursor's `agent.v1.GetUsableModelsResponse` field 1 (`ModelDetails`).
pub(crate) fn parse_cursor_usable_models(payload: &[u8]) -> Vec<Value> {
    let response = decode_message(payload);
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    if let Some(entries) = response.get(&1) {
        for entry in entries {
            let Some(bytes) = entry.as_bytes() else {
                continue;
            };
            let detail = decode_message(bytes);
            let id = proto_first_str(&detail, 1).trim().to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            let display_name = proto_first_str(&detail, 4);
            let display_short = proto_first_str(&detail, 5);
            let display_id = proto_first_str(&detail, 3);
            let name = [
                display_name.as_str(),
                display_short.as_str(),
                display_id.as_str(),
                id.as_str(),
            ]
            .into_iter()
            .map(str::trim)
            .find(|s| !s.is_empty())
            .unwrap_or(&id)
            .to_string();
            models.push(json!({ "id": id, "name": name }));
        }
    }
    models
}

/// Decode Cursor's `agent.v1.AvailableModels` (response field 2) picker flags.
pub(crate) fn parse_cursor_available_models(payload: &[u8]) -> Vec<Value> {
    let response = decode_message(payload);
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    if let Some(entries) = response.get(&2) {
        for entry in entries {
            let Some(bytes) = entry.as_bytes() else {
                continue;
            };
            let fields = decode_message(bytes);
            let id = proto_first_str(&fields, 1).trim().to_string();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            models.push(json!({
                "id": id,
                "defaultOn": proto_first_bool(&fields, 2),
                "isChatOnly": proto_first_bool(&fields, 4),
                "supportsAgent": proto_first_bool(&fields, 5),
                "isHidden": proto_first_bool(&fields, 35),
            }));
        }
    }
    models
}

/// Merge field-2 `AvailableModels` picker flags onto field-1 `ModelDetails` (`mergeCursorModelFlags`).
pub(crate) fn merge_cursor_model_flags(models: Vec<Value>, payload: &[u8]) -> Vec<Value> {
    let available = parse_cursor_available_models(payload);
    if available.is_empty() {
        return models;
    }
    let mut flags_by_id: HashMap<String, Map<String, Value>> = HashMap::new();
    for item in available {
        if let Value::Object(obj) = item {
            if let Some(id) = obj.get("id").and_then(Value::as_str).map(str::to_string) {
                flags_by_id.insert(id, obj);
            }
        }
    }
    models
        .into_iter()
        .map(|mut m| {
            if let Some(obj) = m.as_object_mut() {
                if let Some(id) = obj.get("id").and_then(Value::as_str) {
                    if let Some(flags) = flags_by_id.get(id) {
                        for (k, v) in flags {
                            if k != "id" {
                                obj.insert(k.clone(), v.clone());
                            }
                        }
                    }
                }
            }
            m
        })
        .collect()
}

/// Resolve the live Cursor model catalog via ConnectRPC `AgentService/GetUsableModels`
/// (`resolveCursorModels` in `open-sse/services/cursorModels.js`).
pub(crate) async fn resolve_cursor_models(
    clients: &HttpClients,
    creds: &Credentials,
    force_refresh: bool,
) -> Option<Vec<Value>> {
    let access_token = creds.access_token_str()?;
    let machine_id = creds.psd_str("machineId").filter(|s| !s.is_empty())?;

    let cache_key = sha256_hex_str(&format!("cursor:{machine_id}:{access_token}"));
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force_refresh {
        if let Some(hit) = CURSOR_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.models);
        }
    }

    let models_url = registry::oauth_config("cursor")
        .and_then(|o| {
            let base = o.get("agentEndpoint").and_then(Value::as_str)?;
            let path = o.get("modelsEndpoint").and_then(Value::as_str)?;
            Some(format!("{}{path}", base.trim_end_matches('/')))
        })
        .unwrap_or_else(|| CURSOR_MODELS_URL.to_string());

    let ghost_mode = creds
        .provider_specific_data
        .get("ghostMode")
        .and_then(Value::as_bool)
        != Some(false);
    let mut headers = build_cursor_headers(access_token, Some(machine_id), ghost_mode).ok()?;
    headers.shift_remove("connect-accept-encoding");
    headers.shift_remove("connect-protocol-version");
    headers.insert("accept".into(), "application/proto".into());
    headers.insert("content-type".into(), "application/proto".into());

    let target = apply_relay_url(&models_url, &mut headers, creds);
    let client = clients.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&target)
            .headers(build_reqwest_headers(&headers))
            .body(Vec::<u8>::new())
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    let usable = parse_cursor_usable_models(&body);
    let models = merge_cursor_model_flags(usable, &body);
    if models.is_empty() {
        return None;
    }
    if let Ok(mut g) = CURSOR_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            TimedModelsEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + STANDARD_CATALOG_TTL_MS,
                models: models.clone(),
            },
        );
    }
    Some(models)
}

// 6. Grok CLI Live Catalog (`grokCliModels.js`)

pub(crate) fn parse_grok_cli_models(data: &Value) -> Vec<Value> {
    let entries: Vec<(Option<String>, &Value)> = match data {
        Value::Array(arr) => arr.iter().map(|v| (None, v)).collect(),
        _ => match data
            .get("data")
            .or_else(|| data.get("models"))
            .or_else(|| data.get("results"))
        {
            Some(Value::Array(arr)) => arr.iter().map(|v| (None, v)).collect(),
            Some(Value::Object(map)) => map.iter().map(|(k, v)| (Some(k.clone()), v)).collect(),
            _ => Vec::new(),
        },
    };
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for (key, raw) in entries {
        let owned_obj;
        let item = match raw {
            Value::String(s) => {
                owned_obj = json!({ "id": s });
                &owned_obj
            }
            Value::Object(_) => raw,
            _ => continue,
        };
        let Some(obj_map) = item.as_object() else {
            continue;
        };
        let id_str = obj_map
            .get("id")
            .or_else(|| obj_map.get("model_id"))
            .or_else(|| obj_map.get("modelId"))
            .or_else(|| obj_map.get("model"))
            .or_else(|| obj_map.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| key.as_deref().map(str::trim).filter(|s| !s.is_empty()))
            .or_else(|| {
                obj_map
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        let Some(id) = id_str else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let mut out = obj_map.clone();
        out.insert("id".into(), json!(id));
        let name = obj_map
            .get("display_name")
            .or_else(|| obj_map.get("displayName"))
            .or_else(|| obj_map.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(id);
        out.insert("name".into(), json!(name));
        let ctx = obj_map
            .get("context_length")
            .or_else(|| obj_map.get("contextLength"))
            .or_else(|| obj_map.get("context_window"))
            .or_else(|| obj_map.get("contextWindow"))
            .and_then(Value::as_i64)
            .filter(|&n| n > 0);
        let max_out = obj_map
            .get("max_output_tokens")
            .or_else(|| obj_map.get("maxOutputTokens"))
            .and_then(Value::as_i64)
            .filter(|&n| n > 0);
        if let Some(c) = ctx {
            out.insert("contextLength".into(), json!(c));
        }
        if let Some(mo) = max_out {
            out.insert("maxOutputTokens".into(), json!(mo));
        }
        if id == GROK_CLI_MODEL {
            if !out.contains_key("contextLength") {
                out.insert("contextLength".into(), json!(500_000));
            }
            if !out.contains_key("maxOutputTokens") {
                out.insert("maxOutputTokens".into(), json!(64_000));
            }
        }
        models.push(Value::Object(out));
    }
    models
}

async fn resolve_grok_cli_models(
    state: &AppState,
    conn_id: &str,
    creds: &mut Credentials,
) -> (Vec<Value>, Option<String>) {
    let Some(mut access_token) = creds.access_token_str().map(str::to_string) else {
        return (Vec::new(), Some("Grok CLI access token is missing.".into()));
    };
    let models_url = format!("{GROK_CLI_BASE_URL}/models");

    let send_once = |tok: &str, c: &Credentials| {
        let mut hdrs = build_grok_cli_headers(tok, &c.provider_specific_data);
        let target = apply_relay_url(&models_url, &mut hdrs, c);
        let clients = state.http.clone();
        let c_clone = c.clone();
        async move {
            let client = clients
                .client_for(&target, Some(&c_clone))
                .map_err(|e| format!("Grok CLI model discovery failed: {e}"))?;
            let resp = tokio::time::timeout(
                Duration::from_secs(12),
                client
                    .get(&target)
                    .headers(build_reqwest_headers(&hdrs))
                    .send(),
            )
            .await
            .map_err(|_| "Grok CLI model discovery timed out".to_string())?
            .map_err(|e| format!("Grok CLI model discovery failed: {e}"))?;
            Ok::<reqwest::Response, String>(resp)
        }
    };

    let mut resp = match send_once(&access_token, creds).await {
        Ok(r) => r,
        Err(w) => return (Vec::new(), Some(w)),
    };
    if matches!(resp.status().as_u16(), 401 | 403) && creds.refresh_token.is_some() {
        let exec = DefaultExecutor::new("grok-cli");
        if let Some(refreshed) = exec.refresh_credentials(&state.http, creds).await {
            if refreshed.has_credential_update() {
                let _ = persist_refreshed_credentials_to_db(&state.db, conn_id, &refreshed).await;
                apply_refreshed_to_creds(creds, &refreshed);
                if let Some(new_tok) = refreshed.access_token.as_ref().map(Secret::expose) {
                    access_token = new_tok.to_string();
                    if let Ok(retried) = send_once(&access_token, creds).await {
                        resp = retried;
                    }
                }
            }
        }
    }
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let detail = resp.text().await.unwrap_or_default();
        let tail = if detail.is_empty() {
            String::new()
        } else {
            format!(": {}", truncate_chars(&detail, 160))
        };
        return (
            Vec::new(),
            Some(format!("Grok CLI model discovery failed ({st}){tail}")),
        );
    }
    let data = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    let models = parse_grok_cli_models(&data);
    if models.is_empty() {
        (
            Vec::new(),
            Some("Grok CLI returned no selectable models.".into()),
        )
    } else {
        (models, None)
    }
}

// 7. Kimchi Live Catalog (`kimchiModels.js`)

pub(crate) fn normalize_kimchi_model(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let id = obj
        .get("slug")
        .or_else(|| obj.get("id"))
        .or_else(|| obj.get("model"))
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let input_modalities: Vec<String> = obj
        .get("input_modalities")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| *s == "text" || *s == "image")
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let limits = obj.get("limits").and_then(Value::as_object);
    let ctx = limits
        .and_then(|l| l.get("context_window"))
        .or_else(|| obj.get("contextLength"))
        .or_else(|| obj.get("context_length"))
        .and_then(Value::as_i64)
        .filter(|&n| n > 0);
    let max_out = limits
        .and_then(|l| l.get("max_output_tokens"))
        .or_else(|| obj.get("maxOutputTokens"))
        .or_else(|| obj.get("max_output_tokens"))
        .and_then(Value::as_i64)
        .filter(|&n| n > 0);
    let upstream_provider = obj
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let reasoning = obj.get("reasoning").and_then(Value::as_bool) == Some(true);
    let has_image = input_modalities.iter().any(|m| m == "image");
    let kind = if has_image { "imageToText" } else { "llm" };
    let name = obj
        .get("display_name")
        .or_else(|| obj.get("displayName"))
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(id);

    let mut caps = Map::new();
    caps.insert("vision".into(), json!(has_image));
    caps.insert("reasoning".into(), json!(reasoning));
    if let Some(c) = ctx {
        caps.insert("contextWindow".into(), json!(c));
    }
    if let Some(mo) = max_out {
        caps.insert("maxOutput".into(), json!(mo));
    }
    if !upstream_provider.is_empty() {
        caps.insert("upstreamProvider".into(), json!(upstream_provider));
    }

    let mut out = obj.clone();
    out.insert("id".into(), json!(id));
    out.insert("name".into(), json!(name));
    out.insert("provider".into(), json!(upstream_provider));
    out.insert("upstreamProvider".into(), json!(upstream_provider));
    out.insert("reasoning".into(), json!(reasoning));
    out.insert("inputModalities".into(), json!(input_modalities));
    out.insert("kind".into(), json!(kind));
    out.insert("type".into(), json!(kind));
    out.insert("isVL".into(), json!(has_image));
    out.insert("isReasoning".into(), json!(reasoning));
    out.insert("capabilities".into(), Value::Object(caps));
    if let Some(c) = ctx {
        out.insert("contextLength".into(), json!(c));
    }
    if let Some(mo) = max_out {
        out.insert("maxOutputTokens".into(), json!(mo));
    }
    if upstream_provider == "anthropic" {
        out.insert(
            "compat".into(),
            json!({ "supportsReasoningEffort": false, "cacheControlFormat": "anthropic" }),
        );
    }
    Some(Value::Object(out))
}

async fn resolve_kimchi_models(
    clients: &HttpClients,
    creds: &Credentials,
    force_refresh: bool,
) -> Option<Vec<Value>> {
    let token = creds
        .access_token_str()
        .or_else(|| creds.api_key_str())
        .or_else(|| creds.psd_str("apiKey"))?;
    let endpoint = creds
        .psd_str("kimchiEndpoint")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(KIMCHI_API)
        .trim_end_matches('/');
    let seed = creds
        .psd_str("userId")
        .or_else(|| creds.psd_str("username"))
        .or_else(|| creds.refresh_token.as_ref().map(Secret::expose))
        .unwrap_or(token);
    let cache_key = sha256_hex_str(&format!("kimchi:{endpoint}:{seed}"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    if !force_refresh {
        if let Some(hit) = KIMCHI_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.models);
        }
    }

    let url = format!("{endpoint}/v1/models/metadata?include_in_cli=true");
    let mut headers = IndexMap::new();
    headers.insert("Accept".into(), "application/json".into());
    headers.insert("Authorization".into(), format!("Bearer {token}"));
    headers.insert("User-Agent".into(), KIMCHI_USER_AGENT.into());
    let target = apply_relay_url(&url, &mut headers, creds);
    let client = clients.client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(20),
        client
            .get(&target)
            .headers(build_reqwest_headers(&headers))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    let models: Vec<Value> = data
        .get("models")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(normalize_kimchi_model)
        .collect();
    if models.is_empty() {
        return None;
    }
    if let Ok(mut g) = KIMCHI_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            TimedModelsEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + STANDARD_CATALOG_TTL_MS,
                models: models.clone(),
            },
        );
    }
    Some(models)
}

/// CodeBuddy `/v3/config` (CN/intl) — the authoritative product-config catalog
/// (`resolveCodeBuddyModels` in `open-sse/services/codebuddyModels.js`).
/// Persists the parsed metadata into `registry::codebuddy` so the synchronous
/// capability/thinking-level tables pick it up.
async fn resolve_codebuddy_models(
    state: &AppState,
    conn_id: &str,
    provider: &str,
    creds: &mut Credentials,
) -> Option<Vec<Value>> {
    use crate::registry::codebuddy;

    let provider_id = codebuddy::normalize_provider(provider)?;
    let mut token = creds
        .access_token_str()
        .or_else(|| creds.api_key_str())?
        .to_string();
    let (url, user_agent, ide_kind) = if provider_id == "codebuddy-intl" {
        (
            "https://www.codebuddy.ai/v3/config",
            "IDE/2.108.1 CodeBuddy/2.108.1",
            "IDE",
        )
    } else {
        (
            "https://copilot.tencent.com/v3/config",
            "CLI/2.108.1 CodeBuddy/2.108.1",
            "CLI",
        )
    };

    let fetch = |t: String, snapshot: Credentials| {
        let clients = state.http.clone();
        let target = url.to_string();
        let ua = user_agent.to_string();
        let ide = ide_kind.to_string();
        async move {
            let mut hdrs = IndexMap::new();
            hdrs.insert("Accept".into(), "application/json".into());
            hdrs.insert("Authorization".into(), format!("Bearer {t}"));
            hdrs.insert("User-Agent".into(), ua);
            hdrs.insert("X-Product".into(), "SaaS".into());
            hdrs.insert("X-IDE-Type".into(), ide.clone());
            hdrs.insert("X-IDE-Name".into(), ide);
            hdrs.insert("x-requested-with".into(), "XMLHttpRequest".into());
            hdrs.insert("x-codebuddy-request".into(), "1".into());
            let client = clients.client_for(&target, Some(&snapshot)).ok()?;
            tokio::time::timeout(
                Duration::from_secs(8),
                client
                    .get(&target)
                    .headers(build_reqwest_headers(&hdrs))
                    .send(),
            )
            .await
            .ok()?
            .ok()
        }
    };

    let mut resp = fetch(token.clone(), creds.clone()).await?;
    if matches!(resp.status().as_u16(), 401 | 403) && creds.refresh_token.is_some() {
        let exec = DefaultExecutor::new(provider_id);
        if let Some(refreshed) = exec.refresh_credentials(&state.http, creds).await {
            if refreshed.has_credential_update() {
                let _ = persist_refreshed_credentials_to_db(&state.db, conn_id, &refreshed).await;
                apply_refreshed_to_creds(creds, &refreshed);
                if let Some(new_tok) = refreshed.access_token.as_ref().map(Secret::expose) {
                    token = new_tok.to_string();
                    resp = fetch(token.clone(), creds.clone()).await?;
                }
            }
        }
    }
    if !resp.status().is_success() {
        return None;
    }
    let payload: Value = resp.json().await.ok()?;
    let data = payload.get("data").unwrap_or(&payload);
    let raw_models = data.get("models").and_then(Value::as_array)?;

    let entries: Vec<codebuddy::CodeBuddyModel> = raw_models
        .iter()
        .filter(|raw| codebuddy::is_chat_model(raw))
        .filter_map(codebuddy::normalize_model)
        .collect();
    // Do not wipe a valid catalog when the payload only has media/default rows.
    if entries.is_empty() {
        return None;
    }
    let mut models: Vec<Value> = entries
        .iter()
        .map(|e| json!({ "id": e.id, "name": e.name }))
        .collect();
    codebuddy::restore_catalog(provider_id, entries);
    // Legacy ids stay selectable even when the snapshot drops them.
    for (id, name) in codebuddy::legacy_published_models(provider_id) {
        if models.iter().any(|m| m["id"] == json!(id)) {
            continue;
        }
        models.push(json!({ "id": id, "name": name }));
    }
    Some(models)
}

// 8. Kiro Live Catalog (`kiroModels.js`)

fn region_from_profile_arn(profile_arn: &str) -> &str {
    let mut parts = profile_arn.split(':');
    let _ = (parts.next(), parts.next(), parts.next());
    parts
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1")
}

fn format_kiro_display_name(
    model_name: Option<&str>,
    model_id: &str,
    rate_multiplier: Option<f64>,
) -> String {
    let base = model_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(model_id);
    if let Some(rate) =
        rate_multiplier.filter(|r| r.is_finite() && *r > 0.0 && (*r - 1.0).abs() >= 1e-9)
    {
        format!("Kiro {base} ({rate:.1}x credit)")
    } else {
        format!("Kiro {base}")
    }
}

/// Expand raw Kiro `ListAvailableModels` entries into 9router variants (`-thinking`, `-agentic`, `-thinking-agentic`).
pub(crate) fn expand_kiro_models(raw: &[Value]) -> Vec<Value> {
    let mut expanded = Vec::new();
    for m in raw {
        let Some(obj) = m.as_object() else {
            continue;
        };
        let Some(upstream_id) = obj
            .get("modelId")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let safe_upstream = upstream_id.strip_suffix("-agentic").unwrap_or(upstream_id);
        let safe_upstream = safe_upstream
            .strip_suffix("-thinking")
            .unwrap_or(safe_upstream);
        let rate_mult = obj
            .get("rateMultiplier")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .filter(|r| r.is_finite());
        let display = format_kiro_display_name(
            obj.get("modelName").and_then(Value::as_str),
            safe_upstream,
            rate_mult,
        );
        let ctx = m
            .pointer("/tokenLimits/maxInputTokens")
            .and_then(Value::as_i64)
            .filter(|&n| n > 0)
            .unwrap_or(200_000);
        let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
        let rate_val = rate_mult.unwrap_or(1.0);
        let is_auto = safe_upstream == "auto";

        let mut variants = vec![
            (safe_upstream.to_string(), display.clone(), false, false),
            (
                format!("{safe_upstream}-thinking"),
                format!("{display} (Thinking)"),
                true,
                false,
            ),
        ];
        if !is_auto {
            variants.push((
                format!("{safe_upstream}-agentic"),
                format!("{display} (Agentic)"),
                false,
                true,
            ));
            variants.push((
                format!("{safe_upstream}-thinking-agentic"),
                format!("{display} (Thinking + Agentic)"),
                true,
                true,
            ));
        }

        for (vid, vname, thinking, agentic) in variants {
            expanded.push(json!({
                "id": vid,
                "name": vname,
                "upstreamModelId": upstream_id,
                "contextLength": ctx,
                "rateMultiplier": rate_val,
                "capabilities": {
                    "thinking": thinking,
                    "agentic": agentic,
                },
                "description": desc,
            }));
        }
    }
    expanded
}

async fn resolve_kiro_models(
    state: &AppState,
    conn_id: &str,
    creds: &mut Credentials,
    force_refresh: bool,
) -> Option<Vec<Value>> {
    let tok = creds.access_token_str()?;
    let seed = creds
        .psd_str("profileArn")
        .or_else(|| creds.psd_str("clientId"))
        .or_else(|| creds.refresh_token.as_ref().map(Secret::expose))
        .unwrap_or(tok);
    let cache_key = sha256_hex_str(&format!("kiro:{seed}"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    if !force_refresh {
        if let Some(hit) = KIRO_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.models);
        }
    }

    let fetch_raw = |c: &Credentials| {
        let profile_arn = c.psd_str("profileArn").unwrap_or("");
        let region = region_from_profile_arn(profile_arn);
        let auth_method = c.psd_str("authMethod").unwrap_or("");
        let is_api_key = auth_method == "api_key";
        let is_ext_idp = auth_method == "external_idp";
        let mut params = vec![("origin", "AI_EDITOR".to_string())];
        if !profile_arn.is_empty() && !is_api_key {
            params.push(("profileArn", profile_arn.to_string()));
        }
        let query = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(params)
            .finish();
        let url = format!("https://q.{region}.amazonaws.com/ListAvailableModels?{query}");
        let mut headers = build_kiro_identity_headers(c, "runtime");
        headers.insert("x-amzn-kiro-agent-mode".into(), "vibe".into());
        headers.insert("x-amzn-codewhisperer-optout".into(), "true".into());
        headers.insert("amz-sdk-request".into(), "attempt=1; max=1".into());
        headers.insert(
            "amz-sdk-invocation-id".into(),
            uuid::Uuid::new_v4().to_string(),
        );
        headers.insert("Accept".into(), "application/json".into());
        headers.insert(
            "Authorization".into(),
            format!("Bearer {}", c.access_token_str().unwrap_or("")),
        );
        if is_api_key {
            headers.insert("TokenType".into(), "API_KEY".into());
        } else if is_ext_idp {
            headers.insert("TokenType".into(), "EXTERNAL_IDP".into());
        }
        let target = apply_relay_url(&url, &mut headers, c);
        let clients = state.http.clone();
        let c_clone = c.clone();
        async move {
            let client = clients.client_for(&target, Some(&c_clone)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .get(&target)
                    .headers(build_reqwest_headers(&headers))
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            let status = resp.status().as_u16();
            let raw = if resp.status().is_success() {
                resp.json::<Value>()
                    .await
                    .ok()
                    .and_then(|v| v.get("models").and_then(Value::as_array).cloned())
            } else {
                None
            };
            Some((status, raw))
        }
    };

    let (status, mut raw) = fetch_raw(creds).await?;
    if status == 401 && creds.refresh_token.is_some() {
        let exec = DefaultExecutor::new("kiro");
        if let Some(refreshed) = exec.refresh_credentials(&state.http, creds).await {
            if refreshed.has_credential_update() {
                let _ = persist_refreshed_credentials_to_db(&state.db, conn_id, &refreshed).await;
                apply_refreshed_to_creds(creds, &refreshed);
                if let Some((_, retry_raw)) = fetch_raw(creds).await {
                    raw = retry_raw;
                }
            }
        }
    }

    let raw_models = raw?;
    let expanded = expand_kiro_models(&raw_models);
    if let Ok(mut g) = KIRO_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            TimedModelsEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + STANDARD_CATALOG_TTL_MS,
                models: expanded.clone(),
            },
        );
    }
    Some(expanded)
}

// 9. MiniMax Live Dual-Endpoint Catalog (`minimaxModels.js`)

async fn fetch_minimax_endpoint_models(
    clients: &HttpClients,
    url: &str,
    headers: IndexMap<String, String>,
    creds: &Credentials,
) -> Option<Vec<Value>> {
    let mut hdrs = headers;
    let target = apply_relay_url(url, &mut hdrs, creds);
    let client = clients.no_redirect_client_for(&target, Some(creds)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(5),
        client
            .get(&target)
            .headers(build_reqwest_headers(&hdrs))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val: Value = resp.json().await.ok()?;
    let models: Vec<Value> = val
        .get("data")
        .and_then(Value::as_array)?
        .iter()
        .filter(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
        .cloned()
        .collect();
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

async fn resolve_minimax_models(clients: &HttpClients, creds: &Credentials) -> Option<Vec<Value>> {
    let key = creds.api_key_str()?;
    let fingerprint = sha256_hex_str(key);
    let now_ms = chrono::Utc::now().timestamp_millis();

    let prev = MINIMAX_CATALOG_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&fingerprint).cloned());
    if let Some(ref hit) = prev {
        if hit.expires_at_ms > now_ms {
            return hit.models.clone();
        }
    }

    let mut oa_hdrs = IndexMap::new();
    oa_hdrs.insert("Authorization".into(), format!("Bearer {key}"));
    let mut an_hdrs = IndexMap::new();
    an_hdrs.insert("x-api-key".into(), key.to_string());
    an_hdrs.insert("anthropic-version".into(), "2023-06-01".into());

    let (openai, anthropic) = tokio::join!(
        fetch_minimax_endpoint_models(clients, "https://api.minimax.io/v1/models", oa_hdrs, creds),
        fetch_minimax_endpoint_models(
            clients,
            "https://api.minimax.io/anthropic/v1/models",
            an_hdrs,
            creds
        ),
    );
    let both_ok = openai.is_some() && anthropic.is_some();
    let eff_openai = openai.or_else(|| prev.as_ref().and_then(|p| p.openai.clone()));
    let eff_anthropic = anthropic.or_else(|| prev.as_ref().and_then(|p| p.anthropic.clone()));

    let mut names: IndexMap<String, String> = IndexMap::new();
    for list in [eff_openai.as_deref(), eff_anthropic.as_deref()]
        .into_iter()
        .flatten()
    {
        for m in list {
            if let Some(id) = m.get("id").and_then(Value::as_str) {
                let display = m
                    .get("display_name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| names.get(id).cloned())
                    .unwrap_or_else(|| id.to_string());
                names.insert(id.to_string(), display);
            }
        }
    }

    let result = if names.is_empty() {
        None
    } else {
        let mut by_id: IndexMap<String, Value> = IndexMap::new();
        for m in registry::models::models_for_provider("minimax") {
            by_id.insert(
                m.id.clone(),
                json!({
                    "id": m.id,
                    "name": m.name.as_deref().unwrap_or(&m.id),
                }),
            );
        }
        for (id, name) in names {
            let mut merged = by_id
                .get(&id)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let existing_name = merged
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string);
            let final_name = if name == id {
                existing_name.unwrap_or_else(|| id.clone())
            } else {
                name
            };
            merged.insert("id".into(), json!(id));
            merged.insert("name".into(), json!(final_name));
            by_id.insert(id, Value::Object(merged));
        }
        Some(by_id.into_values().collect::<Vec<Value>>())
    };

    if let Ok(mut g) = MINIMAX_CATALOG_CACHE.lock() {
        if g.len() >= 128 && !g.contains_key(&fingerprint) {
            if let Some(first_k) = g.keys().next().cloned() {
                g.remove(&first_k);
            }
        }
        let ttl = if both_ok {
            MINIMAX_CATALOG_TTL_MS
        } else {
            MINIMAX_PARTIAL_TTL_MS
        };
        g.insert(
            fingerprint,
            MiniMaxCatalogEntry {
                expires_at_ms: chrono::Utc::now().timestamp_millis() + ttl,
                openai: eff_openai,
                anthropic: eff_anthropic,
                models: result.clone(),
            },
        );
    }
    result
}

// 10. Zed Live Model Mapping (`zedAuth.js` + `providers/[id]/models/route.js`)

pub(crate) fn map_zed_raw_model(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    if obj.get("is_disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let id = match obj.get("id")? {
        Value::String(s) if !s.is_empty() => s.clone(),
        Value::Array(arr) => arr
            .first()
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string(),
        Value::Object(m) => m
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?
            .to_string(),
        _ => return None,
    };
    let name = obj
        .get("display_name")
        .or_else(|| obj.get("displayName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&id);
    let supports_images = obj.get("supports_images").and_then(Value::as_bool) == Some(true);
    let supports_thinking = obj.get("supports_thinking").and_then(Value::as_bool) == Some(true);
    let mut out = Map::new();
    out.insert("id".into(), json!(id));
    out.insert("name".into(), json!(name));
    if let Some(p) = obj.get("provider").filter(|v| !v.is_null()) {
        out.insert("provider".into(), p.clone());
    }
    if let Some(v) = obj
        .get("max_token_count")
        .or_else(|| obj.get("maxTokenCount"))
        .filter(|v| !v.is_null())
    {
        out.insert("contextLength".into(), v.clone());
    }
    if let Some(v) = obj
        .get("max_token_count_in_max_mode")
        .or_else(|| obj.get("maxTokenCountInMaxMode"))
        .filter(|v| !v.is_null())
    {
        out.insert("contextLengthInMaxMode".into(), v.clone());
    }
    if let Some(v) = obj
        .get("max_output_tokens")
        .or_else(|| obj.get("maxOutputTokens"))
        .filter(|v| !v.is_null())
    {
        out.insert("maxOutputTokens".into(), v.clone());
    }
    out.insert(
        "supportsTools".into(),
        json!(obj.get("supports_tools").and_then(Value::as_bool) == Some(true)),
    );
    out.insert("supportsImages".into(), json!(supports_images));
    out.insert("supportsThinking".into(), json!(supports_thinking));
    out.insert(
        "supportsDisablingThinking".into(),
        json!(
            obj.get("supports_disabling_thinking")
                .and_then(Value::as_bool)
                == Some(true)
        ),
    );
    out.insert(
        "supportsFastMode".into(),
        json!(obj.get("supports_fast_mode").and_then(Value::as_bool) == Some(true)),
    );
    out.insert(
        "supportsServerSideCompaction".into(),
        json!(
            obj.get("supports_server_side_compaction")
                .and_then(Value::as_bool)
                == Some(true)
        ),
    );
    out.insert(
        "supportedEffortLevels".into(),
        obj.get("supported_effort_levels")
            .or_else(|| obj.get("supportedEffortLevels"))
            .and_then(Value::as_array)
            .cloned()
            .map(Value::Array)
            .unwrap_or_else(|| json!([])),
    );
    out.insert(
        "supportsStreamingTools".into(),
        json!(obj.get("supports_streaming_tools").and_then(Value::as_bool) == Some(true)),
    );
    out.insert(
        "supportsParallelToolCalls".into(),
        json!(
            obj.get("supports_parallel_tool_calls")
                .and_then(Value::as_bool)
                == Some(true)
        ),
    );
    out.insert("isVL".into(), json!(supports_images));
    out.insert("isReasoning".into(), json!(supports_thinking));
    Some(Value::Object(out))
}

// ─────────────────────────────────────────────────────────────────────────────
// Model Capability Enrichment & `GET /api/providers/{id}/models`
// ─────────────────────────────────────────────────────────────────────────────

/// Fill in registry-derived capability fields (`contextLength`, `isVL`, `isReasoning`,
/// `thinking_levels`, `maxOutputTokens` for minimax) without overwriting provider-supplied
/// values (`withModelCapabilities` in `src/app/api/providers/[id]/models/route.js`), while
/// keeping backward-compatible `capabilities` when not already set.
pub(crate) fn with_model_capabilities(provider: &str, models: Vec<Value>) -> Vec<Value> {
    models
        .into_iter()
        .map(|mut item| {
            let Some(obj) = item.as_object_mut() else {
                return item;
            };
            let id = obj
                .get("id")
                .or_else(|| obj.get("slug"))
                .or_else(|| obj.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let Some(id) = id.filter(|s| !s.is_empty()) else {
                return item;
            };
            let caps = registry::capabilities::get_capabilities_for_model(provider, &id);
            let levels = registry::capabilities::get_thinking_levels(Some(provider), &id);

            let has_ctx = obj.get("contextLength").is_some_and(|v| !v.is_null());
            if !has_ctx {
                if let Some(ctx) = caps.context_length {
                    obj.insert("contextLength".into(), json!(ctx));
                }
            }
            if provider == "minimax" && obj.get("maxOutputTokens").is_none_or(Value::is_null) {
                if let Some(mo) = caps.max_output_tokens {
                    obj.insert("maxOutputTokens".into(), json!(mo));
                }
            }
            if obj.get("isVL").is_none_or(Value::is_null) {
                obj.insert("isVL".into(), json!(caps.vision));
            }
            if obj.get("isReasoning").is_none_or(Value::is_null) {
                obj.insert("isReasoning".into(), json!(caps.reasoning));
            }
            if let Some(lvls) = levels.filter(|v| !v.is_empty()) {
                obj.insert("thinking_levels".into(), json!(lvls));
            }
            if !obj.contains_key("capabilities") {
                obj.insert(
                    "capabilities".into(),
                    json!({
                        "vision": caps.vision,
                        "tools": caps.tools,
                        "reasoning": caps.reasoning,
                        "pdf": caps.pdf,
                    }),
                );
            }
            item
        })
        .collect()
}

fn static_provider_models(provider_id: &str) -> Vec<Value> {
    let alias = registry::provider_alias(provider_id);
    registry::models::models_for_provider(&alias)
        .iter()
        .map(|m| {
            let mut obj = Map::new();
            obj.insert("id".into(), json!(m.id));
            obj.insert("name".into(), json!(m.name.as_deref().unwrap_or(&m.id)));
            if let Some(k) = &m.kind {
                obj.insert("kind".into(), json!(k));
            }
            if let Some(u) = &m.upstream_model_id {
                obj.insert("upstreamModelId".into(), json!(u));
            }
            for (k, v) in &m.extra {
                obj.entry(k.clone()).or_insert_with(|| v.clone());
            }
            Value::Object(obj)
        })
        .collect()
}

fn parse_openai_style_models(data: &Value) -> Vec<Value> {
    if let Some(arr) = data.as_array() {
        return arr.clone();
    }
    data.get("data")
        .or_else(|| data.get("models"))
        .or_else(|| data.get("results"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn parse_gemini_cli_models(data: &Value) -> Vec<Value> {
    if let Some(arr) = data.get("models").and_then(Value::as_array) {
        return arr
            .iter()
            .filter_map(|item| {
                let id = item
                    .get("id")
                    .or_else(|| item.get("model"))
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                let name = item
                    .get("displayName")
                    .or_else(|| item.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                Some(json!({ "id": id, "name": name }))
            })
            .collect();
    }
    if let Some(map) = data.get("models").and_then(Value::as_object) {
        return map
            .iter()
            .filter(|(_, info)| info.get("isInternal").and_then(Value::as_bool) != Some(true))
            .map(|(id, info)| {
                let name = info
                    .get("displayName")
                    .or_else(|| info.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or(id);
                json!({ "id": id, "name": name })
            })
            .collect();
    }
    Vec::new()
}

fn append_codex_review_models(models: Vec<Value>) -> Vec<Value> {
    let mut out = Vec::with_capacity(models.len() * 2);
    for model in models {
        let Some(obj) = model.as_object() else {
            continue;
        };
        // Hidden and disabled rows are dropped outright (`model.visibility === "hide"`).
        if obj.get("visibility").and_then(Value::as_str) == Some("hide")
            || crate::translator::concerns::truthy(obj.get("disabled"))
        {
            continue;
        }
        let Some(id) = obj
            .get("id")
            .or_else(|| obj.get("slug"))
            .or_else(|| obj.get("model"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let name = obj
            .get("display_name")
            .or_else(|| obj.get("displayName"))
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let mut normalized = obj.clone();
        normalized.insert("id".into(), json!(id));
        normalized.insert("name".into(), json!(name));

        let mtype = obj.get("type").and_then(Value::as_str).unwrap_or("llm");
        let is_chat = !matches!(
            mtype,
            "image" | "embedding" | "stt" | "tts" | "video" | "systemone"
        ) && !id.to_ascii_lowercase().contains("embed");
        if !is_chat || id.ends_with("-review") {
            out.push(Value::Object(normalized));
        } else {
            let mut review = normalized.clone();
            review.insert("id".into(), json!(format!("{id}-review")));
            review.insert("name".into(), json!(format!("{name} Review")));
            review.insert("upstreamModelId".into(), json!(id));
            review.insert("quotaFamily".into(), json!("review"));
            out.push(Value::Object(normalized));
            out.push(Value::Object(review));
        }
    }
    out
}

fn direct_provider_models_url(provider: &str, creds: &Credentials) -> Option<String> {
    // `xiaomi-tokenplan`, `kimi` and `llm7` resolve their catalog URL from the account.
    match provider {
        "xiaomi-tokenplan" => {
            return Some(format!(
                "{}/models",
                resolve_xiaomi_tokenplan_base_url(&creds.provider_specific_data)
            ))
        }
        "llm7" => {
            if let Some(base) = creds
                .psd_str("baseUrl")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(format!("{}/models", base.trim_end_matches('/')));
            }
        }
        "kimi" => {
            return Some(
                if crate::executor::providers::is_kimi_platform_api_key(creds) {
                    KIMI_PLATFORM_MODELS_URL.to_string()
                } else {
                    "https://api.kimi.com/coding/v1/models".to_string()
                },
            )
        }
        _ => {}
    }
    if let Some(url) = direct_models_url_static(provider) {
        return Some(url.to_string());
    }
    // Anything else that advertises a models endpoint: `modelsFetcher` first (public
    // catalogs), then the registry `validateUrl` for the endpoints that double as one.
    if let Some(url) = registry::transport(provider)
        .and_then(|t| t.extra.get("modelsFetcher"))
        .and_then(|f| f.get("url"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(url.to_string());
    }
    crate::catalog_providers::REGISTRY_MODEL_ENDPOINTS
        .contains(&provider)
        .then(|| {
            registry::transport(provider)
                .and_then(|t| t.extra.get("validateUrl"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .flatten()
}

/// `PROVIDER_MODELS_CONFIG` entries whose URL is a plain constant.
fn direct_models_url_static(provider: &str) -> Option<&'static str> {
    match provider {
        "muse" => Some("https://api.meta.ai/v1/models"),
        "claude" => Some("https://api.anthropic.com/v1/models?limit=1000"),
        "gemini" => Some("https://generativelanguage.googleapis.com/v1beta/models"),
        "antigravity" => {
            Some("https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels")
        }
        "openai" => Some("https://api.openai.com/v1/models"),
        "openrouter" => Some("https://openrouter.ai/api/v1/models"),
        "nous" => Some(NOUS_MODELS_URL),
        "anthropic" => Some("https://api.anthropic.com/v1/models"),
        "alicode" => Some("https://coding.dashscope.aliyuncs.com/v1/models"),
        "alicode-intl" => Some("https://coding-intl.dashscope.aliyuncs.com/v1/models"),
        "alims-intl" => Some("https://dashscope-intl.aliyuncs.com/compatible-mode/v1/models"),
        "volcengine-ark" => Some("https://ark.cn-beijing.volces.com/api/coding/v3/models"),
        "byteplus" => Some("https://ark.ap-southeast.bytepluses.com/api/coding/v3/models"),
        "deepseek" => Some("https://api.deepseek.com/models"),
        "groq" => Some("https://api.groq.com/openai/v1/models"),
        "xai" => Some("https://api.x.ai/v1/models"),
        "mistral" => Some("https://api.mistral.ai/v1/models"),
        "perplexity" | "perplexity-agent" => Some("https://api.perplexity.ai/v1/models"),
        "together" => Some("https://api.together.xyz/v1/models"),
        "fireworks" => Some("https://api.fireworks.ai/inference/v1/models"),
        "cerebras" => Some("https://api.cerebras.ai/v1/models"),
        "cohere" => Some("https://api.cohere.ai/v1/models"),
        "nebius" => Some("https://api.studio.nebius.ai/v1/models"),
        "siliconflow" => Some("https://api.siliconflow.com/v1/models"),
        "hyperbolic" => Some("https://api.hyperbolic.xyz/v1/models"),
        "ollama" => Some("https://ollama.com/api/tags"),
        "nanobanana" => Some("https://api.nanobananaapi.ai/v1/models"),
        "chutes" => Some("https://llm.chutes.ai/v1/models"),
        "nvidia" => Some("https://integrate.api.nvidia.com/v1/models"),
        "synthetic" => Some("https://api.synthetic.new/openai/v1/models"),
        "assemblyai" => Some("https://api.assemblyai.com/v1/models"),
        "vercel-ai-gateway" => Some("https://ai-gateway.vercel.sh/v1/models"),
        "tokenharbor" => Some("https://tokenharbor.ai/v1/models"),
        "dahl" => Some("https://inference.dahl.global/v1/models"),
        "atria" => Some("https://api.atria-asi.ai/v1/models"),
        "agnes" => Some("https://apihub.agnes-ai.com/v1/models"),
        "bai" => Some("https://api.b.ai/v1/models"),
        "blackbox" => Some("https://api.blackbox.ai/v1/models"),
        "alitp-intl" => {
            Some("https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1/models")
        }
        "glm" => Some("https://api.z.ai/api/paas/v4/models"),
        "glm-cn" => Some("https://open.bigmodel.cn/api/coding/paas/v4/models"),
        _ => None,
    }
}

/// Live model chain behind `GET /api/providers/{id}/models`: custom resolvers plus the
/// direct `PROVIDER_MODELS_CONFIG` endpoints. Extracted from the handler so the per-provider
/// catalog scheduler reuses it without an HTTP round-trip.
async fn live_models_for_connection(
    state: &AppState,
    conn: &Connection,
    mut creds: Credentials,
) -> Response {
    let provider = conn.provider.clone();
    // 3. Custom live catalog resolvers
    match provider.as_str() {
        "codex" => {
            let Some(mut tok) = creds.access_token_str().map(str::to_string) else {
                return json_response(401, &json!({ "error": "No valid token found" }), &[]);
            };
            let cli_ver = registry::transport("codex")
                .and_then(|t| t.extra.get("cliVersion"))
                .and_then(Value::as_str)
                .unwrap_or("0.114.0");
            let url =
                format!("https://chatgpt.com/backend-api/codex/models?client_version={cli_ver}");
            let fetch_once = |t: &str, c: &Credentials| {
                let mut hdrs = IndexMap::new();
                hdrs.insert("Content-Type".into(), "application/json".into());
                hdrs.insert("Accept".into(), "application/json".into());
                hdrs.insert("Authorization".into(), format!("Bearer {t}"));
                hdrs.insert("originator".into(), "codex_cli_rs".into());
                let target = apply_relay_url(&url, &mut hdrs, c);
                let clients = state.http.clone();
                let c_clone = c.clone();
                async move {
                    let client = clients.client_for(&target, Some(&c_clone)).ok()?;
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        client
                            .get(&target)
                            .headers(build_reqwest_headers(&hdrs))
                            .send(),
                    )
                    .await
                    .ok()?
                    .ok()
                }
            };
            let mut resp = fetch_once(&tok, &creds).await;
            if resp
                .as_ref()
                .is_some_and(|r| matches!(r.status().as_u16(), 401 | 403))
                && creds.refresh_token.is_some()
            {
                let exec = DefaultExecutor::new("codex");
                if let Some(refreshed) = exec.refresh_credentials(&state.http, &creds).await {
                    if refreshed.has_credential_update() {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn.id, &refreshed)
                                .await;
                        apply_refreshed_to_creds(&mut creds, &refreshed);
                        if let Some(new_tok) = refreshed.access_token.as_ref().map(Secret::expose) {
                            tok = new_tok.to_string();
                            resp = fetch_once(&tok, &creds).await;
                        }
                    }
                }
            }
            if let Some(r) = resp {
                if r.status().is_success() {
                    let data = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    let models = append_codex_review_models(parse_openai_style_models(&data));
                    if !models.is_empty() {
                        return respond_models(&provider, &conn.id, models, None);
                    }
                } else {
                    let st = r.status().as_u16();
                    let err_text = r.text().await.unwrap_or_default();
                    return respond_models(
                        &provider,
                        &conn.id,
                        Vec::new(),
                        Some(format!("Failed to fetch Codex models: {st} {err_text}")),
                    );
                }
            }
            return respond_models(
                &provider,
                &conn.id,
                Vec::new(),
                Some("Failed to fetch Codex models".into()),
            );
        }
        "gemini-cli" => {
            let Some(mut tok) = creds.access_token_str().map(str::to_string) else {
                return json_response(401, &json!({ "error": "No valid token found" }), &[]);
            };
            let project_id = creds
                .project_id
                .clone()
                .or_else(|| creds.psd_str("projectId").map(str::to_string));
            let body = match &project_id {
                Some(p) if !p.is_empty() => json!({ "project": p }),
                _ => json!({}),
            };
            let fetch_once = |t: &str, c: &Credentials| {
                let mut hdrs = IndexMap::new();
                hdrs.insert("Content-Type".into(), "application/json".into());
                hdrs.insert("Authorization".into(), format!("Bearer {t}"));
                hdrs.insert(
                    "User-Agent".into(),
                    "google-api-nodejs-client/9.15.1".into(),
                );
                hdrs.insert(
                    "X-Goog-Api-Client".into(),
                    "google-cloud-sdk vscode_cloudshelleditor/0.1".into(),
                );
                let target = apply_relay_url(GEMINI_CLI_MODELS_URL, &mut hdrs, c);
                let clients = state.http.clone();
                let c_clone = c.clone();
                let body_clone = body.clone();
                async move {
                    let client = clients.client_for(&target, Some(&c_clone)).ok()?;
                    tokio::time::timeout(
                        Duration::from_secs(12),
                        client
                            .post(&target)
                            .headers(build_reqwest_headers(&hdrs))
                            .json(&body_clone)
                            .send(),
                    )
                    .await
                    .ok()?
                    .ok()
                }
            };
            let mut resp = fetch_once(&tok, &creds).await;
            if resp
                .as_ref()
                .is_some_and(|r| matches!(r.status().as_u16(), 401 | 403))
                && creds.refresh_token.is_some()
            {
                let exec = DefaultExecutor::new("gemini-cli");
                if let Some(refreshed) = exec.refresh_credentials(&state.http, &creds).await {
                    if refreshed.has_credential_update() {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn.id, &refreshed)
                                .await;
                        apply_refreshed_to_creds(&mut creds, &refreshed);
                        if let Some(new_tok) = refreshed.access_token.as_ref().map(Secret::expose) {
                            tok = new_tok.to_string();
                            resp = fetch_once(&tok, &creds).await;
                        }
                    }
                }
            }
            if let Some(r) = resp {
                if r.status().is_success() {
                    let data = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    let models = parse_gemini_cli_models(&data);
                    if !models.is_empty() {
                        return respond_models(&provider, &conn.id, models, None);
                    }
                } else {
                    let st = r.status().as_u16();
                    let err_text = r.text().await.unwrap_or_default();
                    return respond_models(
                        &provider,
                        &conn.id,
                        Vec::new(),
                        Some(format!(
                            "Failed to fetch Gemini CLI models: {st} {err_text}"
                        )),
                    );
                }
            }
            return respond_models(
                &provider,
                &conn.id,
                Vec::new(),
                Some("Failed to fetch Gemini CLI models".into()),
            );
        }
        "github" => {
            if let Some(models) = resolve_copilot_models(state, &conn.id, &mut creds, true).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models(&provider),
                Some(
                    "GitHub Copilot returned no live models; falling back to static catalog."
                        .into(),
                ),
            );
        }
        "commandcode" => {
            if let Some(models) = resolve_commandcode_models(&state.http, &creds).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("commandcode"),
                Some("CommandCode returned no live models; falling back to static catalog.".into()),
            );
        }
        "minimax" => {
            if let Some(models) = resolve_minimax_models(&state.http, &creds).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("minimax"),
                Some("MiniMax returned no live models; falling back to static catalog.".into()),
            );
        }
        "kimchi" => {
            if let Some(models) = resolve_kimchi_models(&state.http, &creds, true).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("kimchi"),
                Some("Kimchi returned no live models; falling back to static catalog.".into()),
            );
        }
        "cursor" => {
            if let Some(models) = resolve_cursor_models(&state.http, &creds, true).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("cursor"),
                Some("Cursor returned no live models; falling back to static catalog.".into()),
            );
        }
        "zed" => match resolve_zed_models(&state.http, &creds, true).await {
            Ok(Some(catalog)) => {
                let mut models: Vec<Value> = catalog
                    .raw_by_id
                    .values()
                    .filter_map(map_zed_raw_model)
                    .collect();
                models.sort_by(|a, b| {
                    a.get("id")
                        .and_then(Value::as_str)
                        .cmp(&b.get("id").and_then(Value::as_str))
                });
                if !models.is_empty() {
                    return respond_models(&provider, &conn.id, models, None);
                }
                return respond_models(
                    &provider,
                    &conn.id,
                    Vec::new(),
                    Some("Zed returned no live models.".into()),
                );
            }
            Ok(None) => {
                return respond_models(
                    &provider,
                    &conn.id,
                    Vec::new(),
                    Some("Zed returned no live models.".into()),
                );
            }
            Err(err) => {
                return respond_models(
                    &provider,
                    &conn.id,
                    Vec::new(),
                    Some(format!("Failed to fetch Zed models: {err}")),
                );
            }
        },
        "cline" => {
            if let Some(models) = resolve_cline_models(&state.http, &creds).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("cline"),
                Some("Cline returned no live models; falling back to static catalog.".into()),
            );
        }
        "clinepass" => {
            if let Some(models) = resolve_clinepass_models(&state.http, &creds).await {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("clinepass"),
                Some("ClinePass returned no live models; falling back to static catalog.".into()),
            );
        }
        "kiro" => {
            if let Some(models) = resolve_kiro_models(state, &conn.id, &mut creds, false).await {
                if !models.is_empty() {
                    return respond_models(&provider, &conn.id, models, None);
                }
            }
            return respond_models(
                &provider,
                &conn.id,
                Vec::new(),
                Some("Kiro returned no models; falling back to static catalog.".into()),
            );
        }
        "qoder" | "qoder-cn" => {
            // The `{provider}/{id}` prefix is applied by `respond_models`.
            if let Some(models) = resolve_qoder_models(&state.http, &provider, &creds, true).await {
                if !models.is_empty() {
                    return respond_models(&provider, &conn.id, models, None);
                }
            }
            return respond_models(
                &provider,
                &conn.id,
                Vec::new(),
                Some("Qoder returned no models; falling back to static catalog.".into()),
            );
        }
        "codebuddy-cn" | "codebuddy-intl" => {
            if let Some(models) =
                resolve_codebuddy_models(state, &conn.id, &provider, &mut creds).await
            {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                Vec::new(),
                Some("CodeBuddy returned no models; falling back to static catalog.".into()),
            );
        }
        "grok-cli" => {
            let (models, warning) = resolve_grok_cli_models(state, &conn.id, &mut creds).await;
            if !models.is_empty() {
                return respond_models(&provider, &conn.id, models, None);
            }
            return respond_models(
                &provider,
                &conn.id,
                static_provider_models("grok-cli"),
                Some(warning.unwrap_or_else(|| {
                    "Grok CLI returned no live models; using static catalog.".into()
                })),
            );
        }
        "ollama-local" => {
            let url = format!(
                "{}/api/tags",
                resolve_ollama_local_host(&creds.provider_specific_data)
            );
            let Ok(client) = state.http.client_for(&url, Some(&creds)) else {
                return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]);
            };
            let resp = match tokio::time::timeout(
                Duration::from_secs(12),
                client
                    .get(&url)
                    .header("Content-Type", "application/json")
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                _ => return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]),
            };
            if !resp.status().is_success() {
                let st = resp.status().as_u16();
                return json_response(
                    st,
                    &json!({ "error": format!("Failed to fetch models: {st}") }),
                    &[],
                );
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            return respond_models(&provider, &conn.id, parse_openai_style_models(&data), None);
        }
        _ => {}
    }

    // 4. Direct configured providers (`PROVIDER_MODELS_CONFIG`)
    let Some(base_url) = direct_provider_models_url(&provider, &creds) else {
        // Fallback to static registry models when provider has no live endpoint
        let static_list = static_provider_models(&provider);
        if !static_list.is_empty() {
            return respond_models(&provider, &conn.id, static_list, None);
        }
        return json_response(
            400,
            &json!({ "error": format!("Provider {provider} does not support models listing") }),
            &[],
        );
    };

    let token = creds
        .psd_str("copilotToken")
        .or_else(|| creds.copilot_token.as_ref().map(Secret::expose))
        .or_else(|| creds.access_token_str())
        .or_else(|| creds.api_key_str());
    // `modelsFetcher` catalogs are public: no credential needed to list them.
    let public = PUBLIC_MODELS_PROVIDERS.contains(&provider.as_str());
    let token = match token {
        Some(t) => t,
        None if public => "",
        None => return json_response(401, &json!({ "error": "No valid token found" }), &[]),
    };

    let url = if provider == "gemini" && !token.is_empty() {
        format!("{base_url}?key={token}")
    } else {
        base_url.clone()
    };

    let mut hdrs = IndexMap::new();
    hdrs.insert("Content-Type".into(), "application/json".into());
    match provider.as_str() {
        "muse" => {
            hdrs.insert("x-api-version".into(), "1.0.0".into());
            hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        }
        "claude" => {
            hdrs.insert("Anthropic-Version".into(), "2023-06-01".into());
            hdrs.insert("Anthropic-Beta".into(), "oauth-2025-04-20".into());
            hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        }
        "anthropic" => {
            hdrs.insert("Anthropic-Version".into(), "2023-06-01".into());
            hdrs.insert("x-api-key".into(), token.to_string());
        }
        "antigravity" => {
            hdrs.insert("User-Agent".into(), ANTIGRAVITY_IDE_USER_AGENT.into());
            hdrs.insert("X-Client-Name".into(), "antigravity".into());
            hdrs.insert("X-Client-Version".into(), ANTIGRAVITY_IDE_VERSION.into());
            hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        }
        // Kimi's coding endpoint takes the raw key; the platform key uses OAuth headers.
        "kimi" if !crate::executor::providers::is_kimi_platform_api_key(&creds) => {
            hdrs.insert("x-api-key".into(), token.to_string());
        }
        "gemini" => {}
        "minimax-code" | "minimax-code-global" | "opencode-go" | "opencode-zen" | "kilocode" => {}
        _ => {
            hdrs.insert("Authorization".into(), format!("Bearer {token}"));
        }
    }

    finish_direct_models(state, &provider, &conn.id, &url, &creds, &hdrs).await
}

/// Credential-free catalogs (`modelsFetcher` entries have `public: true`).
const PUBLIC_MODELS_PROVIDERS: &[&str] = &[
    "minimax-code",
    "minimax-code-global",
    "opencode-go",
    "opencode-zen",
    "kilocode",
];

/// Fetch a direct models endpoint and shape the list per provider.
async fn finish_direct_models(
    state: &AppState,
    provider: &str,
    conn_id: &str,
    url: &str,
    creds: &Credentials,
    hdrs: &IndexMap<String, String>,
) -> Response {
    let mut hdrs = hdrs.clone();
    let target = apply_relay_url(url, &mut hdrs, creds);
    let Ok(client) = state.http.client_for(&target, Some(creds)) else {
        return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]);
    };
    let req = if provider == "antigravity" {
        client
            .post(&target)
            .headers(build_reqwest_headers(&hdrs))
            .json(&json!({}))
    } else {
        client.get(&target).headers(build_reqwest_headers(&hdrs))
    };

    let resp = match tokio::time::timeout(Duration::from_secs(12), req.send()).await {
        Ok(Ok(r)) => r,
        _ => return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        return json_response(
            st,
            &json!({ "error": format!("Failed to fetch models: {st}") }),
            &[],
        );
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let models = match provider {
        "claude" => data
            .get("data")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let mid = m.get("id").and_then(Value::as_str)?;
                        let name = m.get("display_name").and_then(Value::as_str).unwrap_or(mid);
                        Some(json!({ "id": mid, "name": name }))
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "antigravity" => data
            .get("models")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter(|(mid, info)| {
                        info.get("isInternal").and_then(Value::as_bool) != Some(true)
                            && !mid.contains("-disabled")
                            && !mid.starts_with("tab_")
                    })
                    .map(|(mid, info)| {
                        let mut o = Map::new();
                        o.insert("id".into(), json!(mid));
                        o.insert(
                            "name".into(),
                            json!(info
                                .get("displayName")
                                .and_then(Value::as_str)
                                .unwrap_or(mid)),
                        );
                        if let Some(v) = info.get("maxTokens").filter(|v| !v.is_null()) {
                            o.insert("contextLength".into(), v.clone());
                        }
                        if let Some(v) = info.get("maxOutputTokens").filter(|v| !v.is_null()) {
                            o.insert("maxOutputTokens".into(), v.clone());
                        }
                        o.insert(
                            "isVL".into(),
                            json!(
                                info.get("supportsImages").and_then(Value::as_bool) == Some(true)
                            ),
                        );
                        o.insert(
                            "isReasoning".into(),
                            json!(
                                info.get("supportsThinking").and_then(Value::as_bool) == Some(true)
                            ),
                        );
                        Value::Object(o)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        "nous" => normalize_routed_nous_models(&data),
        "gemini" => data
            .get("models")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        // `minimax-code` keeps only agent-grade rows (`FILTERS["minimax-code"]`).
        "minimax-code" | "minimax-code-global" => {
            filter_suggested_models("minimax-code", &parse_openai_style_models(&data))
                .unwrap_or_default()
        }
        _ => parse_openai_style_models(&data),
    };

    respond_models(provider, conn_id, models, None)
}

/// `discoverConnectionModels(conn)`: `(models, warning)`, or `None` on error.
pub(crate) async fn discover_live_models(
    state: &AppState,
    conn: &Connection,
    creds: Credentials,
) -> Option<(Vec<Value>, Option<String>)> {
    let resp = live_models_for_connection(state, conn, creds).await;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .ok()?;
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    let models = body
        .get("models")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let warning = body
        .get("warning")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((models, warning))
}

/// `GET/POST /api/providers/{id}/models` served from the saved per-provider catalog
/// (reference `getProviderCatalog`): 6h cache, refreshed on demand when `force`.
pub(crate) async fn catalog_models_response(
    state: &AppState,
    provider: &str,
    conn_id: &str,
    force: bool,
) -> Response {
    let Some(entry) = crate::catalog_providers::get_provider_catalog(state, provider, force).await
    else {
        return respond_models(provider, conn_id, Vec::new(), None);
    };
    // `routable` ids the provider accepts but did not list are still selectable.
    let had_models = !entry.models.is_empty();
    let mut models = entry.models;
    if let Some(routable) = &entry.routable {
        let visible: std::collections::HashSet<String> = models
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
            .collect();
        for id in routable {
            if !visible.contains(id) {
                models.push(json!({ "id": id }));
            }
        }
    }
    let warning =
        (!had_models).then(|| "Could not sync models. Showing the last saved list.".to_string());
    respond_models(provider, conn_id, models, warning)
}

/// `{provider, connectionId, models, warning?}` with capabilities filled in.
/// `nous`/`qoder`/`qoder-cn` list ids the router routes with a provider prefix.
fn respond_models(
    provider: &str,
    conn_id: &str,
    models: Vec<Value>,
    warning: Option<String>,
) -> Response {
    let prefix = matches!(provider, "nous" | "qoder" | "qoder-cn");
    let enriched = with_model_capabilities(provider, models)
        .into_iter()
        .map(|mut model| {
            if prefix {
                let id = model.get("id").and_then(Value::as_str).map(str::to_string);
                if let (Some(obj), Some(id)) = (model.as_object_mut(), id) {
                    obj.insert("id".into(), json!(format!("{provider}/{id}")));
                }
            }
            model
        })
        .collect();
    let mut body = Map::new();
    body.insert("provider".into(), json!(provider));
    body.insert("connectionId".into(), json!(conn_id));
    body.insert("models".into(), Value::Array(enriched));
    if let Some(w) = warning.filter(|s| !s.is_empty()) {
        body.insert("warning".into(), json!(w));
    }
    json_response(200, &Value::Object(body), &[])
}

/// `GET /api/providers/{id}/models` — live upstream model listing with all 15+ custom
/// resolvers and reference capability schema (`src/app/api/providers/[id]/models/route.js`).
pub async fn provider_models_live(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    list_models(state, id, false).await
}

/// `POST /api/providers/{id}/models` — `forceRefresh` variant (bypasses the 6h cache).
pub async fn provider_models_refresh(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    list_models(state, id, true).await
}

async fn list_models(state: AppState, id: String, force: bool) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    // Inactive accounts have no catalog, and only live-catalog providers can re-sync on demand.
    if !conn.is_active || (force && !crate::catalog_providers::supports_live_catalog(&conn)) {
        return json_response(
            400,
            &json!({ "error": "No active catalog for this account" }),
            &[],
        );
    }
    let mut creds = Credentials::from_connection(&conn);
    hydrate_creds_proxy(&state.db, &mut creds, false).await;
    let provider = conn.provider.clone();

    // 1. OpenAI-compatible custom node
    if registry::is_openai_compatible(&provider) {
        let Some(base) = creds
            .psd_str("baseUrl")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                400,
                &json!({ "error": "No base URL configured for OpenAI compatible provider" }),
                &[],
            );
        };
        let url = format!("{}/models", base.trim_end_matches('/'));
        let mut hdrs = IndexMap::new();
        hdrs.insert("Content-Type".into(), "application/json".into());
        if let Some(key) = creds.api_key_str().or_else(|| creds.access_token_str()) {
            hdrs.insert("Authorization".into(), format!("Bearer {key}"));
        }
        let target = apply_relay_url(&url, &mut hdrs, &creds);
        let Ok(client) = state.http.client_for(&target, Some(&creds)) else {
            return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]);
        };
        let resp = match tokio::time::timeout(
            Duration::from_secs(12),
            client
                .get(&target)
                .headers(build_reqwest_headers(&hdrs))
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            _ => return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]),
        };
        if !resp.status().is_success() {
            let st = resp.status().as_u16();
            return json_response(
                st,
                &json!({ "error": format!("Failed to fetch models: {st}") }),
                &[],
            );
        }
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        return respond_models(&provider, &conn.id, parse_openai_style_models(&data), None);
    }

    // 2. Anthropic-compatible custom node
    if registry::is_anthropic_compatible(&provider) {
        let Some(base_raw) = creds
            .psd_str("baseUrl")
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return json_response(
                400,
                &json!({ "error": "No base URL configured for Anthropic compatible provider" }),
                &[],
            );
        };
        let base = base_raw
            .trim_end_matches('/')
            .strip_suffix("/messages")
            .unwrap_or(base_raw.trim_end_matches('/'));
        let url = format!("{base}/models");
        let mut hdrs = IndexMap::new();
        hdrs.insert("Content-Type".into(), "application/json".into());
        hdrs.insert("anthropic-version".into(), "2023-06-01".into());
        if let Some(key) = creds.api_key_str().or_else(|| creds.access_token_str()) {
            hdrs.insert("x-api-key".into(), key.to_string());
            hdrs.insert("Authorization".into(), format!("Bearer {key}"));
        }
        let target = apply_relay_url(&url, &mut hdrs, &creds);
        let Ok(client) = state.http.client_for(&target, Some(&creds)) else {
            return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]);
        };
        let resp = match tokio::time::timeout(
            Duration::from_secs(12),
            client
                .get(&target)
                .headers(build_reqwest_headers(&hdrs))
                .send(),
        )
        .await
        {
            Ok(Ok(r)) => r,
            _ => return json_response(500, &json!({ "error": "Failed to fetch models" }), &[]),
        };
        if !resp.status().is_success() {
            let st = resp.status().as_u16();
            return json_response(
                st,
                &json!({ "error": format!("Failed to fetch models: {st}") }),
                &[],
            );
        }
        let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        return respond_models(&provider, &conn.id, parse_openai_style_models(&data), None);
    }

    // 3. Per-provider live catalog, served from the 6h cache
    //    (reference `modelCatalog/sync.js` `getProviderCatalog`).
    if crate::catalog_providers::supports_live_catalog(&conn) {
        return catalog_models_response(&state, &provider, &conn.id, force).await;
    }

    live_models_for_connection(&state, &conn, creds).await
}

/// `POST /api/providers/{id}/test-models` — sequential warmup + parallel multi-model ping,
/// dispatching every model by its declared `kind` (`llm`, `embedding`, `image`, `stt`, `systemone`)
/// (reference: `src/app/api/providers/[id]/test-models/route.js`).
pub async fn test_provider_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let conn = match state.db.get_provider_connection_by_id(&id).await {
        Ok(Some(c)) => c,
        Ok(None) => return json_response(404, &json!({ "error": "Connection not found" }), &[]),
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let provider_id = conn.provider.clone();
    let alias = registry::provider_alias(&provider_id);

    let mut targets: Vec<(String, String, String)> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| {
                    if let Some(mid) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        let meta = registry::models::find_model(&alias, mid);
                        let name = meta
                            .and_then(|m| m.name.clone())
                            .unwrap_or_else(|| mid.to_string());
                        let kind = meta
                            .map(|m| m.kind_or_default().to_string())
                            .unwrap_or_else(|| "llm".to_string());
                        Some((mid.to_string(), name, kind))
                    } else if let Some(obj) = v.as_object() {
                        let mid = obj
                            .get("id")
                            .or_else(|| obj.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())?;
                        let meta = registry::models::find_model(&alias, mid);
                        let name = obj
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| meta.and_then(|m| m.name.clone()))
                            .unwrap_or_else(|| mid.to_string());
                        let kind = obj
                            .get("kind")
                            .or_else(|| obj.get("type"))
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .or_else(|| meta.map(|m| m.kind_or_default().to_string()))
                            .unwrap_or_else(|| "llm".to_string());
                        Some((mid.to_string(), name, kind))
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    if targets.is_empty() {
        targets = registry::models::models_for_provider(&alias)
            .iter()
            .map(|m| {
                (
                    m.id.clone(),
                    m.name.clone().unwrap_or_else(|| m.id.clone()),
                    m.kind_or_default().to_string(),
                )
            })
            .collect();
    }

    // Compatible providers with empty static list: fetch live models (`test-models/route.js:29-38`).
    let is_compatible = registry::is_openai_compatible(&provider_id)
        || registry::is_anthropic_compatible(&provider_id);
    if is_compatible && targets.is_empty() {
        let live_resp = provider_models_live(State(state.clone()), Path(id.clone())).await;
        if live_resp.status().is_success() {
            if let Ok(collected) = http_body_util::BodyExt::collect(live_resp.into_body()).await {
                if let Ok(v) = serde_json::from_slice::<Value>(&collected.to_bytes()) {
                    if let Some(arr) = v.get("models").and_then(Value::as_array) {
                        for m in arr {
                            if let Some(mid) = m
                                .get("id")
                                .or_else(|| m.get("name"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                let name = m
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or(mid)
                                    .to_string();
                                let kind = m
                                    .get("kind")
                                    .or_else(|| m.get("type"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("llm")
                                    .to_string();
                                targets.push((mid.to_string(), name, kind));
                            }
                        }
                    }
                }
            }
        }
    }

    if targets.is_empty() {
        return json_response(
            400,
            &json!({ "error": "No models configured for this provider" }),
            &[],
        );
    }

    let ping_one = |st: AppState,
                    alias_str: String,
                    model_id: String,
                    model_name: String,
                    kind: String| async move {
        let full_model = format!("{alias_str}/{model_id}");
        let res = ping_model_by_kind(&st, &full_model, &kind).await;
        let mut obj = Map::new();
        obj.insert("modelId".into(), json!(model_id));
        obj.insert("name".into(), json!(model_name));
        obj.insert("ok".into(), json!(res.ok));
        obj.insert("latencyMs".into(), json!(res.latency_ms));
        obj.insert(
            "error".into(),
            res.error.map(|e| json!(e)).unwrap_or(Value::Null),
        );
        obj.insert("status".into(), json!(res.status));
        if let Some(note) = res.note {
            obj.insert("note".into(), json!(note));
        }
        Value::Object(obj)
    };

    let mut results = Vec::with_capacity(targets.len());
    let mut iter = targets.into_iter();
    // First model runs sequentially as warmup (triggers OAuth token refresh before parallel fan-out)
    if let Some((first_id, first_name, first_kind)) = iter.next() {
        results.push(
            ping_one(
                state.clone(),
                alias.clone(),
                first_id,
                first_name,
                first_kind,
            )
            .await,
        );
    }
    // Remaining models execute concurrently
    let futs: Vec<_> = iter
        .map(|(mid, mname, mkind)| ping_one(state.clone(), alias.clone(), mid, mname, mkind))
        .collect();
    results.extend(join_all(futs).await);

    json_response(
        200,
        &json!({
            "provider": provider_id,
            "connectionId": conn.id,
            "results": results,
        }),
        &[],
    )
}

const CLIENT_SAFE_FIELDS: &[&str] = &[
    "id",
    "provider",
    "authType",
    "name",
    "email",
    "displayName",
    "priority",
    "globalPriority",
    "isActive",
    "defaultModel",
    "testStatus",
    "lastError",
    "lastErrorAt",
    "errorCode",
    "expiresAt",
    "lastUsedAt",
    "consecutiveUseCount",
    "createdAt",
    "updatedAt",
];

const CLIENT_SAFE_PSD_FIELDS: &[&str] = &[
    "baseUrl",
    "azureEndpoint",
    "deployment",
    "apiVersion",
    "accountId",
    "region",
    "projectId",
    "resourceUrl",
    "proxyPoolId",
    "connectionProxyEnabled",
    "connectionProxyUrl",
    "connectionNoProxy",
    "githubLogin",
    "githubName",
    "githubEmail",
    "githubUserId",
    "username",
    "firstName",
    "lastName",
    "authMethod",
    "authKind",
    "profileArn",
];

fn mask_client_name(name: &str) -> String {
    if name.chars().count() <= 16 {
        return name.to_string();
    }
    let mut run = 0usize;
    let mut has_long_token = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            run += 1;
            if run >= 32 {
                has_long_token = true;
                break;
            }
        } else {
            run = 0;
        }
    }
    if has_long_token {
        let prefix: String = name.chars().take(8).collect();
        format!("{prefix}***")
    } else {
        name.to_string()
    }
}

fn sanitize_client_connection(conn: &Connection) -> Value {
    let raw = conn.to_value();
    let mut safe = Map::new();
    if let Some(obj) = raw.as_object() {
        for &f in CLIENT_SAFE_FIELDS {
            if let Some(v) = obj.get(f) {
                safe.insert(f.to_string(), v.clone());
            }
        }
        if let Some(name_str) = safe.get("name").and_then(Value::as_str).map(str::to_string) {
            safe.insert("name".into(), json!(mask_client_name(&name_str)));
        }
        if let Some(psd_obj) = obj.get("providerSpecificData").and_then(Value::as_object) {
            let mut psd = Map::new();
            for &f in CLIENT_SAFE_PSD_FIELDS {
                if let Some(v) = psd_obj.get(f) {
                    psd.insert(f.to_string(), v.clone());
                }
            }
            safe.insert("providerSpecificData".into(), Value::Object(psd));
        }
    }
    Value::Object(safe)
}

fn usage_supported_provider_order() -> Vec<String> {
    registry::registry()
        .entries
        .iter()
        .filter(|e| {
            e.extra
                .get("features")
                .and_then(|f| f.get("usage"))
                .and_then(Value::as_bool)
                == Some(true)
        })
        .map(|e| e.id.clone())
        .collect()
}

fn is_usage_eligible_connection(conn: &Connection) -> bool {
    let Some(entry) = registry::entry(&conn.provider) else {
        return false;
    };
    let features = entry.extra.get("features");
    let usage_supported = features
        .and_then(|f| f.get("usage"))
        .and_then(Value::as_bool)
        == Some(true);
    if !usage_supported {
        return false;
    }
    let usage_apikey = features
        .and_then(|f| f.get("usageApikey"))
        .and_then(Value::as_bool)
        == Some(true);
    let is_lease = matches!(
        conn.provider.as_str(),
        "minimax-code" | "minimax-code-global"
    ) && conn
        .provider_specific_data()
        .get("leaseMode")
        .and_then(Value::as_bool)
        == Some(true);
    conn.auth_type == "oauth" || is_lease || usage_apikey
}

#[derive(Deserialize)]
pub struct ClientProvidersQuery {
    pub page: Option<String>,
    #[serde(rename = "pageSize")]
    pub page_size: Option<String>,
    pub provider: Option<String>,
    #[serde(rename = "accountStatus")]
    pub account_status: Option<String>,
    pub sort: Option<String>,
}

/// Decoded Codex JWT `id_token` claims (`extractCodexAccountInfo` in `src/lib/oauth/providerHelpers.js:76-85`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CodexAccountInfo {
    pub email: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_plan_type: Option<String>,
}

/// Decode a JWT payload's Codex email / ChatGPT account claims without signature verification.
pub fn extract_codex_account_info(id_token: &str) -> CodexAccountInfo {
    let mut parts = id_token.split('.');
    let (_header, Some(payload_b64), Some(_sig), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return CodexAccountInfo::default();
    };
    let trimmed = payload_b64.trim_end_matches('=');
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed) else {
        return CodexAccountInfo::default();
    };
    let Ok(payload) = serde_json::from_slice::<Value>(&bytes) else {
        return CodexAccountInfo::default();
    };
    let chatgpt = payload.get("https://api.openai.com/auth");
    let non_empty = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    CodexAccountInfo {
        email: non_empty(payload.get("email")),
        chatgpt_account_id: non_empty(chatgpt.and_then(|c| c.get("chatgpt_account_id")))
            .or_else(|| non_empty(payload.get("account_id"))),
        chatgpt_plan_type: non_empty(chatgpt.and_then(|c| c.get("chatgpt_plan_type")))
            .or_else(|| non_empty(payload.get("plan_type"))),
    }
}

/// Backfill `email` + ChatGPT account info for existing Codex OAuth connections missing them
/// (`backfillCodexEmails` in `src/lib/oauth/providers/index.js:251-283`).
pub async fn backfill_codex_emails(state: &AppState) {
    if CODEX_BACKFILL_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Err(err) = backfill_codex_emails_inner(state).await {
        CODEX_BACKFILL_DONE.store(false, Ordering::Release);
        tracing::warn!(error = %err, "backfillCodexEmails failed");
    }
}

async fn backfill_codex_emails_inner(state: &AppState) -> Result<(), crate::db::DbError> {
    let connections = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some("codex".to_string()),
            is_active: None,
        })
        .await?;
    for conn in connections {
        if conn.provider != "codex" || conn.auth_type != "oauth" {
            continue;
        }
        let Some(id_token) = conn.str_field("idToken") else {
            continue;
        };
        let has_email = conn.email.as_deref().is_some_and(|s| !s.trim().is_empty());
        let existing_psd = conn.provider_specific_data();
        let has_account_info = existing_psd
            .get("chatgptAccountId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if has_email && has_account_info {
            continue;
        }
        let info = extract_codex_account_info(id_token);
        if info.email.is_none() && info.chatgpt_account_id.is_none() {
            continue;
        }
        let mut patch = Map::new();
        if !has_email {
            if let Some(email) = info.email {
                patch.insert("email".into(), json!(email));
            }
        }
        if info.chatgpt_account_id.is_some() || info.chatgpt_plan_type.is_some() {
            let mut psd = existing_psd;
            if let Some(acct) = info.chatgpt_account_id {
                psd.insert("chatgptAccountId".into(), json!(acct));
            }
            if let Some(plan) = info.chatgpt_plan_type {
                psd.insert("chatgptPlanType".into(), json!(plan));
            }
            patch.insert("providerSpecificData".into(), Value::Object(psd));
        }
        if !patch.is_empty() {
            let _ = state.db.update_provider_connection(&conn.id, patch).await?;
        }
    }
    Ok(())
}

/// `GET /api/providers/client` — matches `src/app/api/providers/client/route.js`.
pub async fn list_client_providers(
    State(state): State<AppState>,
    Query(q): Query<ClientProvidersQuery>,
) -> Response {
    backfill_codex_emails(&state).await;
    let provider_filter = q
        .provider
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    let account_status = q
        .account_status
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("all");
    let sort = q
        .sort
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("priority");
    let parse_pos = |s: Option<&str>, fallback: usize| -> usize {
        s.and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(fallback)
    };
    let page = parse_pos(q.page.as_deref(), 1);
    let page_size = parse_pos(q.page_size.as_deref(), 20).min(500);

    let all_connections = match state
        .db
        .get_provider_connections(ConnectionFilter::default())
        .await
    {
        Ok(c) => c,
        Err(_) => {
            return json_response(500, &json!({ "error": "Failed to fetch providers" }), &[]);
        }
    };

    let eligible: Vec<Connection> = all_connections
        .into_iter()
        .filter(is_usage_eligible_connection)
        .collect();
    let provider_options: Vec<String> = eligible
        .iter()
        .map(|c| c.provider.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let provider_filtered: Vec<Connection> = eligible
        .iter()
        .filter(|c| provider_filter == "all" || c.provider == provider_filter)
        .cloned()
        .collect();
    let provider_filtered_len = provider_filtered.len();

    let mut account_filtered: Vec<Connection> = provider_filtered
        .into_iter()
        .filter(|c| match account_status {
            "active" => c.is_active,
            "inactive" => !c.is_active,
            _ => true,
        })
        .collect();

    if sort == "provider" {
        let order = usage_supported_provider_order();
        let idx = |p: &str| order.iter().position(|x| x == p).unwrap_or(usize::MAX);
        account_filtered.sort_by(|a, b| {
            idx(&a.provider)
                .cmp(&idx(&b.provider))
                .then_with(|| a.provider.cmp(&b.provider))
        });
    } else {
        account_filtered.sort_by(|a, b| {
            let pa = a
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            let pb = b
                .get("priority")
                .and_then(Value::as_i64)
                .unwrap_or(i64::MAX);
            pa.cmp(&pb).then_with(|| a.provider.cmp(&b.provider))
        });
    }

    let total = account_filtered.len();
    let total_pages = (total.div_ceil(page_size)).max(1);
    let current_page = page.min(total_pages);
    let offset = (current_page - 1) * page_size;
    let page_connections: Vec<Value> = account_filtered
        .iter()
        .skip(offset)
        .take(page_size)
        .map(sanitize_client_connection)
        .collect();

    json_response(
        200,
        &json!({
            "connections": page_connections,
            "providerOptions": provider_options,
            "pagination": {
                "page": current_page,
                "pageSize": page_size,
                "total": total,
                "totalPages": total_pages,
            },
            "totals": {
                "eligibleConnections": eligible.len(),
                "providerFilteredConnections": provider_filtered_len,
            },
        }),
        &[],
    )
}

/// `GET /api/providers/kilo/free-models` — matches `src/app/api/providers/kilo/free-models/route.js`.
pub async fn kilo_free_models(State(state): State<AppState>) -> Response {
    let stale_cache: Option<Vec<Value>> = KILO_FREE_CACHE.lock().ok().and_then(|guard| {
        guard.as_ref().map(|(at, models)| {
            if at.elapsed() < Duration::from_secs(3600) {
                // Handled below
                models.clone()
            } else {
                models.clone()
            }
        })
    });
    if let Ok(guard) = KILO_FREE_CACHE.lock() {
        if let Some((at, models)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(3600) {
                return json_response(200, &json!({ "models": models, "cached": true }), &[]);
            }
        }
    }

    let url = "https://api.kilo.ai/api/gateway/models";
    let fetch_res: Result<Vec<Value>, String> = async {
        let client = state.http.client_for(url, None)?;
        let resp = tokio::time::timeout(
            Duration::from_secs(10),
            client.get(url).header("Accept", "application/json").send(),
        )
        .await
        .map_err(|_| "Request timed out".to_string())?
        .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("Kilo API returned {}", resp.status().as_u16()));
        }
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        let all = v
            .get("data")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let free: Vec<Value> = all
            .into_iter()
            .filter(|m| m.get("isFree") == Some(&Value::Bool(true)))
            .map(|m| {
                json!({
                    "id": m.get("id").cloned().unwrap_or(Value::Null),
                    "name": m.get("name").cloned().unwrap_or(Value::Null),
                    "isFree": true,
                    "context_length": m.get("context_length").and_then(Value::as_i64).unwrap_or(0),
                })
            })
            .collect();
        Ok(free)
    }
    .await;

    match fetch_res {
        Ok(free_models) => {
            if let Ok(mut guard) = KILO_FREE_CACHE.lock() {
                *guard = Some((Instant::now(), free_models.clone()));
            }
            json_response(200, &json!({ "models": free_models, "cached": false }), &[])
        }
        Err(err) => {
            if let Some(cached) = stale_cache {
                return json_response(
                    200,
                    &json!({ "models": cached, "cached": true, "warning": err }),
                    &[],
                );
            }
            json_response(
                502,
                &json!({ "models": [], "error": format!("Failed to fetch Kilo models: {err}") }),
                &[],
            )
        }
    }
}

fn filter_suggested_models(filter_type: &str, raw: &[Value]) -> Option<Vec<Value>> {
    match filter_type {
        "openrouter-free" => {
            let mut items: Vec<(i64, Value)> = raw
                .iter()
                .filter_map(|m| {
                    let prompt = m.pointer("/pricing/prompt").and_then(Value::as_str);
                    let comp = m.pointer("/pricing/completion").and_then(Value::as_str);
                    let ctx = m.get("context_length").and_then(Value::as_i64).unwrap_or(0);
                    if prompt == Some("0") && comp == Some("0") && ctx >= 200_000 {
                        Some((
                            ctx,
                            json!({
                                "id": m.get("id").cloned().unwrap_or(Value::Null),
                                "name": m.get("name").cloned().unwrap_or(Value::Null),
                                "contextLength": ctx,
                            }),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            items.sort_by_key(|i| std::cmp::Reverse(i.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "opencode-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    if id == "deepseek-v4-flash-free" {
                        return None;
                    }
                    if id.ends_with("-free") || id == "big-pickle" {
                        Some(json!({ "id": id, "name": id }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        "opencode-go" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    Some(json!({ "id": id, "name": id }))
                })
                .collect();
            Some(out)
        }
        "mimo-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = m.get("name").and_then(Value::as_str).unwrap_or(id);
                    if id.starts_with("mimo") || name.to_ascii_lowercase().contains("mimo") {
                        Some(json!({ "id": id, "name": name }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        "minimax-code" => {
            let env = raw.first()?;
            let providers = env.get("providers").and_then(Value::as_array)?;
            let mm = providers
                .iter()
                .find(|p| p.get("providerId").and_then(Value::as_str) == Some("minimax"))?;
            let ms = mm.pointer("/config/models").and_then(Value::as_object)?;
            let mut items: Vec<(i64, Value)> = ms
                .iter()
                .filter(|(id, m)| !id.trim().is_empty() && m.is_object())
                .map(|(id, m)| {
                    let ctx = m.pointer("/limit/context").and_then(Value::as_i64);
                    let mut o = Map::new();
                    o.insert("id".into(), json!(id));
                    o.insert(
                        "name".into(),
                        json!(m.get("name").and_then(Value::as_str).unwrap_or(id)),
                    );
                    if let Some(c) = ctx.filter(|&n| n > 0) {
                        o.insert("contextLength".into(), json!(c));
                    }
                    (ctx.unwrap_or(0), Value::Object(o))
                })
                .collect();
            items.sort_by_key(|i| std::cmp::Reverse(i.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "airforce-free" => {
            let mut items: Vec<(String, Value)> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    let is_free = m.get("tier").and_then(Value::as_str) == Some("free")
                        || id.ends_with(":free");
                    let supports_chat = m.get("supports_chat") == Some(&Value::Bool(true));
                    let media_ok = matches!(
                        m.get("media_type").and_then(Value::as_str),
                        None | Some("chat") | Some("text")
                    );
                    if is_free && supports_chat && media_ok {
                        Some((
                            id.to_string(),
                            json!({
                                "id": id,
                                "name": m.get("name").and_then(Value::as_str).unwrap_or(id),
                                "contextLength": m.get("context_length").cloned().unwrap_or(Value::Null),
                            }),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            items.sort_by(|a, b| a.0.cmp(&b.0));
            Some(items.into_iter().map(|(_, v)| v).collect())
        }
        "nous-free" => {
            let out: Vec<Value> = raw
                .iter()
                .filter_map(|m| {
                    let id = m.get("id").and_then(Value::as_str)?;
                    let is_free = id.ends_with(":free")
                        || (m.pointer("/pricing/prompt").and_then(Value::as_str) == Some("0")
                            && m.pointer("/pricing/completion").and_then(Value::as_str)
                                == Some("0"));
                    if is_free {
                        Some(json!({
                            "id": id,
                            "name": m.get("name").and_then(Value::as_str).unwrap_or(id),
                            "contextLength": m.get("context_length").cloned().unwrap_or(Value::Null),
                        }))
                    } else {
                        None
                    }
                })
                .collect();
            Some(out)
        }
        _ => None,
    }
}

/// `GET /api/providers/suggested-models?url=...&type=...` — matches `suggested-models/route.js`.
pub async fn suggested_models(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let url = q.get("url").map(|s| s.trim()).filter(|s| !s.is_empty());
    let filter_type = q.get("type").map(|s| s.trim()).filter(|s| !s.is_empty());
    let (Some(url), Some(filter_type)) = (url, filter_type) else {
        return json_response(400, &json!({ "error": "Missing url or type" }), &[]);
    };
    if !matches!(
        filter_type,
        "openrouter-free"
            | "opencode-free"
            | "opencode-go"
            | "mimo-free"
            | "minimax-code"
            | "airforce-free"
            | "nous-free"
    ) {
        return json_response(400, &json!({ "error": "Unknown filter type" }), &[]);
    }

    // Only allow public HTTP(S) URLs
    let parsed_ok = url::Url::parse(url).ok().is_some_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str()
                .is_some_and(|h| !crate::util::is_loopback_hostname(h))
    });
    if !parsed_ok {
        return json_response(200, &json!({ "data": [] }), &[]);
    }

    let Ok(client) = state.http.client_for(url, None) else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(10), client.get(url).send()).await
    else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    if !resp.status().is_success() {
        return json_response(200, &json!({ "data": [] }), &[]);
    }
    let Ok(v) = resp.json::<Value>().await else {
        return json_response(200, &json!({ "data": [] }), &[]);
    };
    let raw_val = v.get("data").or_else(|| v.get("models")).unwrap_or(&v);
    let arr: Vec<Value> = match raw_val {
        Value::Array(a) => a.clone(),
        Value::Object(_) => vec![raw_val.clone()],
        _ => Vec::new(),
    };
    let data = filter_suggested_models(filter_type, &arr).unwrap_or_default();
    json_response(200, &json!({ "data": data }), &[])
}

/// Result of pinging a single model (`pingModelByKind` in `src/app/api/models/test/ping.js`).
#[derive(Debug, Clone)]
pub struct PingResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub status: u16,
    pub note: Option<String>,
    pub response: Option<Value>,
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

fn extract_error_detail(parsed: Option<&Value>, raw_text: &str, max_len: usize) -> String {
    let from_json = parsed.and_then(|p| {
        p.pointer("/error/message")
            .or_else(|| p.get("msg"))
            .or_else(|| p.get("message"))
            .or_else(|| p.get("error"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_string)
                    .or_else(|| (!v.is_null()).then(|| v.to_string()))
            })
    });
    let chosen = from_json
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| raw_text.to_string());
    truncate_chars(chosen.trim(), max_len)
}

/// Build internal headers (`x-9r-cli-token` + active unrestricted/allowed `Authorization: Bearer ...`)
/// so dashboard model tests never fail 401 when `requireApiKey` is enabled (`ping.js:45-68`).
async fn build_internal_test_headers(state: &AppState, access_model: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let (Ok(hn), Ok(hv)) = (
        HeaderName::from_bytes(CLI_TOKEN_HEADER.as_bytes()),
        HeaderValue::from_str(&state.machine.cli_token()),
    ) {
        headers.insert(hn, hv);
    }

    if let Ok(keys) = state.db.get_api_keys().await {
        let active_keys: Vec<_> = keys
            .into_iter()
            .filter(|k| {
                k.is_active
                    && !k.key.is_empty()
                    && !crate::db::api_keys::is_expired(k.expires_at.as_deref())
            })
            .collect();
        let unrestricted = active_keys.iter().find(|k| !k.access.restricted);
        let mut selected: Option<String> = unrestricted
            .or_else(|| active_keys.first())
            .map(|k| k.key.clone());

        if unrestricted.is_none() {
            for k in &active_keys {
                let mut probe_h = HeaderMap::new();
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", k.key)) {
                    probe_h.insert(header::AUTHORIZATION, hv);
                }
                if let Ok(Some(mut ctx)) =
                    crate::routing::key_access::get_key_access_context(&state.db, &probe_h, None)
                        .await
                {
                    if matches!(ctx.enforce(&state.db, access_model).await, Ok(None)) {
                        selected = Some(k.key.clone());
                        break;
                    }
                }
            }
        }
        if let Some(key) = selected {
            if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {key}")) {
                headers.insert(header::AUTHORIZATION, hv);
            }
        }
    }

    headers
}

fn validate_embedding_ping(
    status: u16,
    raw_text: &str,
    parsed: Option<Value>,
    latency_ms: u64,
) -> PingResult {
    if !(200..300).contains(&status) {
        let detail = extract_error_detail(parsed.as_ref(), raw_text, 240);
        let err = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(err),
            status,
            note: None,
            response: parsed,
        };
    }
    let has_embedding = parsed
        .as_ref()
        .and_then(|p| p.get("data"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(|item| item.get("embedding"))
        .is_some_and(Value::is_array);
    if !has_embedding {
        return PingResult {
            ok: false,
            latency_ms,
            error: Some("Provider returned no embedding data".to_string()),
            status,
            note: None,
            response: parsed,
        };
    }
    PingResult {
        ok: true,
        latency_ms,
        error: None,
        status,
        note: None,
        response: parsed,
    }
}

fn validate_image_ping(
    status: u16,
    raw_text: &str,
    parsed: Option<Value>,
    latency_ms: u64,
) -> PingResult {
    if !(200..300).contains(&status) {
        let detail = extract_error_detail(parsed.as_ref(), raw_text, 240);
        let err = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(err),
            status,
            note: None,
            response: parsed,
        };
    }
    let has_images = parsed
        .as_ref()
        .and_then(|p| p.get("data"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if !has_images {
        return PingResult {
            ok: false,
            latency_ms,
            error: Some("Provider returned no image data for this model".to_string()),
            status,
            note: None,
            response: parsed,
        };
    }
    PingResult {
        ok: true,
        latency_ms,
        error: None,
        status,
        note: None,
        response: parsed,
    }
}

fn validate_stt_ping(
    status: u16,
    raw_text: &str,
    parsed: Option<Value>,
    latency_ms: u64,
) -> PingResult {
    if !(200..300).contains(&status) {
        let detail = extract_error_detail(parsed.as_ref(), raw_text, 240);
        let err = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(err),
            status,
            note: None,
            response: parsed,
        };
    }
    let has_text = parsed
        .as_ref()
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !has_text {
        return PingResult {
            ok: false,
            latency_ms,
            error: Some("Provider returned no transcription text for this model".to_string()),
            status,
            note: None,
            response: parsed,
        };
    }
    PingResult {
        ok: true,
        latency_ms,
        error: None,
        status,
        note: None,
        response: parsed,
    }
}

fn validate_systemone_ping(
    status: u16,
    raw_text: &str,
    parsed: Option<Value>,
    is_fields_shape: bool,
    latency_ms: u64,
) -> PingResult {
    if !(200..300).contains(&status) {
        let detail = extract_error_detail(parsed.as_ref(), raw_text, 240);
        let err = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(err),
            status,
            note: None,
            response: parsed,
        };
    }
    let answer_map = parsed.as_ref().and_then(|p| {
        if is_fields_shape {
            p.get("fields")
                .or_else(|| p.get("values"))
                .or_else(|| p.get("answers"))
                .or_else(|| p.get("result"))
        } else {
            p.get("answers")
        }
    });
    let has_answers = answer_map
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    if !has_answers {
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(if is_fields_shape {
                "Provider returned no extracted fields for this model".to_string()
            } else {
                "Provider returned no answers for this model".to_string()
            }),
            status,
            note: None,
            response: parsed,
        };
    }
    PingResult {
        ok: true,
        latency_ms,
        error: None,
        status,
        note: None,
        response: parsed,
    }
}

/// Semantic validation of an LLM `/v1/chat/completions` ping response
/// (`ping.js:228-288`): unwraps Cline envelope, rejects non-200/0 status envelopes and `parsed.error`,
/// soft-passes reasoning-only `finish_reason == "length"` responses, and rejects empty `choices`.
pub fn validate_llm_ping(
    model: &str,
    status: u16,
    raw_text: &str,
    parsed: Option<Value>,
    latency_ms: u64,
) -> PingResult {
    let raw_prov = model.split('/').next().unwrap_or("");
    let provider_id = registry::resolve_provider_alias(raw_prov);
    let uses_cline_envelope = matches!(provider_id.as_str(), "cline" | "clinepass")
        || registry::transport(&provider_id).is_some_and(|t| t.quirk("clineEnvelope"));
    let parsed = parsed.map(|v| {
        if uses_cline_envelope {
            unwrap_cline_envelope(v)
        } else {
            v
        }
    });

    if !(200..300).contains(&status) {
        let detail = extract_error_detail(parsed.as_ref(), raw_text, 500);
        let err = if detail.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {detail}")
        };
        return PingResult {
            ok: false,
            latency_ms,
            error: Some(err),
            status,
            note: None,
            response: parsed,
        };
    }

    if let Some(ref p) = parsed {
        if let Some(prov_status) = p.get("status").filter(|v| !v.is_null()) {
            let ps_str = prov_status
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| prov_status.to_string());
            if ps_str != "200" && ps_str != "0" {
                let prov_msg = p
                    .get("msg")
                    .or_else(|| p.get("message"))
                    .and_then(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .or_else(|| (!v.is_null()).then(|| v.to_string()))
                    })
                    .filter(|s| !s.trim().is_empty());
                if let Some(msg) = prov_msg {
                    return PingResult {
                        ok: false,
                        latency_ms,
                        error: Some(format!(
                            "Provider status {ps_str}: {}",
                            truncate_chars(&msg, 240)
                        )),
                        status,
                        note: None,
                        response: parsed,
                    };
                }
            }
        }

        if let Some(err_val) = p
            .get("error")
            .filter(|v| !v.is_null() && **v != Value::Bool(false))
        {
            let err_msg = err_val
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err_val.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| err_val.to_string());
            return PingResult {
                ok: false,
                latency_ms,
                error: Some(truncate_chars(&err_msg, 240)),
                status,
                note: None,
                response: parsed,
            };
        }
    }

    let first_choice = parsed
        .as_ref()
        .and_then(|p| p.get("choices"))
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .and_then(|arr| arr.first());

    let Some(choice) = first_choice else {
        return PingResult {
            ok: false,
            latency_ms,
            error: Some("Provider returned no completion choices for this model".to_string()),
            status,
            note: None,
            response: parsed,
        };
    };

    let msg = choice.get("message");
    let has_reasoning = msg.is_some_and(|m| {
        [
            "reasoning",
            "reasoning_content",
            "thinking",
            "thinking_content",
        ]
        .iter()
        .any(|k| {
            m.get(*k)
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty())
        })
    });
    let content_empty = msg
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty());
    let finish_reason = choice.get("finish_reason").and_then(Value::as_str);

    if finish_reason == Some("length") && content_empty && has_reasoning {
        return PingResult {
            ok: true,
            latency_ms,
            error: None,
            status,
            note: Some("reasoning-only response (length-limited)".to_string()),
            response: parsed,
        };
    }

    PingResult {
        ok: true,
        latency_ms,
        error: None,
        status,
        note: None,
        response: parsed,
    }
}

async fn is_systemone_fields_shape(state: &AppState, model: &str) -> bool {
    let Some((raw_prov, raw_model_id)) = model.split_once('/') else {
        return false;
    };
    let resolved_prov = registry::resolve_provider_alias(raw_prov);
    let alias = registry::provider_alias(&resolved_prov);
    if let Some(meta) = registry::models::find_model(&alias, raw_model_id)
        .or_else(|| registry::models::find_model(&resolved_prov, raw_model_id))
        .or_else(|| registry::models::find_model(raw_prov, raw_model_id))
    {
        if meta.extra.get("payloadShape").and_then(Value::as_str) == Some("fields") {
            return true;
        }
    }
    if let Ok(custom_models) = state.db.get_custom_models().await {
        for c in custom_models {
            if c.get("type").and_then(Value::as_str) == Some("systemone")
                && c.get("id").and_then(Value::as_str) == Some(raw_model_id)
                && c.get("payloadShape").and_then(Value::as_str) == Some("fields")
            {
                let ep = c
                    .get("providerAlias")
                    .or_else(|| c.get("provider"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if ep == resolved_prov || ep == alias || ep == raw_prov {
                    return true;
                }
            }
        }
    }
    false
}

/// Dispatch a model health ping through the appropriate internal handler (`pingModelByKind` in `ping.js`).
pub async fn ping_model_by_kind(state: &AppState, model: &str, kind: &str) -> PingResult {
    let kind_lower = kind.trim().to_ascii_lowercase();
    let access_model = if kind_lower == "llm" || kind_lower.is_empty() {
        crate::util::strip_model_context_marker(model).0
    } else {
        model.to_string()
    };
    let headers = build_internal_test_headers(state, &access_model).await;
    let started = Instant::now();
    let timeout_dur = Duration::from_secs(15);

    match kind_lower.as_str() {
        "embedding" => {
            let payload =
                serde_json::to_vec(&json!({ "model": model, "input": "test" })).unwrap_or_default();
            let fut = crate::handlers::embeddings::handle_embeddings(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static("/api/v1/embeddings")),
                Bytes::from(payload),
            );
            let Ok(resp) = tokio::time::timeout(timeout_dur, fut).await else {
                return PingResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some("Request timed out after 15s".to_string()),
                    status: 504,
                    note: None,
                    response: None,
                };
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let raw_bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&raw_bytes).ok();
            validate_embedding_ping(status, &raw_text, parsed, latency_ms)
        }
        "image" => {
            let payload = serde_json::to_vec(&json!({ "model": model, "prompt": "test" }))
                .unwrap_or_default();
            let fut = crate::handlers::media::handle_images_generations(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static(
                    "/api/v1/images/generations",
                )),
                Bytes::from(payload),
            );
            let Ok(resp) = tokio::time::timeout(timeout_dur, fut).await else {
                return PingResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some("Request timed out after 15s".to_string()),
                    status: 504,
                    note: None,
                    response: None,
                };
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let raw_bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&raw_bytes).ok();
            validate_image_ping(status, &raw_text, parsed, latency_ms)
        }
        "stt" => {
            // 250ms 16kHz 16-bit mono silent WAV (`createSilentWavFile` in `ping.js:12-43`)
            let wav = crate::handlers::media_adapters::pcm_to_wav(&[0u8; 8000], 16_000, 1, 16);
            let mut form = Vec::with_capacity(wav.len() + 256);
            form.extend_from_slice(
                b"--9rtest\r\nContent-Disposition: form-data; name=\"file\"; filename=\"test.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
            );
            form.extend_from_slice(&wav);
            form.extend_from_slice(
                b"\r\n--9rtest\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n",
            );
            form.extend_from_slice(model.as_bytes());
            form.extend_from_slice(b"\r\n--9rtest--\r\n");

            let mut stt_headers = headers;
            stt_headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("multipart/form-data; boundary=9rtest"),
            );
            let fut = crate::handlers::media::handle_audio_transcriptions(
                State(state.clone()),
                stt_headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static(
                    "/api/v1/audio/transcriptions",
                )),
                Bytes::from(form),
            );
            let Ok(resp) = tokio::time::timeout(timeout_dur, fut).await else {
                return PingResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some("Request timed out after 15s".to_string()),
                    status: 504,
                    note: None,
                    response: None,
                };
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let raw_bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&raw_bytes).ok();
            validate_stt_ping(status, &raw_text, parsed, latency_ms)
        }
        "systemone" => {
            let is_fields_shape = is_systemone_fields_shape(state, model).await;
            let req_json = if is_fields_shape {
                json!({
                    "model": model,
                    "state": "Customer: I was charged twice for my order this morning.",
                    "fields": {
                        "probe": {
                            "type": "text",
                            "instructions": "Extract the billing issue reported by the customer."
                        }
                    }
                })
            } else {
                json!({
                    "model": model,
                    "state": "Customer: I was charged twice for my order this morning.",
                    "questions": {
                        "probe": {
                            "type": "noul",
                            "instructions": "Is the customer reporting a billing problem?"
                        }
                    }
                })
            };
            let payload = serde_json::to_vec(&req_json).unwrap_or_default();
            let fut = crate::handlers::systemone::handle_systemone(
                State(state.clone()),
                headers,
                axum::extract::OriginalUri(axum::http::Uri::from_static("/api/v1/systemone")),
                Bytes::from(payload),
            );
            let Ok(resp) = tokio::time::timeout(timeout_dur, fut).await else {
                return PingResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some("Request timed out after 15s".to_string()),
                    status: 504,
                    note: None,
                    response: None,
                };
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let raw_bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&raw_bytes).ok();
            validate_systemone_ping(status, &raw_text, parsed, is_fields_shape, latency_ms)
        }
        _ => {
            let req_body = json!({
                "model": model,
                "max_tokens": 1024,
                "stream": false,
                "messages": [{ "role": "user", "content": "hi" }]
            });
            let fut = crate::handlers::chat::handle_chat_body(
                state,
                &headers,
                "/api/v1/chat/completions",
                None,
                req_body,
            );
            let Ok(resp) = tokio::time::timeout(timeout_dur, fut).await else {
                return PingResult {
                    ok: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some("Request timed out after 15s".to_string()),
                    status: 504,
                    note: None,
                    response: None,
                };
            };
            let latency_ms = started.elapsed().as_millis() as u64;
            let status = resp.status().as_u16();
            let raw_bytes = http_body_util::BodyExt::collect(resp.into_body())
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let raw_text = String::from_utf8_lossy(&raw_bytes).into_owned();
            let parsed = serde_json::from_slice::<Value>(&raw_bytes).ok();
            validate_llm_ping(model, status, &raw_text, parsed, latency_ms)
        }
    }
}

/// Kind-dispatched `POST /api/models/test` (`llm`, `embedding`, `image`, `stt`, `systemone`).
pub async fn test_model_by_kind(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Model required" }), &[]);
    };
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("llm")
        .to_ascii_lowercase();

    let res = ping_model_by_kind(&state, model, &kind).await;

    let mut out = Map::new();
    out.insert("ok".into(), json!(res.ok));
    out.insert("valid".into(), json!(res.ok));
    out.insert("kind".into(), json!(kind));
    out.insert("model".into(), json!(model));
    out.insert("status".into(), json!(res.status));
    out.insert("latencyMs".into(), json!(res.latency_ms));
    out.insert(
        "error".into(),
        res.error.map(|e| json!(e)).unwrap_or(Value::Null),
    );
    if let Some(note) = res.note {
        out.insert("note".into(), json!(note));
    }
    if res.ok {
        if let Some(resp_val) = res.response {
            out.insert("response".into(), resp_val);
        }
    }
    json_response(200, &Value::Object(out), &[])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn llm_ping_validation_handles_cline_envelope_and_reasoning_soft_pass() {
        // Cline envelope unwrap + reasoning-only length soft-pass
        let wrapped = json!({
            "success": true,
            "data": {
                "choices": [{
                    "index": 0,
                    "finish_reason": "length",
                    "message": {
                        "role": "assistant",
                        "content": "",
                        "reasoning_content": "thinking deeply..."
                    }
                }]
            }
        });
        let res = validate_llm_ping("clinepass/kimi-k3", 200, "", Some(wrapped), 42);
        assert!(res.ok);
        assert_eq!(
            res.note.as_deref(),
            Some("reasoning-only response (length-limited)")
        );

        // Non-200/0 status envelope rejected
        let err_env = json!({ "status": 5001, "msg": "quota exhausted" });
        let res2 = validate_llm_ping("openai/gpt-4o", 200, "", Some(err_env), 10);
        assert!(!res2.ok);
        assert!(res2.error.unwrap().contains("Provider status 5001"));

        // Empty choices rejected
        let empty = json!({ "choices": [] });
        let res3 = validate_llm_ping("openai/gpt-4o", 200, "", Some(empty), 10);
        assert!(!res3.ok);
        assert!(res3.error.unwrap().contains("no completion choices"));
    }

    #[test]
    fn codex_jwt_extraction_decodes_email_and_account_claims() {
        let header =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b"{\"alg\":\"RS256\"}");
        let payload_json = json!({
            "email": "dev@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_xyz",
                "chatgpt_plan_type": "plus"
            }
        })
        .to_string();
        let payload =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload_json.as_bytes());
        let jwt = format!("{header}.{payload}.sig");
        let info = extract_codex_account_info(&jwt);
        assert_eq!(info.email.as_deref(), Some("dev@example.com"));
        assert_eq!(info.chatgpt_account_id.as_deref(), Some("acct_xyz"));
        assert_eq!(info.chatgpt_plan_type.as_deref(), Some("plus"));
    }

    #[test]
    fn model_capabilities_enrichment_sets_reference_fields_and_preserves_overrides() {
        let input = vec![
            json!({ "id": "claude-sonnet-4-6", "name": "Claude Sonnet 4.6" }),
            json!({
                "id": "custom-vl",
                "name": "Custom VL",
                "contextLength": 512_000,
                "isVL": true,
                "isReasoning": true,
                "thinking_levels": ["low", "high"]
            }),
        ];
        let enriched = with_model_capabilities("claude", input);
        assert_eq!(enriched.len(), 2);
        // Registry-backed fields populated + backward-compatible `capabilities` kept
        assert!(enriched[0].get("contextLength").is_some());
        assert!(enriched[0].get("isVL").is_some());
        assert!(enriched[0].get("isReasoning").is_some());
        assert!(enriched[0].get("capabilities").is_some());

        // Provider-supplied values take precedence over registry defaults
        assert_eq!(enriched[1]["contextLength"], 512_000);
        assert_eq!(enriched[1]["isVL"], true);
        assert_eq!(enriched[1]["isReasoning"], true);
        assert_eq!(enriched[1]["thinking_levels"], json!(["low", "high"]));

        // MiniMax injects registry maxOutputTokens (131_072) and preserves explicit overrides
        let mm = with_model_capabilities(
            "minimax",
            vec![
                json!({ "id": "MiniMax-M2.5" }),
                json!({ "id": "MiniMax-Override", "maxOutputTokens": 32_768 }),
            ],
        );
        assert_eq!(mm[0]["maxOutputTokens"], 131_072);
        assert_eq!(mm[1]["maxOutputTokens"], 32_768);
    }

    #[test]
    fn cursor_kiro_zed_commandcode_grok_kimchi_and_cline_parsers() {
        use crate::executor::rpc_providers::{encode_field_bytes, encode_field_varint};

        // Cursor protobuf GetUsableModelsResponse:
        // field 1 = repeated ModelDetails (1=model_id, 3=display_model_id, 4=display_name, 5=short)
        // field 2 = repeated AvailableModels (1=name, 2=default_on, 4=is_chat_only, 5=supports_agent, 35=is_hidden)
        let mut m1 = encode_field_bytes(1, b"claude-4-sonnet");
        m1.extend_from_slice(&encode_field_bytes(4, b"Claude 4 Sonnet"));
        let mut m2 = encode_field_bytes(1, b"gpt-4.1");
        m2.extend_from_slice(&encode_field_bytes(4, b"GPT 4.1"));
        let mut avail1 = encode_field_bytes(1, b"claude-4-sonnet");
        avail1.extend_from_slice(&encode_field_varint(2, 1)); // default_on
        avail1.extend_from_slice(&encode_field_varint(5, 1)); // supports_agent
        let mut resp_buf = encode_field_bytes(1, &m1);
        resp_buf.extend_from_slice(&encode_field_bytes(1, &m2));
        resp_buf.extend_from_slice(&encode_field_bytes(2, &avail1));
        let usable = parse_cursor_usable_models(&resp_buf);
        let merged = merge_cursor_model_flags(usable, &resp_buf);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0]["id"], "claude-4-sonnet");
        assert_eq!(merged[0]["name"], "Claude 4 Sonnet");
        assert_eq!(merged[0]["defaultOn"], true);
        assert_eq!(merged[0]["supportsAgent"], true);
        assert_eq!(merged[1]["id"], "gpt-4.1");
        assert_eq!(merged[1]["name"], "GPT 4.1");

        // Kiro model expansion: normal model gets 4 variants; `auto` gets 2 variants
        let kiro_expanded = expand_kiro_models(&[
            json!({
                "modelId": "claude-sonnet-4.5",
                "modelName": "Claude Sonnet 4.5",
                "rateMultiplier": 1.3,
                "tokenLimits": { "maxInputTokens": 200_000 }
            }),
            json!({
                "modelId": "auto",
                "modelName": "Auto",
                "rateMultiplier": 1.0
            }),
        ]);
        assert_eq!(kiro_expanded.len(), 6);
        assert_eq!(kiro_expanded[0]["id"], "claude-sonnet-4.5");
        assert_eq!(
            kiro_expanded[0]["name"],
            "Kiro Claude Sonnet 4.5 (1.3x credit)"
        );
        assert_eq!(kiro_expanded[1]["id"], "claude-sonnet-4.5-thinking");
        assert_eq!(kiro_expanded[2]["id"], "claude-sonnet-4.5-agentic");
        assert_eq!(kiro_expanded[3]["id"], "claude-sonnet-4.5-thinking-agentic");
        assert_eq!(kiro_expanded[4]["id"], "auto");
        assert_eq!(kiro_expanded[5]["id"], "auto-thinking");

        // Zed raw model mapping (skips disabled, maps array id + capabilities)
        assert!(map_zed_raw_model(&json!({ "id": "old", "is_disabled": true })).is_none());
        let zed_m = map_zed_raw_model(&json!({
            "id": ["claude-sonnet-4-5", "claude-sonnet-4-5-alt"],
            "display_name": "Claude Sonnet 4.5",
            "max_token_count": 200_000,
            "supports_images": true,
            "supports_thinking": true,
            "supports_tools": true
        }))
        .expect("mapped zed model");
        assert_eq!(zed_m["id"], "claude-sonnet-4-5");
        assert_eq!(zed_m["contextLength"], 200_000);
        assert_eq!(zed_m["isVL"], true);
        assert_eq!(zed_m["isReasoning"], true);

        // CommandCode model parser (reads `data[]`, skips `hidden: true`, maps display/modalities/efforts)
        let cc = parse_commandcode_models(&json!({
            "data": [
                {
                    "id": "cc-sonnet",
                    "display": { "label": "CC Sonnet", "description": "Fast" },
                    "context_length": 128_000,
                    "inputModalities": ["text", "image"],
                    "reasoningEfforts": ["medium", "high"]
                },
                { "id": "cc-hidden", "hidden": true }
            ]
        }));
        assert_eq!(cc.len(), 1);
        assert_eq!(cc[0]["id"], "cc-sonnet");
        assert_eq!(cc[0]["name"], "CC Sonnet");
        assert_eq!(cc[0]["contextLength"], 128_000);
        assert_eq!(cc[0]["isVL"], true);
        assert_eq!(cc[0]["isReasoning"], true);

        // Grok CLI parser populates defaults for `grok-build`
        let gc = parse_grok_cli_models(&json!({ "data": [{ "id": "grok-build" }] }));
        assert_eq!(gc.len(), 1);
        assert_eq!(gc[0]["contextLength"], 500_000);
        assert_eq!(gc[0]["maxOutputTokens"], 64_000);

        // Kimchi normalizer
        let km = normalize_kimchi_model(&json!({
            "slug": "anthropic/claude-opus-4-6",
            "provider": "anthropic",
            "display_name": "Claude Opus 4.6",
            "reasoning": true,
            "input_modalities": ["text", "image"],
            "limits": { "context_window": 200_000, "max_output_tokens": 32_000 }
        }))
        .expect("kimchi model");
        assert_eq!(km["id"], "anthropic/claude-opus-4-6");
        assert_eq!(km["isVL"], true);
        assert_eq!(km["isReasoning"], true);
        assert_eq!(km["contextLength"], 200_000);
        assert_eq!(km["compat"]["cacheControlFormat"], "anthropic");

        // Cline WorkOS JWT prefixing vs API key pass-through
        assert_eq!(
            get_cline_access_token("eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.sig"),
            "workos:eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.sig"
        );
        assert_eq!(
            get_cline_access_token("workos:eyJhbGciOiJSUzI1NiJ9.abc.sig"),
            "workos:eyJhbGciOiJSUzI1NiJ9.abc.sig"
        );
        assert_eq!(get_cline_access_token("clp_live_12345"), "clp_live_12345");
    }
}

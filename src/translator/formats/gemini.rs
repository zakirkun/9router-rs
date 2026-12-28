//! Gemini request helpers, schema cleaner, contents normalization, default thinking
//! signatures, and in-memory thought-signature cache
//! (reference: `open-sse/translator/formats/gemini.js`,
//! `open-sse/config/defaultThinkingSignature.js`,
//! `open-sse/services/thoughtSignatureStore.js`).
//!
//! OWNER: translator agent "gemini".

use crate::registry::capabilities::is_gemini4_model;
use crate::translator::concerns::{js_string, safe_parse_json, truthy};
use crate::translator::schema::{openai_block, DEFAULT_IMAGE_MIME};
use indexmap::{IndexMap, IndexSet};
use rand::Rng;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

// ── Default thinking signatures (`open-sse/config/defaultThinkingSignature.js`) ──

pub const DEFAULT_THINKING_AG_SIGNATURE: &str = "EuwGCukGAXLI2nxwZIq54WWSoL/YN0P3TsDZ7zRnLi8g0S4aVr2HUGxvaHKySuY6HAVzcE0GPGjXrytLIldxthSvfxgUlJh6Qa9Z+Oj5QZBlYdg6HaJ6yuY5R7waE6rdwBsRf7Ft2j3DJ9rMi9qhWFqApewYtPhls3VHtuvND3l8Rm09+lbAXQs6KKWEWrxNLKTBkfpMgXhRERc/TQRMZu1twAablm6/Zk1tsYRvfWKLsNbeKF+CCojJdXJKvnR/8Ouuoa+Y2Ti20hcW7aZIIjZDFYPU//k6Ybmhg69J/imbFai2ckhfLaisqdDkdoIiBJScTOUvYqP6AE9d4MsydSC+UlhIMk4hoP76R8vUSCZRMkjOaDXstf/QoVZKbt94wyRZgAJ1G0BqI8L5ow86kLpA4wJEtxsRGymOE4bKUvApveBakYDNM9APkf+LbtbzWSseGjoZcSlycF9iN8Q2XNYKRrHbv3Lr5Y8JjdH/5y/6SHkNehTEZugaeGnSPSyCTWto1kQgHpxdWmhkLfJGNUGLmue7Mesj4TSms4J33mRpYVhNB/J333FCqIP0hr/E7BkkjEn7yZ4X7SQlh+xKPurapsnHRwiKmtsilmEFrnTE9iQr+pMr6M29qqFNv1tr5yumbaJw8JW9sB15tNsRv+dW6BjNanbsKz7HCgKUBc8tGy+7YuhXzAfViyRefcjK7eZW0Fbyt7AbybJTKz78W8NH7ye6LAwzOebXpeZ4D43fNIt8bKh26qgduSQv/7o+pAflkuqHZ99YWgHQ8h8OkZFi3eOiSYjsjhdZ/czWOdoPI/OnqIldzMPF5YlrKBLFX8VhRKVmqgsmWf5PHGulHhMkVlS+XG2UIseGy69ARa93D78Gsa+1n1kJr7EEB7Rh+27vUMxVYLdz1yMSvE5nalTAlg/ZeG8+XQ0cHuAI3KbQpHW2Q++RdXfm5JzD5WdJZUU+Zn8t8UUn85BH4RxZLeE0qJikgSsKoYVBc6YhiMjhPgkR95ReimY4Z0xCJdRo1gjexOFeODZMpQF6Yxnoic7IrdgsFA3iePTbFnPp3IAM1fAThWhXJUn3QInUOTd5o1qmTmn6REbL15g/JQNl+dqUoPkhleeb2V3kjqp1okmO3wMZbPknR3S1LZNmlS72/iBQUm+n2b/RCn4PjmM2";

pub const DEFAULT_THINKING_VERTEX_SIGNATURE: &str = "CloBjz1rX5+yg1ILh/Ag+suum5k1f/9m/hI0XDQ33lsQIYnOHLn9KZwN0C7E4jgep5MzZvz5Se1Z1xxYrA1+Iz0Il4tabBhaDfMKNa5dGdEA3KnikfjfIpMlPaAKaQGPPWtf2hodPdBgguiZqDn+Qz2LwGEqHVJ16LVBUpeSx7UnYBLSwio8cyNy0jPijOh5QXKLTeHVdO2tKKcCCrtG2JCW3dOSrW2qA8eyAg40iQUnMNECjbcjkqB1+zrab7jX9ILwg7L9OgqYAQGPPWtfT4nzaPzSkXePAa920abYxPs3fg/RHDlg8PUVFLa+ko6qOjt7nXJTMxN0cpCwUCFX7eHHcMnA6vApyA/rXvJiAABkHZ3HilAktXRtxr/thHU0H8/4H5gT3kzoQcq9aMznrKomd3ct0mFi0ioSKnOEfoY1Mrfj00p/ZWm0tT7Wrjcm3BQXZ+T9Vrb94k+6CjtcEBrGCq8BAY89a1/vTMczqwB1NP3HCCuBdnds2vDXkj6XAYaXjsjmik8tGqwMKHz8R9RAWsx6SO6pkGEpXXpRzAaUx6c+aofsL/z1xOcN7ArCAa6uEeQKEgNngZuCP05p4+9P95epVmgOjFa4KfsPnyg+NKUkEFmpPSDrIRyMT+xERlclVcCI98/u7i8a9+vTbgzl8TRFYryClNH37K1ye5i6kqSGDUcMyiEasjke5BxbUh3i6wqMAgGPPWtfk+A+iY38QAldu117FEkTIkzbYOIt67lk9c6Ou3Y3Ct8TFHFw5QwGfSFc0YWjeTFHdm9UdV5jPK35p6VfhiRSva3w2+JLIHb4jvv5HutZPOJ3yQTt/+hUDj80oMNMbwnxNZvCEdzKS+D9vwmTACAm5H0ZetBSH2gPJXnhhuQo9AegS3wIWVR2a5k643Vx9r4u4pOvij4476lxKswIHvqsjL4jnTzRCvd44G6dn7vD0ENGb1K/i+dMRQMcOBaOxPN0ynk9bKxXWRDbZ+Rhakfr+y74z+6eYCdRPVqO9I7s+riilFuRIfaQ+U6/vuVKGIWEVKCfZZi0z6H5Xgz1xmse0u0AsittDlIKxwEBjz1rX783A0vehvUeabRia+/pX46IsN5efTAxFEBUeUce3jLuXIghkMV2b8KNhUs2G0aZldDDewRQbkluQabBMDT82N5I7reJP0VZgLIKccCL5DoGv1J7YWM2npLMIgZ6aP8aSlT3PFFJ0IXbUZUrzduczmIm6nzAJf9zxmq1aIFYw8YrgW8RjUdy0UvUmRoBEShSGUrvsyaRTl7J//KJW5utIPunFMu53GPWLidCFHzM1QA3Cj1+4zv5UXajP/V92RQayWbzCvYBAY89a1+yzoVSWukUGH7kX71Tg9dx7HA7OyKYwnYaqekG98zJfcUM/3KoiiiotW5t4xYu//ksEl36bSWvUHsRnxGByg+3WYdnZqKg0AtdRB/EXbI5PsjvS5ko96bkjSuFkY3TjHGwAM2B94K6/t6OTE/NBbxCsY9sT4d+1sbFv/iyfmfCnfvJaSzGmC9CDWKy4iqQ/vBNWps9j1JXk0p5uPAYC2BaMkxl5xoTVZqI3zAuRtQF5JLmPPy+PdqOgFxMKcLGNhwp7dbhIFLF68vCYQ9CL0NnK2d3CFk1UFVYxsi1TsolR1xahe/Rxt5HZDz/z65nevrQ";

pub const DEFAULT_THINKING_GEMINI_CLI_SIGNATURE: &str = "CiQBjz1rX/AlslZWMe5RgBt4Tv9j4+YNZTTez+JH2/+5oAlICygKXgGPPWtf7/Sux9eLYap/bmYAdPqFThLXj+l7o0DLu/hdgU98MA9ZrlRDNHXx+T0tuY8AcnjPZbiDyOq2bE11Fjhsk6p5axqayaapC/Pt9GczcgIQf1z15WTxCeKWAPYKYQGPPWtfDYj0nlNFNoTlU39RC91Z16xFKJ2MLEmkm+NvimsoOJ6be3g2BssNPtJ/9BKDXRA5cVs17tBeeW72lH8TMB5999udtxHM2SiUsnWsrHlfVuGSCpNQQ+5REw8HNvEKkgEBjz1rXzBNWrqZGbjun55K+vgYPBhJO2qZ67uRWXUA5/qcU12U/mbi5XoA3swoxYE8LEXfZvFFC9WG/W28QNCA0Qd4Trk/WkWiAwZmB8a84Fs14rkv3wqyxwFavPkJorqurAfd2XzGiFy0sB0ITCOPYi1HzDGV5WfXk6b9k+jT66/RuzGa8EcSOWo/QtC3Bkhgowo4AY89a1/f/tw8A02zjIoK7JVDAbf8W4UfmbApJJhwXIiGtu1M0JItObx7g2reYqT+HHL2Q/R4VDc=";

// ── Thought-signature RAM + SQLite KV store (`open-sse/services/thoughtSignatureStore.js`) ──

/// SQLite `kv.scope` matching `SCOPE` in `open-sse/services/thoughtSignatureStore.js`.
pub const GEMINI_THOUGHT_SIGNATURES_SCOPE: &str = "gemini_thought_signatures";

const MAX_SIGNATURES: usize = 2000;
const MAX_PERSISTED_SIGNATURES: usize = 10_000;
const MEMORY_TTL_MS: u64 = 60 * 60 * 1000; // 1 hour
/// Persisted SQLite TTL (7 days), matching `PERSISTED_TTL_MS` in `thoughtSignatureStore.js`.
pub const PERSISTED_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const PRUNE_EVERY_N_WRITES: u64 = 100;

#[derive(Debug, Clone)]
struct SignatureEntry {
    signature: String,
    family: Option<String>,
    expires_at_ms: u64,
}

static MEMORY_SIGNATURES: LazyLock<Mutex<IndexMap<String, SignatureEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

static PERSIST_DB: LazyLock<Mutex<Option<crate::db::Db>>> = LazyLock::new(|| Mutex::new(None));
static THOUGHT_SIGNATURES_HYDRATED: AtomicBool = AtomicBool::new(false);
static PRUNE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `signatureFamily(model)`: model family that produced/consumes a signature.
pub fn signature_family(model: Option<&str>) -> Option<String> {
    let m = model.map(str::to_lowercase).unwrap_or_default();
    if m.is_empty() {
        return None;
    }
    if m.contains("claude") {
        return Some("claude".to_string());
    }
    if m.contains("gemini") {
        return Some("gemini".to_string());
    }
    Some(m)
}

fn is_family_compatible(entry_family: Option<&str>, target_family: Option<&str>) -> bool {
    match (entry_family, target_family) {
        (None, _) | (_, None) => true,
        (Some(ef), Some(tf)) => ef == tf,
    }
}

fn prune_memory_expired(store: &mut IndexMap<String, SignatureEntry>, now: u64) {
    store.retain(|_, v| v.expires_at_ms > now);
    while store.len() > MAX_SIGNATURES {
        store.shift_remove_index(0);
    }
}

fn build_signature_keys(tool_call_id: &str, session_id: Option<&str>) -> Vec<String> {
    let mut keys = Vec::with_capacity(2);
    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        keys.push(format!("{sid}:{tool_call_id}"));
    }
    keys.push(tool_call_id.to_string());
    keys
}

fn parse_persisted_entry(val: &Value) -> Option<(String, Option<String>, u64, Option<u64>)> {
    let sig = val
        .get("signature")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let family = val
        .get("family")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let created_at = val.get("createdAt").and_then(Value::as_u64).unwrap_or(0);
    let expires_at = val.get("expiresAt").and_then(Value::as_u64);
    Some((sig, family, created_at, expires_at))
}

fn insert_memory_keys(
    keys: &[String],
    signature: &str,
    family: Option<String>,
    now: u64,
    ttl_ms: u64,
) {
    let mut store = MEMORY_SIGNATURES.lock().unwrap_or_else(|e| e.into_inner());
    prune_memory_expired(&mut store, now);
    let entry = SignatureEntry {
        signature: signature.to_string(),
        family,
        expires_at_ms: now.saturating_add(ttl_ms),
    };
    for k in keys {
        store.insert(k.clone(), entry.clone());
    }
}

/// Prune expired and overflow entries in SQLite KV scope `gemini_thought_signatures`
/// (reference: `maybePrunePersisted` in `thoughtSignatureStore.js:46-80`).
pub async fn prune_persisted_gemini_thought_signatures(
    db: &crate::db::Db,
    max_entries: usize,
    now: u64,
) {
    let Ok(all) = db.kv_get_all(GEMINI_THOUGHT_SIGNATURES_SCOPE).await else {
        return;
    };
    let mut expired_keys: Vec<String> = Vec::new();
    let mut valid: Vec<(String, u64)> = Vec::new();

    for (k, v) in all {
        match parse_persisted_entry(&v) {
            Some((_, _, created_at, expires_at)) if expires_at.is_none_or(|exp| exp > now) => {
                valid.push((k, created_at));
            }
            _ => expired_keys.push(k),
        }
    }

    for k in expired_keys {
        let _ = db.kv_remove(GEMINI_THOUGHT_SIGNATURES_SCOPE, &k).await;
    }

    if valid.len() > max_entries {
        valid.sort_by_key(|v| std::cmp::Reverse(v.1));
        for (k, _) in valid.into_iter().skip(max_entries) {
            let _ = db.kv_remove(GEMINI_THOUGHT_SIGNATURES_SCOPE, &k).await;
        }
    }
}

async fn maybe_prune_persisted(db: &crate::db::Db) {
    let count = PRUNE_COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(1);
    if count % PRUNE_EVERY_N_WRITES != 0 {
        return;
    }
    prune_persisted_gemini_thought_signatures(db, MAX_PERSISTED_SIGNATURES, now_ms()).await;
}

async fn write_signature_keys_to_db(
    db: &crate::db::Db,
    keys: &[String],
    signature: &str,
    family: Option<&str>,
    now: u64,
) {
    let payload = json!({
        "signature": signature,
        "family": family,
        "createdAt": now,
        "expiresAt": now.saturating_add(PERSISTED_TTL_MS),
    });
    for k in keys {
        let _ = db
            .kv_set(GEMINI_THOUGHT_SIGNATURES_SCOPE, k, payload.clone())
            .await;
    }
    maybe_prune_persisted(db).await;
}

/// Hydrate non-expired persisted thought signatures from SQLite into `MEMORY_SIGNATURES`.
async fn hydrate_gemini_thought_signatures_from_db(db: &crate::db::Db, now: u64) -> usize {
    let Ok(all) = db.kv_get_all(GEMINI_THOUGHT_SIGNATURES_SCOPE).await else {
        return 0;
    };
    let mut expired_keys: Vec<String> = Vec::new();
    let mut valid: Vec<(String, String, Option<String>, u64, u64)> = Vec::new();

    for (k, v) in all {
        match parse_persisted_entry(&v) {
            Some((sig, family, created_at, expires_at))
                if expires_at.is_none_or(|exp| exp > now) =>
            {
                let mem_exp = match expires_at {
                    Some(exp) => exp.min(now.saturating_add(MEMORY_TTL_MS)),
                    None => now.saturating_add(MEMORY_TTL_MS),
                };
                valid.push((k, sig, family, created_at, mem_exp));
            }
            _ => expired_keys.push(k),
        }
    }

    for k in expired_keys {
        let _ = db.kv_remove(GEMINI_THOUGHT_SIGNATURES_SCOPE, &k).await;
    }

    // Keep newest entries when SQLite holds more than MAX_SIGNATURES.
    valid.sort_by_key(|a| a.3);
    let start = valid.len().saturating_sub(MAX_SIGNATURES);
    let to_load = valid.into_iter().skip(start);
    let mut loaded = 0usize;
    {
        let mut store = MEMORY_SIGNATURES.lock().unwrap_or_else(|e| e.into_inner());
        prune_memory_expired(&mut store, now);
        for (k, sig, family, _, mem_exp) in to_load {
            store.insert(
                k,
                SignatureEntry {
                    signature: sig,
                    family,
                    expires_at_ms: mem_exp,
                },
            );
            loaded += 1;
        }
        while store.len() > MAX_SIGNATURES {
            store.shift_remove_index(0);
        }
    }
    loaded
}

/// Lazily hydrate `MEMORY_SIGNATURES` once from SQLite and register `db` for write-through
/// persistence on future synchronous `store_gemini_thought_signature` calls.
pub async fn hydrate_gemini_thought_signatures(db: &crate::db::Db) {
    {
        let mut slot = PERSIST_DB.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(db.clone());
    }
    if THOUGHT_SIGNATURES_HYDRATED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let loaded = hydrate_gemini_thought_signatures_from_db(db, now_ms()).await;
    if loaded > 0 {
        tracing::debug!(
            loaded,
            "hydrated persisted Gemini thought signatures from SQLite"
        );
    }
}

/// Store a thought signature in RAM and persist it directly to SQLite KV (`gemini_thought_signatures`).
pub async fn persist_gemini_thought_signature(
    db: &crate::db::Db,
    tool_call_id: &str,
    signature: &str,
    session_id: Option<&str>,
    model: Option<&str>,
) {
    if tool_call_id.is_empty() || signature.is_empty() {
        return;
    }
    let now = now_ms();
    let family = signature_family(model);
    let keys = build_signature_keys(tool_call_id, session_id);
    insert_memory_keys(&keys, signature, family.clone(), now, MEMORY_TTL_MS);
    write_signature_keys_to_db(db, &keys, signature, family.as_deref(), now).await;
}

/// Update RAM immediately and spawn a non-blocking background SQLite write for a thought signature.
pub fn persist_gemini_thought_signature_async(
    db: crate::db::Db,
    tool_call_id: String,
    signature: String,
    session_id: Option<String>,
    model: Option<String>,
) {
    if tool_call_id.is_empty() || signature.is_empty() {
        return;
    }
    let now = now_ms();
    let family = signature_family(model.as_deref());
    let keys = build_signature_keys(&tool_call_id, session_id.as_deref());
    insert_memory_keys(&keys, &signature, family.clone(), now, MEMORY_TTL_MS);

    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn(async move {
            write_signature_keys_to_db(&db, &keys, &signature, family.as_deref(), now).await;
        });
    }
}

/// `storeGeminiThoughtSignature(toolCallId, signature, sessionId, model)`.
/// Updates the RAM cache synchronously and triggers async SQLite write-through when a DB is bound.
pub fn store_gemini_thought_signature(
    tool_call_id: &str,
    signature: &str,
    session_id: Option<&str>,
    model: Option<&str>,
) {
    if tool_call_id.is_empty() || signature.is_empty() {
        return;
    }
    let now = now_ms();
    let family = signature_family(model);
    let keys = build_signature_keys(tool_call_id, session_id);
    insert_memory_keys(&keys, signature, family.clone(), now, MEMORY_TTL_MS);

    let db_opt = PERSIST_DB.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(db) = db_opt {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let sig = signature.to_string();
            handle.spawn(async move {
                write_signature_keys_to_db(&db, &keys, &sig, family.as_deref(), now).await;
            });
        }
    }
}

/// Async retrieval: RAM first, then SQLite KV fallback with 7-day expiry enforcement
/// (`getGeminiThoughtSignature` in `thoughtSignatureStore.js:123-175`).
pub async fn get_gemini_thought_signature(
    db: &crate::db::Db,
    tool_call_id: &str,
    session_id: Option<&str>,
    model: Option<&str>,
) -> Option<String> {
    if tool_call_id.is_empty() {
        return None;
    }
    if let Some(hit) = get_gemini_thought_signature_sync(tool_call_id, session_id, model) {
        return Some(hit);
    }

    let family = signature_family(model);
    let now = now_ms();
    for key in build_signature_keys(tool_call_id, session_id) {
        let Ok(Some(row)) = db.kv_get(GEMINI_THOUGHT_SIGNATURES_SCOPE, &key).await else {
            continue;
        };
        let Some((sig, entry_family, _, expires_at)) = parse_persisted_entry(&row) else {
            continue;
        };
        if expires_at.is_some_and(|exp| exp <= now) {
            let _ = db.kv_remove(GEMINI_THOUGHT_SIGNATURES_SCOPE, &key).await;
            continue;
        }
        if !is_family_compatible(entry_family.as_deref(), family.as_deref()) {
            continue;
        }
        let mem_ttl = match expires_at {
            Some(exp) => exp.saturating_sub(now).min(MEMORY_TTL_MS),
            None => MEMORY_TTL_MS,
        };
        insert_memory_keys(std::slice::from_ref(&key), &sig, entry_family, now, mem_ttl);
        return Some(sig);
    }
    None
}

/// `getGeminiThoughtSignatureSync(toolCallId, sessionId, model)`.
pub fn get_gemini_thought_signature_sync(
    tool_call_id: &str,
    session_id: Option<&str>,
    model: Option<&str>,
) -> Option<String> {
    if tool_call_id.is_empty() {
        return None;
    }
    let now = now_ms();
    let family = signature_family(model);
    let mut store = MEMORY_SIGNATURES.lock().unwrap_or_else(|e| e.into_inner());
    prune_memory_expired(&mut store, now);

    if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
        let session_key = format!("{sid}:{tool_call_id}");
        if let Some(entry) = store.get(&session_key) {
            if entry.expires_at_ms > now
                && is_family_compatible(entry.family.as_deref(), family.as_deref())
            {
                return Some(entry.signature.clone());
            }
        }
    }

    if let Some(entry) = store.get(tool_call_id) {
        if entry.expires_at_ms > now
            && is_family_compatible(entry.family.as_deref(), family.as_deref())
        {
            return Some(entry.signature.clone());
        }
    }
    None
}

// ── Constants (`open-sse/translator/formats/gemini.js`) ──────────────────────

/// Unsupported JSON Schema constraints removed for Gemini / Antigravity.
pub const UNSUPPORTED_SCHEMA_CONSTRAINTS: &[&str] = &[
    "minLength",
    "maxLength",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "minItems",
    "maxItems",
    "format",
    "multipleOf",
    "uniqueItems",
    "contains",
    "unevaluatedProperties",
    "unevaluatedItems",
    "contentSchema",
    "prefixItems",
    "additionalItems",
    "default",
    "examples",
    "$schema",
    "$defs",
    "definitions",
    "const",
    "$ref",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
    "additionalProperties",
    "propertyNames",
    "patternProperties",
    "enumDescriptions",
    "anyOf",
    "oneOf",
    "allOf",
    "not",
    "dependencies",
    "dependentSchemas",
    "dependentRequired",
    "title",
    "optional",
    "~optional",
    "deprecated",
    "if",
    "then",
    "else",
    "contentMediaType",
    "contentEncoding",
    "cornerRadius",
    "fillColor",
    "fontFamily",
    "fontSize",
    "fontWeight",
    "gap",
    "padding",
    "strokeColor",
    "strokeThickness",
    "textColor",
    "errorMessage",
    "errorMessages",
    "x-errorMessage",
    "x-errorMessages",
    "markdownDescription",
    "x-intellij-html-description",
    "x-taplo-info",
    "x-taplo",
    "doNotSuggest",
    "suggestSortText",
    "minProperties",
    "maxProperties",
];

/// `DEFAULT_SAFETY_SETTINGS`.
pub fn default_safety_settings() -> Value {
    json!([
        { "category": "HARM_CATEGORY_HATE_SPEECH", "threshold": "OFF" },
        { "category": "HARM_CATEGORY_DANGEROUS_CONTENT", "threshold": "OFF" },
        { "category": "HARM_CATEGORY_SEXUALLY_EXPLICIT", "threshold": "OFF" },
        { "category": "HARM_CATEGORY_HARASSMENT", "threshold": "OFF" },
        { "category": "HARM_CATEGORY_CIVIC_INTEGRITY", "threshold": "OFF" }
    ])
}

fn remote_image_mime_type(raw_url: &str) -> &'static str {
    let Ok(parsed) = url::Url::parse(raw_url) else {
        return DEFAULT_IMAGE_MIME;
    };
    let pathname = parsed.path().to_ascii_lowercase();
    if pathname.ends_with(".jpg") || pathname.ends_with(".jpeg") {
        return "image/jpeg";
    }
    if pathname.ends_with(".webp") {
        return "image/webp";
    }
    if pathname.ends_with(".gif") {
        return "image/gif";
    }
    if pathname.ends_with(".bmp") {
        return "image/bmp";
    }
    DEFAULT_IMAGE_MIME
}

fn parse_data_url_prefix(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let comma_idx = rest.find(',')?;
    let mime_part = &rest[..comma_idx];
    let data = &rest[comma_idx + 1..];
    let mime_type = mime_part.split(';').next().unwrap_or("");
    Some((mime_type, data))
}

/// `convertOpenAIContentToParts(content)`.
pub fn convert_openai_content_to_parts(content: Option<&Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    match content {
        Some(Value::String(s)) => {
            parts.push(json!({ "text": s }));
        }
        Some(Value::Array(items)) => {
            for item in items {
                let item_type = item.get("type").and_then(Value::as_str);
                if item_type == Some(openai_block::TEXT) {
                    let mut p = Map::new();
                    if let Some(t) = item.get("text") {
                        p.insert("text".into(), t.clone());
                    }
                    parts.push(Value::Object(p));
                } else if item_type == Some(openai_block::IMAGE_URL) {
                    if let Some(url) = item
                        .get("image_url")
                        .and_then(|u| u.get("url"))
                        .and_then(Value::as_str)
                    {
                        if let Some((mime_type, data)) = parse_data_url_prefix(url) {
                            parts.push(json!({
                                "inlineData": { "mime_type": mime_type, "data": data }
                            }));
                        } else if url.starts_with("http://") || url.starts_with("https://") {
                            parts.push(json!({
                                "fileData": {
                                    "fileUri": url,
                                    "mimeType": remote_image_mime_type(url)
                                }
                            }));
                        }
                    }
                } else if item_type == Some(openai_block::INPUT_AUDIO) {
                    if let Some(data) = item
                        .get("input_audio")
                        .and_then(|a| a.get("data"))
                        .filter(|v| truthy(Some(v)))
                    {
                        let format = item
                            .get("input_audio")
                            .and_then(|a| a.get("format"))
                            .filter(|v| truthy(Some(v)))
                            .map(js_string)
                            .unwrap_or_else(|| "wav".to_string());
                        let mime_type = if format == "mp3" {
                            "audio/mpeg".to_string()
                        } else {
                            format!("audio/{format}")
                        };
                        parts.push(json!({
                            "inlineData": { "mime_type": mime_type, "data": data }
                        }));
                    }
                } else if item_type == Some(openai_block::AUDIO_URL) {
                    if let Some(url) = item
                        .get("audio_url")
                        .and_then(|a| a.get("url"))
                        .and_then(Value::as_str)
                    {
                        if let Some((mime_type, data)) = parse_data_url_prefix(url) {
                            parts.push(json!({
                                "inlineData": { "mime_type": mime_type, "data": data }
                            }));
                        }
                    }
                } else if item_type == Some(openai_block::FILE) {
                    if let Some(url) = item
                        .get("file")
                        .and_then(|f| f.get("file_data"))
                        .and_then(Value::as_str)
                    {
                        if let Some((mime_type, data)) = parse_data_url_prefix(url) {
                            parts.push(json!({
                                "inlineData": { "mime_type": mime_type, "data": data }
                            }));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    parts
}

/// `tryParseJSON(str)` (null fallback on parse error).
pub fn try_parse_json(value: &Value) -> Value {
    safe_parse_json(value, Value::Null)
}

/// `generateRequestId()`: `agent-${crypto.randomUUID()}`.
pub fn generate_request_id() -> String {
    format!("agent-{}", uuid::Uuid::new_v4())
}

/// `generateSessionId()`: `crypto.randomUUID() + Date.now().toString()`.
pub fn generate_session_id() -> String {
    format!("{}{}", uuid::Uuid::new_v4(), now_ms())
}

/// `generateProjectId()`: `${adj}-${noun}-${uuid.slice(0, 5)}`.
pub fn generate_project_id() -> String {
    const ADJECTIVES: [&str; 5] = ["useful", "bright", "swift", "calm", "bold"];
    const NOUNS: [&str; 5] = ["fuze", "wave", "spark", "flow", "core"];
    let mut rng = rand::rng();
    let adj = ADJECTIVES[rng.random_range(0..ADJECTIVES.len())];
    let noun = NOUNS[rng.random_range(0..NOUNS.len())];
    let uuid_str = uuid::Uuid::new_v4().to_string();
    let suffix = uuid_str.get(..5).unwrap_or(&uuid_str);
    format!("{adj}-{noun}-{suffix}")
}

// ── Schema cleaning (`cleanJSONSchemaForAntigravity`) ────────────────────────

fn is_gemini_schema_type(t: &str) -> bool {
    matches!(
        t,
        "string" | "number" | "integer" | "boolean" | "object" | "array"
    )
}

fn is_gemini_schema_field(k: &str) -> bool {
    matches!(
        k,
        "type"
            | "description"
            | "enum"
            | "items"
            | "properties"
            | "required"
            | "nullable"
            | "minimum"
            | "maximum"
            | "pattern"
            | "propertyOrdering"
    )
}

fn for_each_subschema(obj: &mut Map<String, Value>, visit: fn(&mut Map<String, Value>)) {
    if let Some(Value::Object(props)) = obj.get_mut("properties") {
        for val in props.values_mut() {
            if let Some(sub) = val.as_object_mut() {
                visit(sub);
            }
        }
    }
    if let Some(Value::Object(items)) = obj.get_mut("items") {
        visit(items);
    }
    for key in ["allOf", "anyOf", "oneOf", "prefixItems"] {
        if let Some(Value::Array(arr)) = obj.get_mut(key) {
            for item in arr.iter_mut() {
                if let Some(sub) = item.as_object_mut() {
                    visit(sub);
                }
            }
        }
    }
}

fn merge_all_of(obj: &mut Map<String, Value>) {
    if let Some(Value::Array(all_of)) = obj.shift_remove("allOf") {
        let mut merged_props: Option<Map<String, Value>> = None;
        let mut merged_req: Option<Vec<Value>> = None;

        for item in all_of {
            let Some(item_obj) = item.as_object() else {
                continue;
            };
            if let Some(Value::Object(props)) = item_obj.get("properties") {
                let target = merged_props.get_or_insert_with(Map::new);
                for (k, v) in props {
                    target.insert(k.clone(), v.clone());
                }
            }
            if let Some(Value::Array(reqs)) = item_obj.get("required") {
                let target = merged_req.get_or_insert_with(Vec::new);
                for req in reqs {
                    if !target.contains(req) {
                        target.push(req.clone());
                    }
                }
            }
        }

        if let Some(mp) = merged_props {
            let mut combined = obj
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (k, v) in mp {
                combined.insert(k, v);
            }
            obj.insert("properties".into(), Value::Object(combined));
        }
        if let Some(mr) = merged_req {
            let mut combined = obj
                .get("required")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            combined.extend(mr);
            obj.insert("required".into(), Value::Array(combined));
        }
    }

    for_each_subschema(obj, merge_all_of);
}

fn convert_prefix_items(obj: &mut Map<String, Value>) {
    let has_non_empty_prefix = obj
        .get("prefixItems")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if has_non_empty_prefix {
        if let Some(Value::Array(prefix_items)) = obj.shift_remove("prefixItems") {
            let variants: Vec<Value> = prefix_items
                .into_iter()
                .filter(|s| s.is_object() && s.get("type").and_then(Value::as_str) != Some("null"))
                .collect();
            let has_items = truthy(obj.get("items"));
            if !has_items && variants.len() == 1 {
                if let Some(single) = variants.into_iter().next() {
                    obj.insert("items".into(), single);
                }
            } else if !has_items && variants.len() > 1 {
                obj.insert("items".into(), json!({ "anyOf": variants }));
            }
        }
    }

    for_each_subschema(obj, convert_prefix_items);
}

fn select_best(items: &[&Map<String, Value>]) -> usize {
    let mut best_idx = 0usize;
    let mut best_score = -1i32;

    for (i, item) in items.iter().enumerate() {
        let mut score = 0i32;
        let t = item.get("type").and_then(Value::as_str);

        if t == Some("object") || truthy(item.get("properties")) {
            score = 3;
        } else if t == Some("array") || truthy(item.get("items")) {
            score = 2;
        } else if truthy(item.get("type")) && t != Some("null") {
            score = 1;
        }

        if score > best_score {
            best_score = score;
            best_idx = i;
        }
    }

    best_idx
}

fn flatten_any_of_one_of(obj: &mut Map<String, Value>) {
    for keyword in ["anyOf", "oneOf"] {
        let selected_opt: Option<Map<String, Value>> =
            obj.get(keyword).and_then(Value::as_array).and_then(|arr| {
                let non_null: Vec<&Map<String, Value>> = arr
                    .iter()
                    .filter_map(Value::as_object)
                    .filter(|s| s.get("type").and_then(Value::as_str) != Some("null"))
                    .collect();
                if non_null.is_empty() {
                    None
                } else {
                    let best = select_best(&non_null);
                    non_null.get(best).map(|m| (*m).clone())
                }
            });

        if let Some(selected) = selected_opt {
            obj.shift_remove(keyword);
            for (k, v) in selected {
                if k != "__proto__" {
                    obj.insert(k, v);
                }
            }
        }
    }

    for_each_subschema(obj, flatten_any_of_one_of);
}

fn flatten_type_arrays(obj: &mut Map<String, Value>) {
    if let Some(Value::Array(type_arr)) = obj.get("type") {
        let non_null: Vec<Value> = type_arr
            .iter()
            .filter(|t| t.as_str() != Some("null"))
            .cloned()
            .collect();
        let chosen = if non_null.is_empty() {
            Value::String("string".to_string())
        } else if non_null.len() == 1 {
            non_null[0].clone()
        } else {
            let has = |name: &str| non_null.iter().any(|t| t.as_str() == Some(name));
            let has_props = truthy(obj.get("properties"));
            let has_typed_items = obj
                .get("items")
                .and_then(Value::as_object)
                .is_some_and(|it| !it.is_empty() && truthy(it.get("type")));
            if has_props && has("object") {
                Value::String("object".to_string())
            } else if has_typed_items && has("array") {
                Value::String("array".to_string())
            } else if has("string") {
                Value::String("string".to_string())
            } else if has("number") {
                Value::String("number".to_string())
            } else if has("integer") {
                Value::String("integer".to_string())
            } else if has("boolean") {
                Value::String("boolean".to_string())
            } else {
                non_null[0].clone()
            }
        };
        obj.insert("type".into(), chosen);
    }

    for_each_subschema(obj, flatten_type_arrays);
}

fn finalize_gemini_schema(schema: &mut Map<String, Value>) {
    let enum_values: Option<Vec<Value>> = match schema.get("enum") {
        Some(Value::Array(arr)) => Some(arr.clone()),
        _ => schema.get("const").map(|c| vec![c.clone()]),
    };

    let raw_type = schema
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_default();
    let empty = schema.keys().all(|k| !is_gemini_schema_field(k));

    let resolved_type = if is_gemini_schema_type(&raw_type) {
        raw_type
    } else if schema.get("properties").is_some_and(Value::is_object) {
        "object".to_string()
    } else if schema.get("items").is_some_and(Value::is_object) {
        "array".to_string()
    } else if enum_values.is_some() {
        "string".to_string()
    } else if empty {
        "object".to_string()
    } else {
        "string".to_string()
    };

    schema.insert("type".into(), Value::String(resolved_type.clone()));

    let keys_to_remove: Vec<String> = schema
        .keys()
        .filter(|k| !is_gemini_schema_field(k))
        .cloned()
        .collect();
    for k in keys_to_remove {
        schema.shift_remove(&k);
    }

    if !schema.get("description").is_some_and(Value::is_string) {
        schema.shift_remove("description");
    }
    if !schema.get("nullable").is_some_and(Value::is_boolean) {
        schema.shift_remove("nullable");
    }

    if resolved_type == "string" {
        if let Some(ev) = enum_values.filter(|v| !v.is_empty()) {
            let mapped: Vec<Value> = ev.iter().map(|v| Value::String(js_string(v))).collect();
            schema.insert("enum".into(), Value::Array(mapped));
        } else {
            schema.shift_remove("enum");
        }
    } else {
        schema.shift_remove("enum");
    }

    if resolved_type != "string" || !schema.get("pattern").is_some_and(Value::is_string) {
        schema.shift_remove("pattern");
    }

    let is_numeric_type = resolved_type == "number" || resolved_type == "integer";
    if !is_numeric_type
        || !schema
            .get("minimum")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
    {
        schema.shift_remove("minimum");
    }
    if !is_numeric_type
        || !schema
            .get("maximum")
            .and_then(Value::as_f64)
            .is_some_and(f64::is_finite)
    {
        schema.shift_remove("maximum");
    }

    if resolved_type == "array" {
        let has_non_empty_items = schema
            .get("items")
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty());
        if !has_non_empty_items {
            schema.insert("items".into(), json!({ "type": "string" }));
        }
        if let Some(Value::Object(items_obj)) = schema.get_mut("items") {
            finalize_gemini_schema(items_obj);
        }
    } else {
        schema.shift_remove("items");
    }

    if resolved_type != "object" {
        schema.shift_remove("properties");
        schema.shift_remove("required");
        schema.shift_remove("propertyOrdering");
        return;
    }

    let prop_names: IndexSet<String> =
        if let Some(Value::Object(props)) = schema.get_mut("properties") {
            let mut names = IndexSet::with_capacity(props.len());
            for (name, child) in props.iter_mut() {
                names.insert(name.clone());
                if let Some(child_obj) = child.as_object_mut() {
                    finalize_gemini_schema(child_obj);
                } else {
                    *child = json!({ "type": "string" });
                }
            }
            names
        } else {
            IndexSet::new()
        };

    if prop_names.is_empty() {
        schema.insert(
            "properties".into(),
            json!({
                "reason": {
                    "type": "string",
                    "description": "Brief explanation of why you are calling this tool"
                }
            }),
        );
        schema.insert("required".into(), json!(["reason"]));
        schema.shift_remove("propertyOrdering");
        return;
    }

    for field in ["required", "propertyOrdering"] {
        let valid: Vec<Value> = if let Some(Value::Array(names)) = schema.get(field) {
            let mut seen = IndexSet::new();
            for item in names {
                if let Some(s) = item.as_str() {
                    if prop_names.contains(s) {
                        seen.insert(s.to_string());
                    }
                }
            }
            seen.into_iter().map(Value::String).collect()
        } else {
            Vec::new()
        };

        if !valid.is_empty() {
            schema.insert(field.into(), Value::Array(valid));
        } else {
            schema.shift_remove(field);
        }
    }
}

/// `cleanJSONSchemaForAntigravity(schema)`.
pub fn clean_json_schema_for_antigravity(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        merge_all_of(obj);
        convert_prefix_items(obj);
        flatten_any_of_one_of(obj);
        flatten_type_arrays(obj);
        finalize_gemini_schema(obj);
    }
    schema
}

// ── FunctionResponse `$ref` sanitization & contents normalization ────────────

/// Recursively rename reserved `$ref` keys to `_ref` inside tool-result payloads.
pub fn sanitize_function_response_payload(value: &Value) -> Value {
    match value {
        Value::Array(arr) => {
            Value::Array(arr.iter().map(sanitize_function_response_payload).collect())
        }
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let out_key = if k == "$ref" {
                    "_ref".to_string()
                } else {
                    k.clone()
                };
                out.insert(out_key, sanitize_function_response_payload(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn sanitize_function_response_part(part: Value) -> Value {
    let needs_sanitize = part
        .get("functionResponse")
        .and_then(|fr| fr.get("response"))
        .is_some_and(|r| r.is_object() || r.is_array());
    if !needs_sanitize {
        return part;
    }
    let mut part_obj = match part {
        Value::Object(m) => m,
        other => return other,
    };
    if let Some(Value::Object(fr_obj)) = part_obj.get_mut("functionResponse") {
        if let Some(resp) = fr_obj.get("response") {
            let sanitized = sanitize_function_response_payload(resp);
            fr_obj.insert("response".into(), sanitized);
        }
    }
    Value::Object(part_obj)
}

fn is_non_empty_part(p: &Value) -> bool {
    match p {
        Value::Object(m) => !m.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::String(s) => !s.is_empty(),
        _ => false,
    }
}

fn move_function_responses_last(parts: Vec<Value>) -> Vec<Value> {
    let has_fr = parts.iter().any(|p| truthy(p.get("functionResponse")));
    if !has_fr {
        return parts;
    }
    let mut other = Vec::with_capacity(parts.len());
    let mut responses = Vec::new();
    for p in parts {
        if truthy(p.get("functionResponse")) {
            responses.push(p);
        } else {
            other.push(p);
        }
    }
    other.extend(responses);
    other
}

/// `normalizeGeminiContents(contents, model)`:
/// Merge adjacent same-role turns, strip empty parts, sanitize `$ref` keys,
/// and ensure initial and terminal user turns.
pub fn normalize_gemini_contents(contents: Vec<Value>, model: Option<&str>) -> Vec<Value> {
    let fr_last = model.is_some_and(is_gemini4_model);
    let mut out: Vec<Value> = Vec::new();

    for c in contents {
        let Some(c_obj) = c.as_object() else {
            continue;
        };
        if !truthy(c_obj.get("role")) {
            continue;
        }
        let Some(Value::Array(raw_parts)) = c_obj.get("parts") else {
            continue;
        };

        let parts: Vec<Value> = raw_parts
            .iter()
            .filter(|p| is_non_empty_part(p))
            .cloned()
            .map(sanitize_function_response_part)
            .collect();
        if parts.is_empty() {
            continue;
        }

        let same_role = out
            .last()
            .and_then(|last| last.get("role"))
            .is_some_and(|r| r == c_obj.get("role").unwrap_or(&Value::Null));

        if same_role {
            if let Some(Value::Array(last_parts)) =
                out.last_mut().and_then(|last| last.get_mut("parts"))
            {
                last_parts.extend(parts);
                if fr_last {
                    let taken = std::mem::take(last_parts);
                    *last_parts = move_function_responses_last(taken);
                }
            }
        } else {
            let mut next = c_obj.clone();
            next.insert("parts".into(), Value::Array(parts));
            out.push(Value::Object(next));
        }
    }

    if let Some(first) = out.first() {
        if first.get("role").and_then(Value::as_str) != Some("user") {
            out.insert(0, json!({ "role": "user", "parts": [{ "text": "..." }] }));
        }
    }

    if let Some(last) = out.last() {
        if last.get("role").and_then(Value::as_str) == Some("model") {
            let fn_calls: Vec<&Value> = last
                .get("parts")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter(|p| truthy(p.get("functionCall")))
                        .collect()
                })
                .unwrap_or_default();

            if !fn_calls.is_empty() {
                let responses: Vec<Value> = fn_calls
                    .into_iter()
                    .map(|p| {
                        let call = p.get("functionCall");
                        let name = call
                            .and_then(|c| c.get("name"))
                            .filter(|v| truthy(Some(v)))
                            .cloned()
                            .unwrap_or_else(|| Value::String("tool".to_string()));
                        let mut fr = Map::new();
                        fr.insert("name".into(), name);
                        fr.insert("response".into(), json!({ "result": "Continue." }));
                        if let Some(id) = call.and_then(|c| c.get("id")).filter(|v| truthy(Some(v)))
                        {
                            fr.insert("id".into(), id.clone());
                        }
                        json!({ "functionResponse": fr })
                    })
                    .collect();
                out.push(json!({ "role": "user", "parts": responses }));
            } else {
                out.push(json!({ "role": "user", "parts": [{ "text": "Continue." }] }));
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_cleaner_handles_all_of_any_of_and_unknown_keywords() {
        let schema = json!({
            "type": "array",
            "items": {
                "anyOf": [
                    { "type": "null" },
                    {
                        "allOf": [
                            { "properties": { "first": { "description": "Inferred scalar" } }, "required": ["first", "missing"] },
                            { "properties": { "second": { "type": "string", "required": ["invalid"] } } }
                        ]
                    }
                ]
            },
            "required": "invalid"
        });
        assert_eq!(
            clean_json_schema_for_antigravity(schema),
            json!({
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "first": { "description": "Inferred scalar", "type": "string" },
                        "second": { "type": "string" }
                    },
                    "required": ["first"]
                }
            })
        );
    }

    #[test]
    fn schema_cleaner_strips_items_on_non_array_and_defaults_empty_items() {
        let schema = json!({
            "type": "object",
            "properties": {
                "source_paths": {
                    "type": "array",
                    "items": {
                        "type": ["null", "boolean", "object", "array", "number", "string"],
                        "items": {}
                    },
                    "description": "File paths"
                },
                "tags": {
                    "type": "array",
                    "items": {}
                }
            }
        });
        let cleaned = clean_json_schema_for_antigravity(schema);
        assert_eq!(
            cleaned["properties"]["source_paths"]["items"],
            json!({ "type": "string" })
        );
        assert_eq!(
            cleaned["properties"]["tags"]["items"],
            json!({ "type": "string" })
        );
    }

    #[test]
    fn schema_cleaner_adds_reason_placeholder_for_empty_object() {
        let cleaned = clean_json_schema_for_antigravity(json!({ "type": "object" }));
        assert_eq!(cleaned["required"], json!(["reason"]));
        assert_eq!(cleaned["properties"]["reason"]["type"], json!("string"));
    }

    #[test]
    fn normalize_contents_terminal_guards_and_ref_sanitization() {
        let contents = vec![
            json!({ "role": "model", "parts": [{ "text": "prefill" }] }),
            json!({
                "role": "user",
                "parts": [{
                    "functionResponse": {
                        "id": "c1",
                        "name": "webfetch",
                        "response": { "result": { "$ref": "#/$defs/A" } }
                    }
                }]
            }),
            json!({
                "role": "model",
                "parts": [{ "functionCall": { "id": "c2", "name": "search" } }]
            }),
        ];
        let out = normalize_gemini_contents(contents, None);
        assert_eq!(out.len(), 5);
        assert_eq!(
            out[0],
            json!({ "role": "user", "parts": [{ "text": "..." }] })
        );
        assert_eq!(
            out[2]["parts"][0]["functionResponse"]["response"]["result"]["_ref"],
            json!("#/$defs/A")
        );
        assert_eq!(
            out[4],
            json!({
                "role": "user",
                "parts": [{
                    "functionResponse": {
                        "name": "search",
                        "response": { "result": "Continue." },
                        "id": "c2"
                    }
                }]
            })
        );
    }

    #[test]
    fn normalize_contents_gemini4_moves_function_responses_last() {
        let contents = vec![
            json!({ "role": "user", "parts": [{ "functionResponse": { "name": "a", "response": {} } }] }),
            json!({ "role": "user", "parts": [{ "text": "follow up" }] }),
        ];
        let out = normalize_gemini_contents(contents, Some("gemini-4-hydrogen"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["parts"][0], json!({ "text": "follow up" }));
        assert!(out[0]["parts"][1].get("functionResponse").is_some());
    }

    #[test]
    fn thought_signature_family_isolation() {
        let claude_call = "unit_test_claude_call_iso_1";
        let gemini_call = "unit_test_gemini_call_iso_1";
        store_gemini_thought_signature(
            claude_call,
            "CLAUDE_SIG",
            Some("sess"),
            Some("claude-opus-4-6-thinking"),
        );
        store_gemini_thought_signature(
            gemini_call,
            "GEMINI_SIG",
            Some("sess"),
            Some("gemini-3.8-flash-tiered"),
        );
        assert_eq!(
            get_gemini_thought_signature_sync(claude_call, Some("sess"), Some("gemini-3.8-flash")),
            None
        );
        assert_eq!(
            get_gemini_thought_signature_sync(claude_call, Some("sess"), Some("claude-sonnet-4-6")),
            Some("CLAUDE_SIG".to_string())
        );
        assert_eq!(
            get_gemini_thought_signature_sync(gemini_call, Some("sess"), Some("gemini-3.7-flash")),
            Some("GEMINI_SIG".to_string())
        );
        assert_eq!(
            get_gemini_thought_signature_sync(gemini_call, None, Some("claude-sonnet-4-6")),
            None
        );
    }

    #[tokio::test]
    async fn thought_signature_sqlite_persistence_hydration_and_seven_day_ttl() {
        let db = crate::db::Db::open_in_memory().unwrap();
        let valid_id = "sqlite_persist_call_valid_1";
        let expired_id = "sqlite_persist_call_expired_1";
        let sess = "sess_sqlite_1";

        // 1. Persist valid signature to RAM + SQLite
        persist_gemini_thought_signature(
            &db,
            valid_id,
            "PERSISTED_GEMINI_SIG_ABC",
            Some(sess),
            Some("gemini-2.5-pro"),
        )
        .await;

        // 2. Insert an already-expired (> 7 days old) entry directly into SQLite KV
        let now = now_ms();
        let expired_at = now.saturating_sub(PERSISTED_TTL_MS + 1000);
        db.kv_set(
            GEMINI_THOUGHT_SIGNATURES_SCOPE,
            expired_id,
            json!({
                "signature": "EXPIRED_SIG_OLD",
                "family": "gemini",
                "createdAt": expired_at.saturating_sub(1000),
                "expiresAt": expired_at,
            }),
        )
        .await
        .unwrap();

        // 3. Evict only our test keys from RAM to simulate a cold restart without disturbing sibling tests
        {
            let mut store = MEMORY_SIGNATURES.lock().unwrap();
            store.shift_remove(&format!("{sess}:{valid_id}"));
            store.shift_remove(valid_id);
            store.shift_remove(expired_id);
        }
        assert_eq!(
            get_gemini_thought_signature_sync(valid_id, Some(sess), Some("gemini-2.5-pro")),
            None
        );

        // 4. Hydrate from SQLite: valid entry reloads into RAM, expired entry is purged from SQLite
        let loaded = hydrate_gemini_thought_signatures_from_db(&db, now_ms()).await;
        assert!(
            loaded >= 2,
            "expected session+bare keys loaded, got {loaded}"
        );
        assert_eq!(
            get_gemini_thought_signature_sync(valid_id, Some(sess), Some("gemini-2.5-pro")),
            Some("PERSISTED_GEMINI_SIG_ABC".to_string())
        );
        // Cross-family lookup still rejected after hydration
        assert_eq!(
            get_gemini_thought_signature_sync(valid_id, Some(sess), Some("claude-sonnet-4-6")),
            None
        );
        // Expired entry must NOT load and must be deleted from SQLite KV
        assert_eq!(
            get_gemini_thought_signature_sync(expired_id, None, Some("gemini-2.5-pro")),
            None
        );
        assert_eq!(
            db.kv_get(GEMINI_THOUGHT_SIGNATURES_SCOPE, expired_id)
                .await
                .unwrap(),
            None
        );

        // 5. Cold RAM fallback via async `get_gemini_thought_signature` repopulates RAM
        {
            let mut store = MEMORY_SIGNATURES.lock().unwrap();
            store.shift_remove(&format!("{sess}:{valid_id}"));
            store.shift_remove(valid_id);
        }
        let fetched =
            get_gemini_thought_signature(&db, valid_id, Some(sess), Some("gemini-2.5-pro")).await;
        assert_eq!(fetched.as_deref(), Some("PERSISTED_GEMINI_SIG_ABC"));
        assert_eq!(
            get_gemini_thought_signature_sync(valid_id, Some(sess), Some("gemini-2.5-pro")),
            Some("PERSISTED_GEMINI_SIG_ABC".to_string())
        );
    }
}

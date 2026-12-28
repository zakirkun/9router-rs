//! In-memory store for signed Claude thinking blocks and seen signatures
//! (reference: `open-sse/services/claudeThinkingStore.js`).

use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

const TTL_MS: i64 = 1000 * 60 * 60;
const MAX_ENTRIES: usize = 1000;
const MAX_ENTRY_CHARS: usize = 2 * 1024 * 1024;
const MAX_TOTAL_CHARS: usize = 64 * 1024 * 1024;

const SEEN_TTL_MS: i64 = 1000 * 60 * 60 * 12;
const MAX_SEEN: usize = 50_000;

static SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\s*(\([^()]*\)|\[[^\[\]]*\])\s*$").ok());
static DATE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"-\d{8}$").ok());

#[derive(Debug, Clone)]
pub struct StoredSegment {
    pub tool_use_id: String,
    pub blocks: Vec<Value>,
}

#[derive(Debug, Clone)]
struct Entry {
    key: String,
    segments: Vec<StoredSegment>,
    size: usize,
    expires_at: i64,
}

#[derive(Default)]
struct Store {
    entries: IndexMap<String, Entry>,
    seen_signatures: IndexMap<String, i64>,
    total_chars: usize,
}

static STORE: LazyLock<Mutex<Store>> = LazyLock::new(|| Mutex::new(Store::default()));

/// SQLite write-through handle, bound on the first request that carries a Claude body.
static PERSIST_DB: LazyLock<Mutex<Option<crate::db::Db>>> = LazyLock::new(|| Mutex::new(None));
static HYDRATED: AtomicBool = AtomicBool::new(false);

/// `thinkingCache.kind` for stored Claude turns.
pub const THINKING_KIND: &str = "claude-turn";

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn normalize_model(model: &str) -> String {
    let trimmed = model.trim().to_ascii_lowercase();
    let leaf = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let step1 = match SUFFIX_RE.as_ref() {
        Some(re) => re.replace(leaf, "").into_owned(),
        None => leaf.to_string(),
    };
    match DATE_RE.as_ref() {
        Some(re) => re.replace(&step1, "").into_owned(),
        None => step1,
    }
}

fn binding_key(
    provider: Option<&str>,
    model: Option<&str>,
    connection_id: Option<&str>,
) -> Option<String> {
    let provider = provider.filter(|s| !s.is_empty())?;
    let m = normalize_model(model?);
    if m.is_empty() {
        return None;
    }
    let conn = connection_id.filter(|s| !s.is_empty())?;
    Some(format!("{provider}\0{m}\0{conn}"))
}

fn block_size(block: &Value) -> usize {
    if block.get("type").and_then(Value::as_str) == Some("thinking") {
        let t = block
            .get("thinking")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        let s = block
            .get("signature")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0);
        t + s
    } else {
        block
            .get("data")
            .and_then(Value::as_str)
            .map(str::len)
            .unwrap_or(0)
    }
}

fn replayable_block(block: &Value) -> Option<Value> {
    match block.get("type").and_then(Value::as_str) {
        Some("thinking") => {
            let sig = block.get("signature").and_then(Value::as_str)?;
            if sig.is_empty() {
                return None;
            }
            let thinking = block.get("thinking").and_then(Value::as_str).unwrap_or("");
            let mut m = Map::new();
            m.insert("type".into(), json!("thinking"));
            m.insert("thinking".into(), Value::String(thinking.to_string()));
            m.insert("signature".into(), Value::String(sig.to_string()));
            Some(Value::Object(m))
        }
        Some("redacted_thinking") => {
            let data = block.get("data").and_then(Value::as_str)?;
            if data.is_empty() {
                return None;
            }
            let mut m = Map::new();
            m.insert("type".into(), json!("redacted_thinking"));
            m.insert("data".into(), Value::String(data.to_string()));
            Some(Value::Object(m))
        }
        _ => None,
    }
}

fn collect_segments(content: &[Value]) -> Option<(Vec<StoredSegment>, usize)> {
    let mut segments = Vec::new();
    let mut pending = Vec::new();
    let mut size = 0usize;
    for block in content {
        match block.get("type").and_then(Value::as_str) {
            Some("thinking") | Some("redacted_thinking") => {
                let replayable = replayable_block(block)?;
                size += block_size(&replayable);
                pending.push(replayable);
            }
            Some("tool_use") => {
                if let Some(id) = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    segments.push(StoredSegment {
                        tool_use_id: id.to_string(),
                        blocks: std::mem::take(&mut pending),
                    });
                }
            }
            _ => {}
        }
    }
    if segments.is_empty() || !pending.is_empty() || size == 0 || size > MAX_ENTRY_CHARS {
        return None;
    }
    Some((segments, size))
}

impl Store {
    fn delete_key(&mut self, key: &str) {
        if let Some(entry) = self.entries.shift_remove(key) {
            self.total_chars = self.total_chars.saturating_sub(entry.size);
        }
    }

    fn prune(&mut self, now: i64) {
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            self.delete_key(&k);
        }
        while self.entries.len() > MAX_ENTRIES || self.total_chars > MAX_TOTAL_CHARS {
            let Some(oldest) = self.entries.keys().next().cloned() else {
                break;
            };
            self.delete_key(&oldest);
        }
    }
}

fn seen_key(
    provider: Option<&str>,
    model: Option<&str>,
    signature: Option<&str>,
) -> Option<String> {
    let provider = provider.filter(|s| !s.is_empty())?;
    let m = normalize_model(model?);
    if m.is_empty() {
        return None;
    }
    let sig = signature.filter(|s| !s.is_empty())?;
    let digest = hex::encode(Sha256::digest(sig.as_bytes()));
    Some(format!("{provider}\0{m}\0{digest}"))
}

pub fn store_claude_thinking(
    content: &[Value],
    provider: Option<&str>,
    model: Option<&str>,
    connection_id: Option<&str>,
) -> bool {
    let Some(key) = binding_key(provider, model, connection_id) else {
        return false;
    };
    let Some((segments, size)) = collect_segments(content) else {
        return false;
    };
    let now = now_ms();
    let Ok(mut store) = STORE.lock() else {
        return false;
    };
    for seg in &segments {
        store.delete_key(&seg.tool_use_id);
        store.entries.insert(
            seg.tool_use_id.clone(),
            Entry {
                key: key.clone(),
                segments: segments.clone(),
                size,
                expires_at: now + TTL_MS,
            },
        );
        store.total_chars += size;
    }
    store.prune(now);
    let persisted: Vec<(String, Value)> = segments
        .iter()
        .map(|seg| (seg.tool_use_id.clone(), persisted_value(&key, &segments)))
        .collect();
    drop(store);
    spawn_persist(persisted);
    true
}

/// Fire-and-forget SQLite write-through (`writeThinking(changes)` in `thinkingRepo.js`).
fn spawn_persist(changes: Vec<(String, Value)>) {
    if changes.is_empty() {
        return;
    }
    let Some(db) = PERSIST_DB.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let changes = changes
            .into_iter()
            .map(|(id, value)| (THINKING_KIND.to_string(), id, Some(value)))
            .collect();
        db.thinking_write(changes).await;
    });
}

fn spawn_forget(ids: Vec<String>) {
    if ids.is_empty() {
        return;
    }
    let Some(db) = PERSIST_DB.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let changes = ids
            .into_iter()
            .map(|id| (THINKING_KIND.to_string(), id, None))
            .collect();
        db.thinking_write(changes).await;
    });
}

/// Hydrate the RAM cache from `thinkingCache` once per process and bind `db` for
/// write-through persistence (`hydrate` side of `thinkingRepo.js` + `claudeThinkingStore.js`).
pub async fn hydrate_claude_thinking(db: &crate::db::Db) {
    {
        let mut slot = PERSIST_DB.lock().unwrap_or_else(|e| e.into_inner());
        *slot = Some(db.clone());
    }
    if HYDRATED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let now = now_ms();
    let rows = db.thinking_load(THINKING_KIND).await;
    let loaded = rows.len();
    if loaded > 0 {
        let Ok(mut store) = STORE.lock() else {
            return;
        };
        for (value, expires_at) in rows {
            let Some(entry) = persisted_entry(&value, expires_at, now) else {
                continue;
            };
            for seg in &entry.segments {
                store.entries.shift_remove(&seg.tool_use_id);
                store.entries.insert(seg.tool_use_id.clone(), entry.clone());
            }
            store.total_chars = store.total_chars.saturating_add(entry.size);
        }
        store.prune(now);
        tracing::debug!(
            loaded,
            "hydrated persisted Claude thinking blocks from SQLite"
        );
    }
}

/// Decode one persisted `{ key, segments: [{ toolUseId, blocks }] }` row back into an `Entry`.
fn persisted_entry(value: &Value, expires_at: i64, now: i64) -> Option<Entry> {
    let key = value.get("key").and_then(Value::as_str)?.to_string();
    let mut segments = Vec::new();
    let mut size = 0usize;
    for seg in value.get("segments").and_then(Value::as_array)? {
        let tool_use_id = seg.get("toolUseId").and_then(Value::as_str)?;
        if tool_use_id.is_empty() {
            return None;
        }
        let blocks = seg.get("blocks").and_then(Value::as_array)?.clone();
        for block in &blocks {
            size += block_size(block);
        }
        segments.push(StoredSegment {
            tool_use_id: tool_use_id.to_string(),
            blocks,
        });
    }
    if segments.is_empty() || size == 0 {
        return None;
    }
    Some(Entry {
        key,
        segments,
        size,
        expires_at: expires_at.min(now.saturating_add(TTL_MS)),
    })
}

/// JSON shape written to `thinkingCache` for one tool-use id.
fn persisted_value(key: &str, segments: &[StoredSegment]) -> Value {
    let segs: Vec<Value> = segments
        .iter()
        .map(|seg| {
            json!({
                "toolUseId": seg.tool_use_id,
                "blocks": seg.blocks,
            })
        })
        .collect();
    json!({ "key": key, "segments": segs })
}

pub fn restore_claude_thinking(
    tool_use_ids: &[String],
    provider: Option<&str>,
    model: Option<&str>,
    connection_id: Option<&str>,
) -> Option<Vec<StoredSegment>> {
    let key = binding_key(provider, model, connection_id)?;
    if tool_use_ids.is_empty() {
        return None;
    }
    let now = now_ms();
    let Ok(mut store) = STORE.lock() else {
        return None;
    };
    store.prune(now);
    for id in tool_use_ids {
        if let Some(entry) = store.entries.get(id) {
            if entry.key != key {
                return None;
            }
            return Some(entry.segments.clone());
        }
    }
    None
}

pub fn forget_claude_thinking(tool_use_ids: &[String]) {
    let Ok(mut store) = STORE.lock() else {
        return;
    };
    let mut doomed = HashSet::new();
    for id in tool_use_ids {
        if let Some(entry) = store.entries.get(id) {
            for seg in &entry.segments {
                doomed.insert(seg.tool_use_id.clone());
            }
        }
    }
    for id in &doomed {
        store.delete_key(id);
    }
    let doomed: Vec<String> = doomed.into_iter().collect();
    drop(store);
    spawn_forget(doomed);
}

pub fn remember_claude_signatures(content: &[Value], provider: Option<&str>, model: Option<&str>) {
    let now = now_ms();
    let Ok(mut store) = STORE.lock() else {
        return;
    };
    for block in content {
        if block.get("type").and_then(Value::as_str) != Some("thinking") {
            continue;
        }
        let Some(key) = seen_key(
            provider,
            model,
            block.get("signature").and_then(Value::as_str),
        ) else {
            continue;
        };
        store.seen_signatures.shift_remove(&key);
        store.seen_signatures.insert(key, now + SEEN_TTL_MS);
    }
    let mut to_remove = Vec::new();
    let total = store.seen_signatures.len();
    for (idx, (k, &exp)) in store.seen_signatures.iter().enumerate() {
        if exp > now && total - idx <= MAX_SEEN {
            break;
        }
        to_remove.push(k.clone());
    }
    for k in to_remove {
        store.seen_signatures.shift_remove(&k);
    }
}

pub fn is_known_claude_signature(
    signature: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
) -> bool {
    let Some(key) = seen_key(provider, model, signature) else {
        return false;
    };
    let Ok(store) = STORE.lock() else {
        return false;
    };
    store
        .seen_signatures
        .get(&key)
        .is_some_and(|&exp| exp > now_ms())
}

static THINKING_REJECTED_SIG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r#"(?i)invalid\s+[`'"]?signature[`'"]?\s+in\s+[`'"]?thinking[`'"]?\s+block"#).ok()
});
static THINKING_REJECTED_MOD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)thinking[`'"]?\s+or\s+[`'"]?redacted_thinking[`'"]?\s+blocks\s+in\s+the\s+latest\s+assistant\s+message\s+cannot\s+be\s+modified"#,
    )
    .ok()
});

fn stored_owner(store: &Store, block: &Value) -> Option<String> {
    let replayable = replayable_block(block)?;
    let rtype = replayable.get("type").and_then(Value::as_str);
    for (tool_use_id, entry) in &store.entries {
        let matched = entry.segments.iter().any(|seg| {
            seg.blocks.iter().any(|b| {
                if b.get("type").and_then(Value::as_str) != rtype {
                    return false;
                }
                if rtype == Some("thinking") {
                    b.get("signature") == replayable.get("signature")
                } else {
                    b.get("data") == replayable.get("data")
                }
            })
        });
        if matched {
            return Some(tool_use_id.clone());
        }
    }
    None
}

/// Safety net (`buildThinkingRecoveryBody`): when Anthropic returns HTTP 400 rejecting a
/// thinking block that this store restored, forget it and return a copy of `body` without the
/// restored blocks so the caller can resend once.
pub fn build_thinking_recovery_body(error_text: &str, body: &Value) -> Option<Value> {
    let is_thinking_err = THINKING_REJECTED_SIG_RE
        .as_ref()
        .is_some_and(|re| re.is_match(error_text))
        || THINKING_REJECTED_MOD_RE
            .as_ref()
            .is_some_and(|re| re.is_match(error_text));
    if !is_thinking_err {
        return None;
    }
    let messages = body.get("messages").and_then(Value::as_array)?;
    let (new_messages, owners) = {
        let store = STORE.lock().ok()?;
        if store.entries.is_empty() {
            return None;
        }
        let mut owners: Vec<String> = Vec::new();
        let mut next_msgs: Vec<Value> = Vec::with_capacity(messages.len());
        for msg in messages {
            if msg.get("role").and_then(Value::as_str) != Some("assistant") {
                next_msgs.push(msg.clone());
                continue;
            }
            let Some(content) = msg.get("content").and_then(Value::as_array) else {
                next_msgs.push(msg.clone());
                continue;
            };
            let mut filtered = Vec::with_capacity(content.len());
            for block in content {
                let btype = block.get("type").and_then(Value::as_str);
                if matches!(btype, Some("thinking" | "redacted_thinking")) {
                    if let Some(owner) = stored_owner(&store, block) {
                        owners.push(owner);
                        continue;
                    }
                }
                filtered.push(block.clone());
            }
            if filtered.len() == content.len() {
                next_msgs.push(msg.clone());
            } else {
                let mut m = msg.clone();
                if let Some(obj) = m.as_object_mut() {
                    obj.insert("content".into(), Value::Array(filtered));
                }
                next_msgs.push(m);
            }
        }
        (next_msgs, owners)
    };
    if owners.is_empty() {
        return None;
    }
    forget_claude_thinking(&owners);
    let mut recovered = body.clone();
    if let Some(obj) = recovered.as_object_mut() {
        obj.insert("messages".into(), Value::Array(new_messages));
    }
    Some(recovered)
}

#[cfg(test)]
pub fn clear_claude_thinking_store() {
    if let Ok(mut store) = STORE.lock() {
        store.entries.clear();
        store.seen_signatures.clear();
        store.total_chars = 0;
    }
    if let Ok(mut slot) = PERSIST_DB.lock() {
        *slot = None;
    }
    HYDRATED.store(false, Ordering::Release);
}

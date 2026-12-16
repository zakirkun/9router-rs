//! Session identity helpers (reference: `open-sse/utils/sessionManager.js`).
//!
//! Pure/in-memory TTL-bounded maps protected by `std::sync::Mutex` for short
//! synchronous critical sections (never held across `.await`).
//!
//! OWNER: translator agent "pipeline".

use crate::formats::Format;
use crate::translator::concerns::js_string;
use crate::types::{Credentials, RawHeaders};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// `MEMORY_CONFIG.sessionTtlMs` (2 hours).
const SESSION_TTL_MS: u64 = 2 * 60 * 60 * 1000;
const MAX_SESSIONS: usize = 1000;
const MAX_ASSISTANT_SESSIONS: usize = 5000;
const MAX_CONTINUATION_SESSIONS: usize = 5000;
const ASSISTANT_MIN_LEN: usize = 50;
const ASSISTANT_CAP_LEN: usize = 50;

const SESSION_HEADER_KEYS: &[&str] = &[
    "x-session-id",
    "session-id",
    "session_id",
    "x-amp-thread-id",
];
const CLAUDE_CODE_SESSION_HEADER: &str = "x-claude-code-session-id";

#[derive(Debug, Clone)]
struct TimedEntry {
    id: String,
    last_used_ms: u64,
}

static RUNTIME_SESSION_STORE: LazyLock<Mutex<IndexMap<String, TimedEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static ASSISTANT_SESSION_STORE: LazyLock<Mutex<IndexMap<String, TimedEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static CONTINUATION_STORE: LazyLock<Mutex<IndexMap<String, TimedEntry>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn evict_expired(store: &mut IndexMap<String, TimedEntry>, now: u64) {
    store.retain(|_, entry| now.saturating_sub(entry.last_used_ms) <= SESSION_TTL_MS);
}

/// `generateBinaryStyleId()`: `crypto.randomUUID() + Date.now().toString()`.
pub fn generate_binary_style_id() -> String {
    format!("{}{}", uuid::Uuid::new_v4(), now_ms())
}

/// `clearSessionStore()`: clear all in-memory session stores (useful for tests).
pub fn clear_session_store() {
    RUNTIME_SESSION_STORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    ASSISTANT_SESSION_STORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    CONTINUATION_STORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// `deriveSessionId(connectionId)`: stable binary-style session id per connection.
pub fn derive_session_id(connection_id: Option<&str>) -> String {
    let Some(conn_id) = connection_id.filter(|s| !s.is_empty()) else {
        return generate_binary_style_id();
    };
    let now = now_ms();
    let mut store = RUNTIME_SESSION_STORE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = store.get_mut(conn_id) {
        if now.saturating_sub(entry.last_used_ms) <= SESSION_TTL_MS {
            entry.last_used_ms = now;
            return entry.id.clone();
        }
        store.shift_remove(conn_id);
    }
    if store.len() >= MAX_SESSIONS {
        evict_expired(&mut store, now);
        if store.len() >= MAX_SESSIONS {
            store.shift_remove_index(0);
        }
    }
    let session_id = generate_binary_style_id();
    store.insert(
        conn_id.to_string(),
        TimedEntry {
            id: session_id.clone(),
            last_used_ms: now,
        },
    );
    session_id
}

fn sha16(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let full = hex::encode(digest);
    full.get(..16).unwrap_or(&full).to_string()
}

fn normalize_session_id(value: &str) -> Option<String> {
    let v = value.trim();
    if v.is_empty() || v.len() > 256 {
        None
    } else {
        Some(v.to_string())
    }
}

fn extract_claude_code_session(user_id: Option<&Value>) -> Option<String> {
    let s = user_id.and_then(Value::as_str)?;
    if s.is_empty() {
        return None;
    }
    static CLAUDE_CODE_SESSION_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"_session_([a-f0-9-]+)$").ok());
    if let Some(caps) = CLAUDE_CODE_SESSION_RE
        .as_ref()
        .and_then(|re| re.captures(s))
    {
        if let Some(m) = caps.get(1) {
            return Some(m.as_str().to_string());
        }
    }
    if s.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(s) {
            if let Some(sid) = parsed.get("session_id").and_then(Value::as_str) {
                return normalize_session_id(sid);
            }
        }
    }
    None
}

fn header_value(headers: Option<&RawHeaders>, key: &str) -> Option<String> {
    let map = headers?;
    let raw = map
        .get(key)
        .or_else(|| map.get(&key.to_lowercase()))
        .or_else(|| {
            map.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(key))
                .map(|(_, v)| v)
        })?;
    normalize_session_id(raw)
}

fn extract_antigravity_session(body: Option<&Value>) -> Option<String> {
    let body = body?;
    if let Some(sid) = body.get("request").and_then(|r| r.get("sessionId")) {
        if !sid.is_null() {
            let s = js_string(sid);
            if !s.is_empty() {
                return normalize_session_id(&s);
            }
        }
    }
    static ANTIGRAVITY_CONV_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^[a-z]+/([0-9a-f-]{36})/").ok());
    let req_id = body.get("requestId").and_then(Value::as_str)?;
    let m = ANTIGRAVITY_CONV_RE
        .as_ref()
        .and_then(|re| re.captures(req_id))
        .and_then(|c| c.get(1))?;
    normalize_session_id(m.as_str())
}

fn extract_client_session_id(
    headers: Option<&RawHeaders>,
    body: Option<&Value>,
    scope: &str,
) -> Option<String> {
    let user_id_val = body
        .and_then(|b| b.get("metadata"))
        .and_then(|m| m.get("user_id"));
    if let Some(claude) = extract_claude_code_session(user_id_val)
        .or_else(|| header_value(headers, CLAUDE_CODE_SESSION_HEADER))
    {
        return Some(format!("claude:{claude}"));
    }
    if let Some(ag) = extract_antigravity_session(body) {
        return Some(format!("antigravity:{ag}"));
    }
    for key in SESSION_HEADER_KEYS {
        if let Some(v) = header_value(headers, key) {
            return Some(v);
        }
    }
    if scope != "kiro" {
        if let Some(req_id) = header_value(headers, "x-client-request-id") {
            return Some(req_id);
        }
    }
    let b = body?;
    for key in ["prompt_cache_key", "session_id", "conversation_id"] {
        if let Some(v) = b
            .get(key)
            .and_then(Value::as_str)
            .and_then(normalize_session_id)
        {
            return Some(v);
        }
    }
    if scope != "kiro" {
        if let Some(v) = user_id_val
            .and_then(Value::as_str)
            .and_then(normalize_session_id)
        {
            return Some(v);
        }
    }
    None
}

fn accumulate_assistant_text(body: Option<&Value>) -> String {
    let Some(body) = body else {
        return String::new();
    };
    let items = body
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| body.get("input").and_then(Value::as_array));
    let Some(items) = items else {
        return String::new();
    };
    let mut text = String::new();
    let mut char_count = 0usize;
    for item in items {
        if item.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        match item.get("content") {
            Some(Value::String(s)) => {
                text.push_str(s);
                char_count += s.chars().count();
            }
            Some(Value::Array(parts)) => {
                for part in parts {
                    let piece = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| part.get("output").and_then(Value::as_str))
                        .unwrap_or("");
                    text.push_str(piece);
                    char_count += piece.chars().count();
                }
            }
            _ => {}
        }
        if char_count >= ASSISTANT_CAP_LEN {
            break;
        }
    }
    text
}

fn assistant_text_session_id(scope: &str, body: Option<&Value>) -> Option<String> {
    let text = accumulate_assistant_text(body);
    if text.chars().count() < ASSISTANT_MIN_LEN {
        return None;
    }
    let prefix: String = text.chars().take(ASSISTANT_CAP_LEN).collect();
    let hash = sha16(&format!("{scope}:{prefix}"));
    let now = now_ms();
    let mut store = ASSISTANT_SESSION_STORE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = store.get_mut(&hash) {
        if now.saturating_sub(entry.last_used_ms) <= SESSION_TTL_MS {
            entry.last_used_ms = now;
            return Some(entry.id.clone());
        }
        store.shift_remove(&hash);
    }
    if store.len() >= MAX_ASSISTANT_SESSIONS {
        evict_expired(&mut store, now);
        if store.len() >= MAX_ASSISTANT_SESSIONS {
            store.shift_remove_index(0);
        }
    }
    let session_id = generate_binary_style_id();
    store.insert(
        hash,
        TimedEntry {
            id: session_id.clone(),
            last_used_ms: now,
        },
    );
    Some(session_id)
}

/// Options for [`resolve_session_identity`] / [`resolve_session_id`].
#[derive(Debug, Default, Clone, Copy)]
pub struct SessionOpts<'a> {
    pub headers: Option<&'a RawHeaders>,
    pub body: Option<&'a Value>,
    pub connection_id: Option<&'a str>,
    pub workspace_id: Option<&'a str>,
    pub scope: &'a str,
}

/// Result of [`resolve_session_identity`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub session_id: String,
    pub ephemeral: bool,
}

/// `resolveSessionIdentity({ headers, body, connectionId, workspaceId, scope })`.
pub fn resolve_session_identity(opts: SessionOpts<'_>) -> SessionIdentity {
    if let Some(client) = extract_client_session_id(opts.headers, opts.body, opts.scope) {
        return SessionIdentity {
            session_id: client,
            ephemeral: false,
        };
    }
    if opts.scope != "kiro" {
        let key_scope = format!("{}:{}", opts.scope, opts.connection_id.unwrap_or(""));
        if let Some(from_assistant) = assistant_text_session_id(&key_scope, opts.body) {
            return SessionIdentity {
                session_id: from_assistant,
                ephemeral: false,
            };
        }
    }
    if let Some(ws) = opts.workspace_id.and_then(normalize_session_id) {
        return SessionIdentity {
            session_id: ws,
            ephemeral: false,
        };
    }
    if opts.scope == "kiro" {
        return SessionIdentity {
            session_id: generate_binary_style_id(),
            ephemeral: true,
        };
    }
    SessionIdentity {
        session_id: derive_session_id(opts.connection_id),
        ephemeral: false,
    }
}

/// `resolveSessionId(opts)`.
pub fn resolve_session_id(opts: SessionOpts<'_>) -> String {
    resolve_session_identity(opts).session_id
}

/// `resolveContinuationId({ sessionId, connectionId, scope, ephemeral })`.
pub fn resolve_continuation_id(
    session_id: Option<&str>,
    connection_id: Option<&str>,
    scope: &str,
    ephemeral: bool,
) -> String {
    if ephemeral {
        return uuid::Uuid::new_v4().to_string();
    }
    let key = format!(
        "{scope}:{}:{}",
        connection_id.unwrap_or(""),
        session_id.unwrap_or("")
    );
    let now = now_ms();
    let mut store = CONTINUATION_STORE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut entry) = store.shift_remove(&key) {
        if now.saturating_sub(entry.last_used_ms) <= SESSION_TTL_MS {
            entry.last_used_ms = now;
            let id = entry.id.clone();
            store.insert(key, entry);
            return id;
        }
    }
    if store.len() >= MAX_CONTINUATION_SESSIONS {
        evict_expired(&mut store, now);
        if store.len() >= MAX_CONTINUATION_SESSIONS {
            store.shift_remove_index(0);
        }
    }
    let continuation_id = uuid::Uuid::new_v4().to_string();
    store.insert(
        key,
        TimedEntry {
            id: continuation_id.clone(),
            last_used_ms: now,
        },
    );
    continuation_id
}

/// `captureSessionId(body, credentials, connectionId, targetFormat)`.
pub fn capture_session_id(
    body: &Value,
    credentials: Option<&Credentials>,
    connection_id: Option<&str>,
    target: Format,
) -> Option<String> {
    Some(resolve_session_id(SessionOpts {
        headers: credentials.map(|c| &c.raw_headers),
        body: Some(body),
        connection_id,
        workspace_id: None,
        scope: target.as_str(),
    }))
}

/// `toNumericSessionId(sessionId)`: Antigravity numeric session id `"-<int64>"`.
pub fn to_numeric_session_id(session_id: &str) -> Option<String> {
    let v = normalize_session_id(session_id)?;
    let digits = v.strip_prefix('-').unwrap_or(&v);
    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
        return Some(v);
    }
    let hash = Sha256::digest(v.as_bytes());
    let first8: [u8; 8] = hash.get(..8)?.try_into().ok()?;
    let n = u64::from_be_bytes(first8) & 0x7fff_ffff_ffff_ffff;
    Some(format!("-{n}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn client_session_priority_and_prefixes() {
        let mut headers = RawHeaders::new();
        headers.insert("x-session-id".into(), "client-sess-123".into());
        let body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        let id = resolve_session_id(SessionOpts {
            headers: Some(&headers),
            body: Some(&body),
            connection_id: Some("conn1"),
            workspace_id: Some("ws1"),
            scope: "codex",
        });
        assert_eq!(id, "client-sess-123");

        // Claude Code metadata.user_id JSON session
        let cc_body = json!({
            "metadata": { "user_id": "{\"session_id\":\"cc-uuid-1\"}" }
        });
        assert_eq!(
            resolve_session_id(SessionOpts {
                body: Some(&cc_body),
                scope: "kiro",
                ..SessionOpts::default()
            }),
            "claude:cc-uuid-1"
        );

        // Claude Code _session_ suffix
        let cc_suffix = json!({
            "metadata": { "user_id": "user_abc_session_dead-beef-01" }
        });
        assert_eq!(
            resolve_session_id(SessionOpts {
                body: Some(&cc_suffix),
                scope: "claude",
                ..SessionOpts::default()
            }),
            "claude:dead-beef-01"
        );

        // Antigravity request.sessionId & requestId fallback
        let ag_body = json!({ "request": { "sessionId": "-123456789" } });
        assert_eq!(
            resolve_session_id(SessionOpts {
                body: Some(&ag_body),
                scope: "antigravity",
                ..SessionOpts::default()
            }),
            "antigravity:-123456789"
        );
        let ag_req_id = json!({
            "requestId": "agent/12345678-1234-1234-1234-1234567890ab/turn1"
        });
        assert_eq!(
            resolve_session_id(SessionOpts {
                body: Some(&ag_req_id),
                scope: "antigravity",
                ..SessionOpts::default()
            }),
            "antigravity:12345678-1234-1234-1234-1234567890ab"
        );
    }

    #[test]
    fn kiro_isolation_and_ephemeral_identity() {
        let mut headers = RawHeaders::new();
        headers.insert("x-client-request-id".into(), "req-1".into());
        let body = json!({
            "metadata": { "user_id": "raw-user" },
            "messages": [
                { "role": "user", "content": "hi" },
                { "role": "assistant", "content": "a".repeat(80) }
            ]
        });

        let kiro = resolve_session_identity(SessionOpts {
            headers: Some(&headers),
            body: Some(&body),
            connection_id: Some("conn-kiro"),
            scope: "kiro",
            ..SessionOpts::default()
        });
        assert!(kiro.ephemeral);
        assert_ne!(kiro.session_id, "req-1");
        assert_ne!(kiro.session_id, "raw-user");

        // Outside kiro, x-client-request-id is accepted
        let codex = resolve_session_identity(SessionOpts {
            headers: Some(&headers),
            body: Some(&body),
            connection_id: Some("conn-codex"),
            scope: "codex",
            ..SessionOpts::default()
        });
        assert!(!codex.ephemeral);
        assert_eq!(codex.session_id, "req-1");
    }

    #[test]
    fn assistant_anchor_and_derive_stickiness() {
        let body = json!({
            "messages": [
                { "role": "assistant", "content": "z".repeat(80) }
            ]
        });
        let a = resolve_session_id(SessionOpts {
            body: Some(&body),
            connection_id: Some("conn-sticky-a"),
            scope: "codex-test",
            ..SessionOpts::default()
        });
        let b = resolve_session_id(SessionOpts {
            body: Some(&body),
            connection_id: Some("conn-sticky-a"),
            scope: "codex-test",
            ..SessionOpts::default()
        });
        let c = resolve_session_id(SessionOpts {
            body: Some(&body),
            connection_id: Some("conn-sticky-b"),
            scope: "codex-test",
            ..SessionOpts::default()
        });
        assert_eq!(a, b);
        assert_ne!(a, c);

        let d1 = derive_session_id(Some("conn-derive-unique"));
        let d2 = derive_session_id(Some("conn-derive-unique"));
        assert_eq!(d1, d2);
    }

    #[test]
    fn continuation_and_numeric_session_id() {
        let c1 = resolve_continuation_id(Some("s-cont-1"), Some("c1"), "kiro", false);
        let c2 = resolve_continuation_id(Some("s-cont-1"), Some("c1"), "kiro", false);
        let c3 = resolve_continuation_id(Some("s-cont-2"), Some("c1"), "kiro", false);
        assert_eq!(c1, c2);
        assert_ne!(c1, c3);

        let e1 = resolve_continuation_id(Some("s-cont-1"), Some("c1"), "kiro", true);
        let e2 = resolve_continuation_id(Some("s-cont-1"), Some("c1"), "kiro", true);
        assert_ne!(e1, e2);

        assert_eq!(to_numeric_session_id("-12345"), Some("-12345".into()));
        assert_eq!(to_numeric_session_id("999"), Some("999".into()));
        assert_eq!(to_numeric_session_id("   "), None);
        let hashed = to_numeric_session_id("session-abc").unwrap();
        assert!(hashed.starts_with('-'));
        assert!(hashed[1..].bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(hashed, to_numeric_session_id("session-abc").unwrap());
    }
}

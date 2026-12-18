//! Claude request cloaking, fingerprinting, beta selection, tool cloaking/decloaking,
//! and error classification (reference: `open-sse/utils/claudeCloaking.js`,
//! `open-sse/utils/claudeCliVersion.js`, `open-sse/providers/shared.js`,
//! `open-sse/utils/sessionManager.js`).

use crate::formats::Format;
use crate::registry::capabilities::get_capabilities_for_model;
use crate::translator::concerns::{js_string, js_stringify, truthy};
use crate::translator::formats::claude::{ClaudeErrorClass, CLAUDE_SYSTEM_PROMPT};
use crate::translator::schema::claude_block;
use crate::types::{Credentials, RawHeaders};
use axum::http::HeaderMap;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

pub const CLAUDE_TOOL_SUFFIX: &str = "_ide";
const CLAUDE_CODE_ENTRYPOINT: &str = "cli";
const CLAUDE_CLI_VERSION_FLOOR: &str = "2.1.337";
const CLAUDE_CLI_NPM_URL: &str = "https://registry.npmjs.org/@anthropic-ai/claude-code/latest";
const CLAUDE_CLI_VERSION_TTL_MS: i64 = 6 * 60 * 60 * 1000; // 6 hours
const CLAUDE_CLI_VERSION_RETRY_MS: i64 = 10 * 60 * 1000; // 10 minutes
const CLAUDE_CLI_VERSION_TIMEOUT_MS: u64 = 3_000;

const CLAUDE_OAUTH_PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const ACCOUNT_IDENTITY_TTL_MS: i64 = 12 * 60 * 60 * 1000; // 12 hours
const ACCOUNT_IDENTITY_RETRY_MS: i64 = 5 * 60 * 1000; // 5 minutes
const ACCOUNT_IDENTITY_TIMEOUT_MS: u64 = 5_000;
const MAX_ACCOUNT_IDENTITIES: usize = 2000;
const BILLING_PREFIX: &str = "x-anthropic-billing-header:";
const FINGERPRINT_SALT: &str = "59cf53e54c78";
const FINGERPRINT_POSITIONS: [usize; 3] = [4, 7, 20];
const CCH_SEED: u64 = 0x4D65_9218_E32A_3268;
const CCH_PLACEHOLDER: &str = "00000";
const TRANSIENT_COOLDOWN_MS: i64 = 30 * 1000;
const MAX_CLAUDE_RATE_LIMIT_WINDOW_MS: i64 = 7 * 24 * 60 * 60 * 1000 + 60 * 60 * 1000;

const PRIME64_1: u64 = 0x9E37_79B1_85EB_CA87;
const PRIME64_2: u64 = 0xC2B2_AE3D_27D4_EB4F;
const PRIME64_3: u64 = 0x1656_67B1_9E37_79F9;
const PRIME64_4: u64 = 0x85EB_CA77_C2B2_AE63;
const PRIME64_5: u64 = 0x27D4_EB2F_1656_67C5;

const CLAUDE_IDENTITY_MARKERS: &[&str] = &["You are Claude Code", "Claude Agent SDK"];
const CLAUDE_REQUEST_HEADER_NAMES: &[&str] = &[
    "x-client-request-id",
    "x-claude-code-agent-id",
    "x-claude-code-parent-agent-id",
];
const CLAUDE_NATIVE_ENTRYPOINTS: &[&str] = &["cli", "sdk-cli", "sdk-ts", "claude-vscode"];

const CC_DEFAULT_TOOL_NAMES: &[&str] = &[
    "Task",
    "TaskOutput",
    "TaskStop",
    "TaskCreate",
    "TaskGet",
    "TaskUpdate",
    "TaskList",
    "Bash",
    "Glob",
    "Grep",
    "Read",
    "Edit",
    "Write",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
    "AskUserQuestion",
    "Skill",
    "EnterPlanMode",
    "ExitPlanMode",
];

// Anthropic Beta constants
const ANTHROPIC_BETA_CLAUDE_CODE: &str = "claude-code-20250219";
const ANTHROPIC_BETA_OAUTH: &str = "oauth-2025-04-20";
const ANTHROPIC_BETA_CONTEXT_1M: &str = "context-1m-2025-08-07";
const ANTHROPIC_BETA_INTERLEAVED_THINKING: &str = "interleaved-thinking-2025-05-14";
const ANTHROPIC_BETA_REDACT_THINKING: &str = "redact-thinking-2026-02-12";
const ANTHROPIC_BETA_THINKING_TOKEN_COUNT: &str = "thinking-token-count-2026-05-13";
const ANTHROPIC_BETA_CONTEXT_MANAGEMENT: &str = "context-management-2025-06-27";
const ANTHROPIC_BETA_MID_CONVERSATION_SYSTEM: &str = "mid-conversation-system-2026-04-07";
const ANTHROPIC_BETA_MID_CONVERSATION_OUTPUT_CONFIG: &str =
    "mid-conversation-output-config-2026-07-01";
const ANTHROPIC_BETA_PER_TURN_CONTROL: &str = "per-turn-control-2026-07-01";
const ANTHROPIC_BETA_TIMING: &str = "timing-2026-09-09";
const ANTHROPIC_BETA_MID_CONVERSATION_TOOL_CHANGES: &str =
    "mid-conversation-tool-changes-2026-07-01";
const ANTHROPIC_BETA_INLINE_TOOLS: &str = "inline-tools-2026-09-15";
const ANTHROPIC_BETA_MID_CONVERSATION_CLEAR_AT: &str =
    "mid-conversation-system-clear-at-2026-08-21";
const ANTHROPIC_BETA_DANGEROUS_TOOL_USE: &str = "dangerous-tool-use-2026-09-03";
const ANTHROPIC_BETA_ADVISOR_TOOL: &str = "advisor-tool-2026-03-01";
const ANTHROPIC_BETA_ADVANCED_TOOL_USE: &str = "advanced-tool-use-2025-11-20";
const ANTHROPIC_BETA_EFFORT: &str = "effort-2025-11-24";
const ANTHROPIC_BETA_SERVER_SIDE_FALLBACK: &str = "server-side-fallback-2026-06-01";
const ANTHROPIC_BETA_FALLBACK_CREDIT: &str = "fallback-credit-2026-06-01";
const ANTHROPIC_BETA_STRUCTURED_OUTPUTS: &str = "structured-outputs-2025-12-15";
const ANTHROPIC_BETA_THINKING_DISPLAY_UPDATES: &str = "thinking-display-updates-2026-08-18";
const ANTHROPIC_BETA_THINKING_BINDING: &str = "thinking-binding-controls-2026-08-01";
const ANTHROPIC_BETA_THINKING_RESUMPTION: &str = "thinking-resumption-2026-07-17";
const ANTHROPIC_BETA_EXTENDED_CACHE_TTL: &str = "extended-cache-ttl-2025-04-11";
const ANTHROPIC_BETA_PROMPT_CACHING_EVICT: &str = "prompt-caching-evict-2026-05-12";
const ANTHROPIC_BETA_CACHE_DIAGNOSIS: &str = "cache-diagnosis-2026-04-07";
const ANTHROPIC_BETA_FAST_MODE: &str = "fast-mode-2026-02-01";
const ANTHROPIC_BETA_AFK_MODE: &str = "afk-mode-2026-01-31";

static VERSION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d+\.\d+\.\d+$").ok());
static CLAUDE_CLI_UA_VER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"claude-cli/\d+\.\d+\.\d+").ok());
static CCH_MODEL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""model":"[^"]*""#).ok());
static CCH_MAX_TOKENS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""max_tokens":\d+,|,?"max_tokens":\d+"#).ok());
static CCH_FIELD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bcch=[0-9a-f]{5};").ok());
static ENTRYPOINT_FIELD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"cc_entrypoint=[^;]+;").ok());
static SYS_REMINDER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^<system-reminder>").ok());
static CLAUDE_UA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)claude-cli/\d+\.\d+\.\d+\s+\(external,\s*([^,)]+)").ok());
static CANONICAL_BRACKET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]$").ok());
static HEAVY_AGENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^claude-(opus|sonnet)").ok());
static SONNET5_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^claude-sonnet-5($|-)").ok());
static CONTEXT_1M_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\[1m\]").ok());
static TRANSPORT_502_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)ECONNRESET|EPIPE|UND_ERR_SOCKET|UND_ERR_CONNECT_TIMEOUT|ETIMEDOUT|socket hang up|other side closed|did not send response headers").ok()
});
static NUMERIC_RESET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\d+(\.\d+)?$").ok());
static UUID_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").ok()
});
static CLAUDE_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^claude:").ok());
static CLAUDE_CODE_SESSION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"_session_([a-f0-9-]+)$").ok());
static ANTIGRAVITY_CONV_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-z]+/([0-9a-f-]{36})/").ok());

// ---- Session ID resolution (minimal port of open-sse/utils/sessionManager.js) ----

const SESSION_HEADER_KEYS: &[&str] = &[
    "x-session-id",
    "session-id",
    "session_id",
    "x-amp-thread-id",
];
const CLAUDE_CODE_SESSION_HEADER: &str = "x-claude-code-session-id";
const ASSISTANT_MIN_LEN: usize = 50;
const ASSISTANT_CAP_LEN: usize = 50;
const MAX_SESSIONS: usize = 1000;
const MAX_ASSISTANT_SESSIONS: usize = 5000;

#[derive(Default)]
struct SessionStores {
    runtime: IndexMap<String, String>,
    assistant: IndexMap<String, String>,
}

static SESSION_STORES: LazyLock<Mutex<SessionStores>> =
    LazyLock::new(|| Mutex::new(SessionStores::default()));

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn generate_binary_style_id() -> String {
    format!("{}{}", uuid::Uuid::new_v4(), now_ms())
}

fn normalize_session_id(value: Option<&str>) -> Option<String> {
    let v = value?.trim();
    if v.is_empty() || v.len() > 256 {
        return None;
    }
    Some(v.to_string())
}

fn raw_header_value<'a>(headers: &'a RawHeaders, key: &str) -> Option<&'a str> {
    headers.get(key).map(String::as_str).or_else(|| {
        let lower = key.to_ascii_lowercase();
        headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    })
}

fn extract_claude_code_session(user_id: Option<&str>) -> Option<String> {
    let uid = user_id.filter(|s| !s.is_empty())?;
    if let Some(cap) = CLAUDE_CODE_SESSION_RE
        .as_ref()
        .and_then(|re| re.captures(uid))
    {
        if let Some(m) = cap.get(1) {
            return Some(m.as_str().to_string());
        }
    }
    if uid.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(uid) {
            return normalize_session_id(parsed.get("session_id").and_then(Value::as_str));
        }
    }
    None
}

fn extract_antigravity_session(body: &Value) -> Option<String> {
    if let Some(sid) = body.get("request").and_then(|r| r.get("sessionId")) {
        if !sid.is_null() {
            let s = js_string(sid);
            if !s.is_empty() {
                return normalize_session_id(Some(&s));
            }
        }
    }
    if let Some(req_id) = body.get("requestId").and_then(Value::as_str) {
        if let Some(cap) = ANTIGRAVITY_CONV_RE
            .as_ref()
            .and_then(|re| re.captures(req_id))
        {
            return normalize_session_id(cap.get(1).map(|m| m.as_str()));
        }
    }
    None
}

fn extract_client_session_id(headers: &RawHeaders, body: &Value, scope: &str) -> Option<String> {
    let claude = extract_claude_code_session(
        body.get("metadata")
            .and_then(|m| m.get("user_id"))
            .and_then(Value::as_str),
    )
    .or_else(|| normalize_session_id(raw_header_value(headers, CLAUDE_CODE_SESSION_HEADER)));
    if let Some(c) = claude {
        return Some(format!("claude:{c}"));
    }
    if let Some(ag) = extract_antigravity_session(body) {
        return Some(format!("antigravity:{ag}"));
    }
    for key in SESSION_HEADER_KEYS {
        if let Some(v) = normalize_session_id(raw_header_value(headers, key)) {
            return Some(v);
        }
    }
    if scope != "kiro" {
        if let Some(v) = normalize_session_id(raw_header_value(headers, "x-client-request-id")) {
            return Some(v);
        }
    }
    normalize_session_id(body.get("prompt_cache_key").and_then(Value::as_str))
        .or_else(|| normalize_session_id(body.get("session_id").and_then(Value::as_str)))
        .or_else(|| normalize_session_id(body.get("conversation_id").and_then(Value::as_str)))
        .or_else(|| {
            if scope == "kiro" {
                None
            } else {
                normalize_session_id(
                    body.get("metadata")
                        .and_then(|m| m.get("user_id"))
                        .and_then(Value::as_str),
                )
            }
        })
}

fn accumulate_assistant_text(body: &Value) -> String {
    let items = body
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| body.get("input").and_then(Value::as_array));
    let Some(items) = items else {
        return String::new();
    };
    let mut text = String::new();
    for item in items {
        if item.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        match item.get("content") {
            Some(Value::String(s)) => text.push_str(s),
            Some(Value::Array(arr)) => {
                for c in arr {
                    if let Some(s) = c
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .or_else(|| c.get("output").and_then(Value::as_str))
                    {
                        text.push_str(s);
                    }
                }
            }
            _ => {}
        }
        if text.chars().count() >= ASSISTANT_CAP_LEN {
            break;
        }
    }
    text
}

pub fn resolve_session_id(
    headers: &RawHeaders,
    body: &Value,
    connection_id: Option<&str>,
    scope: &str,
) -> String {
    if let Some(client) = extract_client_session_id(headers, body, scope) {
        return client;
    }
    if scope != "kiro" {
        let text = accumulate_assistant_text(body);
        if text.chars().count() >= ASSISTANT_MIN_LEN {
            let prefix: String = text.chars().take(ASSISTANT_CAP_LEN).collect();
            let input = format!("{scope}:{}:{prefix}", connection_id.unwrap_or(""));
            let hash: String = hex::encode(Sha256::digest(input.as_bytes()))
                .chars()
                .take(16)
                .collect();
            if let Ok(mut stores) = SESSION_STORES.lock() {
                if let Some(existing) = stores.assistant.get(&hash) {
                    return existing.clone();
                }
                if stores.assistant.len() >= MAX_ASSISTANT_SESSIONS {
                    stores.assistant.shift_remove_index(0);
                }
                let sid = generate_binary_style_id();
                stores.assistant.insert(hash, sid.clone());
                return sid;
            }
        }
    }
    match connection_id.filter(|s| !s.is_empty()) {
        Some(conn) => {
            if let Ok(mut stores) = SESSION_STORES.lock() {
                if let Some(existing) = stores.runtime.get(conn) {
                    return existing.clone();
                }
                if stores.runtime.len() >= MAX_SESSIONS {
                    stores.runtime.shift_remove_index(0);
                }
                let sid = generate_binary_style_id();
                stores.runtime.insert(conn.to_string(), sid.clone());
                return sid;
            }
            generate_binary_style_id()
        }
        None => generate_binary_style_id(),
    }
}

// ---- Stainless OS/Arch & CLI version ----

fn map_stainless_os() -> String {
    match std::env::consts::OS {
        "macos" => "MacOS".to_string(),
        "windows" => "Windows".to_string(),
        "linux" => "Linux".to_string(),
        "freebsd" => "FreeBSD".to_string(),
        other => format!("Other::{other}"),
    }
}

fn map_stainless_arch() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x64".to_string(),
        "aarch64" => "arm64".to_string(),
        "x86" => "x86".to_string(),
        other => format!("other::{other}"),
    }
}

// ---- Live Claude Code CLI version (`open-sse/utils/claudeCliVersion.js`) ----

#[derive(Debug, Clone)]
struct CliVersionCache {
    fallback: String,
    current: Option<String>,
    next_check_at_ms: i64,
    inflight: bool,
}

impl CliVersionCache {
    fn new(floor: &str) -> Self {
        Self {
            fallback: floor.to_string(),
            current: None,
            next_check_at_ms: 0,
            inflight: false,
        }
    }

    fn effective_version(&self) -> String {
        if let Some(ref cur) = self.current {
            if cmp_semver(cur, &self.fallback) == std::cmp::Ordering::Greater {
                return cur.clone();
            }
        }
        self.fallback.clone()
    }

    fn record_success(&mut self, version: &str, now: i64) -> bool {
        if !is_valid_semver(version) {
            return false;
        }
        self.current = Some(version.to_string());
        self.next_check_at_ms = now + CLAUDE_CLI_VERSION_TTL_MS;
        self.inflight = false;
        true
    }

    fn record_failure(&mut self, now: i64) {
        self.next_check_at_ms = now + CLAUDE_CLI_VERSION_RETRY_MS;
        self.inflight = false;
    }

    fn should_fetch(&self, now: i64) -> bool {
        !self.inflight && now >= self.next_check_at_ms
    }
}

static CLI_VERSION_CACHE: LazyLock<Mutex<CliVersionCache>> =
    LazyLock::new(|| Mutex::new(CliVersionCache::new(CLAUDE_CLI_VERSION_FLOOR)));

#[derive(Debug, Clone)]
struct CachedAccountIdentity {
    uuid: Option<String>,
    fetched_at_ms: i64,
    inflight: bool,
}

static ACCOUNT_IDENTITY_CACHE: LazyLock<Mutex<IndexMap<String, CachedAccountIdentity>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

fn is_valid_semver(version: &str) -> bool {
    VERSION_RE.as_ref().is_some_and(|re| re.is_match(version))
}

fn cmp_semver(a: &str, b: &str) -> std::cmp::Ordering {
    let parse = |s: &str| -> [u64; 3] {
        let mut out = [0u64; 3];
        for (slot, part) in out.iter_mut().zip(s.split('.')) {
            *slot = part.parse::<u64>().unwrap_or(0);
        }
        out
    };
    parse(a).cmp(&parse(b))
}

/// Parse `"version"` from an npm registry response (`https://registry.npmjs.org/@anthropic-ai/claude-code/latest`).
pub fn parse_npm_claude_cli_version(payload: &Value) -> Option<String> {
    let version = payload.get("version").and_then(Value::as_str)?.trim();
    if is_valid_semver(version) {
        Some(version.to_string())
    } else {
        None
    }
}

fn pinned_claude_cli_version() -> Option<String> {
    std::env::var("CLAUDE_CLI_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_valid_semver(s))
}

/// `getClaudeCliVersion()`: env pin > cached live npm version (if > floor) > bundled floor.
pub fn get_claude_cli_version() -> String {
    if let Some(pinned) = pinned_claude_cli_version() {
        return pinned;
    }
    CLI_VERSION_CACHE
        .lock()
        .map(|c| c.effective_version())
        .unwrap_or_else(|_| CLAUDE_CLI_VERSION_FLOOR.to_string())
}

fn record_external_claude_cli_version(version: &str) {
    if !is_valid_semver(version) {
        return;
    }
    if let Ok(mut cache) = CLI_VERSION_CACHE.lock() {
        cache.record_success(version, now_ms());
    }
}

/// Rewrite `claude-cli/x.y.z` in header values to the active live CLI version
/// (`applyClaudeCliVersion` in `claudeCliVersion.js:70-85`).
pub fn apply_claude_cli_version(headers: &mut IndexMap<String, String>) {
    let version = get_claude_cli_version();
    if !is_valid_semver(&version) || cmp_semver(&version, "1.0.0") == std::cmp::Ordering::Less {
        return;
    }
    let Some(re) = CLAUDE_CLI_UA_VER_RE.as_ref() else {
        return;
    };
    let replacement = format!("claude-cli/{version}");
    for val in headers.values_mut() {
        if val.contains("claude-cli/") {
            let replaced = re.replace_all(val, replacement.as_str()).into_owned();
            *val = replaced;
        }
    }
}

async fn fetch_claude_cli_version_from(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Option<String> {
    let resp = tokio::time::timeout(
        timeout,
        client.get(url).header("Accept", "application/json").send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = tokio::time::timeout(timeout, resp.json::<Value>())
        .await
        .ok()?
        .ok()?;
    parse_npm_claude_cli_version(&body)
}

async fn refresh_claude_cli_version_from(client: &reqwest::Client, url: &str) -> String {
    if let Some(pinned) = pinned_claude_cli_version() {
        return pinned;
    }
    let now = now_ms();
    let should_run = {
        let Ok(mut cache) = CLI_VERSION_CACHE.lock() else {
            return get_claude_cli_version();
        };
        if !cache.should_fetch(now) {
            return cache.effective_version();
        }
        cache.inflight = true;
        true
    };
    if !should_run {
        return get_claude_cli_version();
    }

    let fetched = fetch_claude_cli_version_from(
        client,
        url,
        Duration::from_millis(CLAUDE_CLI_VERSION_TIMEOUT_MS),
    )
    .await;

    let done_at = now_ms();
    if let Ok(mut cache) = CLI_VERSION_CACHE.lock() {
        match fetched {
            Some(ref v) => {
                cache.record_success(v, done_at);
            }
            None => {
                cache.record_failure(done_at);
            }
        }
        return cache.effective_version();
    }
    get_claude_cli_version()
}

// ---- Anthropic OAuth account.uuid lookup (`claudeCloaking.js:751-798`) ----

/// Parse and validate `account.uuid` from `GET https://api.anthropic.com/api/oauth/profile`.
pub fn parse_claude_account_uuid(profile: &Value) -> Option<String> {
    let uuid = profile
        .get("account")
        .and_then(|a| a.get("uuid"))
        .and_then(Value::as_str)?
        .trim();
    if is_uuid(uuid) {
        Some(uuid.to_string())
    } else {
        None
    }
}

fn account_identity_cache_key(credentials: &Credentials) -> Option<String> {
    if let Some(cid) = credentials
        .connection_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        return Some(cid.to_string());
    }
    credentials.token().map(|tok| {
        let digest = hex::encode(Sha256::digest(tok.as_bytes()));
        format!("tok:{digest}")
    })
}

fn cache_claude_account_uuid(key: &str, uuid: Option<String>, fetched_at_ms: i64) {
    if let Ok(mut cache) = ACCOUNT_IDENTITY_CACHE.lock() {
        let prev_uuid = cache.get(key).and_then(|e| e.uuid.clone());
        let resolved = uuid.or(prev_uuid);
        if cache.len() >= MAX_ACCOUNT_IDENTITIES && !cache.contains_key(key) {
            cache.shift_remove_index(0);
        }
        cache.insert(
            key.to_string(),
            CachedAccountIdentity {
                uuid: resolved,
                fetched_at_ms,
                inflight: false,
            },
        );
    }
}

fn lookup_cached_claude_account_uuid(credentials: &Credentials) -> Option<String> {
    if let Some(prefetched) = credentials
        .psd_str("_claudeAccountUuid")
        .map(str::trim)
        .filter(|s| is_uuid(s))
    {
        if let Some(key) = account_identity_cache_key(credentials) {
            cache_claude_account_uuid(&key, Some(prefetched.to_string()), now_ms());
        }
        return Some(prefetched.to_string());
    }

    let cache = ACCOUNT_IDENTITY_CACHE.lock().ok()?;
    if let Some(cid) = credentials
        .connection_id
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        if let Some(uuid) = cache.get(cid).and_then(|e| e.uuid.as_ref()) {
            return Some(uuid.clone());
        }
    }
    if let Some(tok) = credentials.token() {
        let tok_key = format!("tok:{}", hex::encode(Sha256::digest(tok.as_bytes())));
        if let Some(uuid) = cache.get(&tok_key).and_then(|e| e.uuid.as_ref()) {
            return Some(uuid.clone());
        }
    }
    None
}

async fn fetch_claude_account_uuid_from(
    client: &reqwest::Client,
    profile_url: &str,
    access_token: &str,
    timeout: Duration,
) -> Option<String> {
    let ua = format!(
        "claude-cli/{} (external, {CLAUDE_CODE_ENTRYPOINT})",
        get_claude_cli_version()
    );
    let resp = tokio::time::timeout(
        timeout,
        client
            .get(profile_url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Accept", "application/json")
            .header("anthropic-beta", ANTHROPIC_BETA_OAUTH)
            .header("anthropic-version", "2023-06-01")
            .header("User-Agent", ua)
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let profile = tokio::time::timeout(timeout, resp.json::<Value>())
        .await
        .ok()?
        .ok()?;
    parse_claude_account_uuid(&profile)
}

async fn ensure_claude_account_identity_from(
    client: &reqwest::Client,
    profile_url: &str,
    credentials: &Credentials,
) -> Option<String> {
    let access_token = credentials.token().filter(|t| t.contains("sk-ant-oat"))?;
    let key = account_identity_cache_key(credentials)?;
    let now = now_ms();

    {
        let Ok(mut cache) = ACCOUNT_IDENTITY_CACHE.lock() else {
            return None;
        };
        if let Some(entry) = cache.get(&key) {
            if entry.inflight {
                return entry.uuid.clone();
            }
            if entry.uuid.is_some() && now - entry.fetched_at_ms < ACCOUNT_IDENTITY_TTL_MS {
                return entry.uuid.clone();
            }
            if entry.uuid.is_none() && now - entry.fetched_at_ms < ACCOUNT_IDENTITY_RETRY_MS {
                return None;
            }
        }
        let prev_uuid = cache.get(&key).and_then(|e| e.uuid.clone());
        let prev_ts = cache.get(&key).map(|e| e.fetched_at_ms).unwrap_or(0);
        cache.insert(
            key.clone(),
            CachedAccountIdentity {
                uuid: prev_uuid,
                fetched_at_ms: prev_ts,
                inflight: true,
            },
        );
    }

    let fetched = fetch_claude_account_uuid_from(
        client,
        profile_url,
        access_token,
        Duration::from_millis(ACCOUNT_IDENTITY_TIMEOUT_MS),
    )
    .await;
    cache_claude_account_uuid(&key, fetched, now_ms());
    ACCOUNT_IDENTITY_CACHE
        .lock()
        .ok()
        .and_then(|c| c.get(&key).and_then(|e| e.uuid.clone()))
}

fn maybe_spawn_background_identity_and_version_refresh(credentials: &Credentials) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };

    // Sync prefetched CLI version from `chat_core.rs` if present; otherwise refresh in background when stale.
    if let Some(prefetched_ver) = credentials.psd_str("_claudeCliVersion") {
        record_external_claude_cli_version(prefetched_ver);
    } else if pinned_claude_cli_version().is_none() {
        let needs_ver = CLI_VERSION_CACHE
            .lock()
            .is_ok_and(|c| c.should_fetch(now_ms()));
        if needs_ver {
            handle.spawn(async move {
                if let Ok(client) = reqwest::Client::builder().build() {
                    let _ = refresh_claude_cli_version_from(&client, CLAUDE_CLI_NPM_URL).await;
                }
            });
        }
    }

    // If `chat_core.rs` didn't already supply `_claudeAccountUuid`, warm the profile cache non-blockingly.
    if credentials.psd_str("_claudeAccountUuid").is_none() && is_claude_oauth_token(credentials) {
        if let Some(key) = account_identity_cache_key(credentials) {
            let now = now_ms();
            let needs_uuid =
                ACCOUNT_IDENTITY_CACHE
                    .lock()
                    .is_ok_and(|cache| match cache.get(&key) {
                        None => true,
                        Some(e) if e.inflight => false,
                        Some(e) if e.uuid.is_some() => {
                            now - e.fetched_at_ms >= ACCOUNT_IDENTITY_TTL_MS
                        }
                        Some(e) => now - e.fetched_at_ms >= ACCOUNT_IDENTITY_RETRY_MS,
                    });
            if needs_uuid {
                let creds_clone = credentials.clone();
                handle.spawn(async move {
                    if let Ok(client) = reqwest::Client::builder().build() {
                        let _ = ensure_claude_account_identity_from(
                            &client,
                            CLAUDE_OAUTH_PROFILE_URL,
                            &creds_clone,
                        )
                        .await;
                    }
                });
            }
        }
    }
}

// ---- xxHash64 & CCH / Build hash ----

#[inline]
fn round64(acc: u64, input: u64) -> u64 {
    acc.wrapping_add(input.wrapping_mul(PRIME64_2))
        .rotate_left(31)
        .wrapping_mul(PRIME64_1)
}

#[inline]
fn merge_round64(acc: u64, val: u64) -> u64 {
    (acc ^ round64(0, val))
        .wrapping_mul(PRIME64_1)
        .wrapping_add(PRIME64_4)
}

#[inline]
fn read_u64_le(buf: &[u8], offset: usize) -> u64 {
    let mut bytes = [0u8; 8];
    if let Some(slice) = buf.get(offset..offset + 8) {
        bytes.copy_from_slice(slice);
    }
    u64::from_le_bytes(bytes)
}

#[inline]
fn read_u32_le(buf: &[u8], offset: usize) -> u32 {
    let mut bytes = [0u8; 4];
    if let Some(slice) = buf.get(offset..offset + 4) {
        bytes.copy_from_slice(slice);
    }
    u32::from_le_bytes(bytes)
}

/// Pure-Rust xxHash64 matching `xxHash64(buffer, seed)` in `claudeCloaking.js`.
pub fn xx_hash64(buf: &[u8], seed: u64) -> u64 {
    let length = buf.len();
    let mut offset = 0usize;
    let mut hash: u64;

    if length >= 32 {
        let mut v1 = seed.wrapping_add(PRIME64_1).wrapping_add(PRIME64_2);
        let mut v2 = seed.wrapping_add(PRIME64_2);
        let mut v3 = seed;
        let mut v4 = seed.wrapping_sub(PRIME64_1);
        let limit = length - 32;

        while offset <= limit {
            v1 = round64(v1, read_u64_le(buf, offset));
            offset += 8;
            v2 = round64(v2, read_u64_le(buf, offset));
            offset += 8;
            v3 = round64(v3, read_u64_le(buf, offset));
            offset += 8;
            v4 = round64(v4, read_u64_le(buf, offset));
            offset += 8;
        }

        hash = v1
            .rotate_left(1)
            .wrapping_add(v2.rotate_left(7))
            .wrapping_add(v3.rotate_left(12))
            .wrapping_add(v4.rotate_left(18));
        hash = merge_round64(hash, v1);
        hash = merge_round64(hash, v2);
        hash = merge_round64(hash, v3);
        hash = merge_round64(hash, v4);
    } else {
        hash = seed.wrapping_add(PRIME64_5);
    }

    hash = hash.wrapping_add(length as u64);

    while offset + 8 <= length {
        hash ^= round64(0, read_u64_le(buf, offset));
        hash = hash
            .rotate_left(27)
            .wrapping_mul(PRIME64_1)
            .wrapping_add(PRIME64_4);
        offset += 8;
    }

    if offset + 4 <= length {
        hash ^= u64::from(read_u32_le(buf, offset)).wrapping_mul(PRIME64_1);
        hash = hash
            .rotate_left(23)
            .wrapping_mul(PRIME64_2)
            .wrapping_add(PRIME64_3);
        offset += 4;
    }

    while offset < length {
        let byte = buf.get(offset).copied().unwrap_or(0);
        hash ^= u64::from(byte).wrapping_mul(PRIME64_5);
        hash = hash.rotate_left(11).wrapping_mul(PRIME64_1);
        offset += 1;
    }

    hash ^= hash >> 33;
    hash = hash.wrapping_mul(PRIME64_2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(PRIME64_3);
    hash ^= hash >> 32;
    hash
}

fn is_billing_text(text: Option<&str>) -> bool {
    text.is_some_and(|s| s.starts_with(BILLING_PREFIX))
}

pub fn find_billing_text(body: &Value) -> Option<String> {
    let obj = body.as_object()?;
    if let Some(Value::Array(system)) = obj.get("system") {
        for item in system {
            if let Some(t) = item.get("text").and_then(Value::as_str) {
                if is_billing_text(Some(t)) {
                    return Some(t.to_string());
                }
            }
        }
    }
    if let Some(t) = obj.get("system").and_then(Value::as_str) {
        if is_billing_text(Some(t)) {
            return Some(t.to_string());
        }
    }
    if let Some(t) = obj
        .get("x-anthropic-billing-header")
        .and_then(Value::as_str)
    {
        if is_billing_text(Some(t)) {
            return Some(t.to_string());
        }
    }
    None
}

fn set_billing_text(body: &mut Value, text: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if let Some(Value::Array(system)) = obj.get_mut("system") {
        for item in system.iter_mut() {
            if is_billing_text(item.get("text").and_then(Value::as_str)) {
                if let Some(block_obj) = item.as_object_mut() {
                    block_obj.insert("text".into(), Value::String(text.to_string()));
                }
                return;
            }
        }
    }
    if is_billing_text(obj.get("system").and_then(Value::as_str)) {
        obj.insert("system".into(), Value::String(text.to_string()));
        return;
    }
    if is_billing_text(
        obj.get("x-anthropic-billing-header")
            .and_then(Value::as_str),
    ) {
        obj.insert(
            "x-anthropic-billing-header".into(),
            Value::String(text.to_string()),
        );
    }
}

pub fn extract_first_user_message_text(body: &Value) -> String {
    let Some(Value::Array(messages)) = body.get("messages") else {
        return String::new();
    };
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(s) = message.get("content").and_then(Value::as_str) {
            return s.to_string();
        }
        let Some(Value::Array(blocks)) = message.get("content") else {
            continue;
        };
        let mut fallback = String::new();
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let Some(text) = block.get("text").and_then(Value::as_str) else {
                continue;
            };
            if fallback.is_empty() {
                fallback = text.to_string();
            }
            let is_reminder = SYS_REMINDER_RE
                .as_ref()
                .is_some_and(|re| re.is_match(text.trim()));
            if !is_reminder {
                return text.to_string();
            }
        }
        if !fallback.is_empty() {
            return fallback;
        }
    }
    String::new()
}

pub fn compute_build_hash(message_text: &str, version: &str) -> String {
    let utf16: Vec<u16> = message_text.encode_utf16().collect();
    let sampled: [u16; 3] = FINGERPRINT_POSITIONS.map(|i| utf16.get(i).copied().unwrap_or(0x30));
    let sampled_str = String::from_utf16_lossy(&sampled);
    let input = format!("{FINGERPRINT_SALT}{sampled_str}{version}");
    let hex_digest = hex::encode(Sha256::digest(input.as_bytes()));
    hex_digest.chars().take(3).collect()
}

pub fn compute_cch(body_string: &str) -> String {
    let step1 = match CCH_MODEL_RE.as_ref() {
        Some(re) => re.replace_all(body_string, r#""model":"""#).into_owned(),
        None => body_string.to_string(),
    };
    let view = match CCH_MAX_TOKENS_RE.as_ref() {
        Some(re) => re.replace_all(&step1, "").into_owned(),
        None => step1,
    };
    let hash = xx_hash64(view.as_bytes(), CCH_SEED);
    format!("{:05x}", hash & 0xFFFFF)
}

/// `isOfficialAnthropicBase(baseUrl)`.
pub fn is_official_anthropic_base(base_url: &str) -> bool {
    let raw = base_url.trim();
    if raw.is_empty() {
        return true;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    parsed.scheme() == "https"
        && parsed.host_str() == Some("api.anthropic.com")
        && parsed.port().is_none_or(|p| p == 443)
}

// ---- Claude Code request detection & beta header selection ----

fn split_beta_flags(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|f| f.trim())
        .filter(|f| !f.is_empty())
        .map(str::to_string)
        .collect()
}

fn canonical_model(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    let stripped = match CANONICAL_BRACKET_RE.as_ref() {
        Some(re) => re.replace(&lower, "").into_owned(),
        None => lower,
    };
    stripped.rsplit('/').next().unwrap_or(&stripped).to_string()
}

fn is_heavy_agent_model(model: &str) -> bool {
    let canon = canonical_model(model);
    HEAVY_AGENT_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&canon))
}

fn should_drop_redact_thinking(body: &Value) -> bool {
    matches!(
        body.get("thinking")
            .and_then(|t| t.get("display"))
            .and_then(Value::as_str),
        Some("summarized") | Some("updates")
    )
}

fn body_has_mid_conversation_system(body: &Value) -> bool {
    let Some(Value::Array(messages)) = body.get("messages") else {
        return false;
    };
    let mut saw_user = false;
    for msg in messages {
        match msg.get("role").and_then(Value::as_str) {
            Some("user") => saw_user = true,
            Some("system") if saw_user => return true,
            _ => {}
        }
    }
    false
}

fn body_has_message_output_config(body: &Value) -> bool {
    let Some(Value::Array(messages)) = body.get("messages") else {
        return false;
    };
    messages.iter().any(|m| {
        m.as_object()
            .is_some_and(|o| o.contains_key("output_config"))
    })
}

fn body_has_clear_at(body: &Value) -> bool {
    let Some(Value::Array(messages)) = body.get("messages") else {
        return false;
    };
    messages.iter().any(|m| {
        m.get("clear_at").is_some_and(|v| !v.is_null())
            || m.get("content")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|b| b.get("clear_at").is_some_and(|v| !v.is_null()))
                })
    })
}

fn body_has_structured_output(body: &Value) -> bool {
    body.get("output_config")
        .and_then(|oc| oc.get("format"))
        .and_then(|f| f.get("type"))
        .and_then(Value::as_str)
        == Some("json_schema")
        || body.get("response_format").is_some_and(|v| v.is_object())
}

fn body_has_tool_type<F>(body: &Value, predicate: F) -> bool
where
    F: Fn(&str, &str) -> bool,
{
    let Some(Value::Array(tools)) = body.get("tools") else {
        return false;
    };
    tools.iter().any(|tool| {
        let t = tool
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let n = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        predicate(&t, &n)
    })
}

fn body_has_1h_cache_ttl(body: &Value) -> bool {
    let has_ttl = |v: &Value| {
        v.get("cache_control")
            .and_then(|c| c.get("ttl"))
            .and_then(Value::as_str)
            == Some("1h")
    };
    if body
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(has_ttl))
    {
        return true;
    }
    if body
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(has_ttl))
    {
        return true;
    }
    body.get("messages")
        .and_then(Value::as_array)
        .is_some_and(|msgs| {
            msgs.iter().any(|m| {
                m.get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|blocks| blocks.iter().any(has_ttl))
            })
        })
}

fn add_flag(flags: &mut Vec<String>, flag: &str) {
    if !flag.is_empty() && !flags.iter().any(|f| f == flag) {
        flags.push(flag.to_string());
    }
}

fn has_claude_user_id(body: &Value) -> bool {
    let Some(user_id) = body
        .get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
    else {
        return false;
    };
    if user_id.trim().is_empty() {
        return false;
    }
    if user_id.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(user_id) {
            return parsed
                .get("session_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
        }
        return false;
    }
    CLAUDE_PREFIX_RE
        .as_ref()
        .is_some_and(|re| re.is_match(user_id))
}

struct ClaudeCodeDetection {
    confirmed: bool,
}

fn detect_claude_code_request(headers: &RawHeaders, body: &Value) -> ClaudeCodeDetection {
    let user_agent = raw_header_value(headers, "user-agent").unwrap_or("");
    let entrypoint = CLAUDE_UA_RE
        .as_ref()
        .and_then(|re| re.captures(user_agent))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().trim())
        .unwrap_or("");
    let x_app = raw_header_value(headers, "x-app")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let beta_flags = split_beta_flags(raw_header_value(headers, "anthropic-beta").unwrap_or(""));
    let has_cc_beta = beta_flags.iter().any(|f| f == ANTHROPIC_BETA_CLAUDE_CODE);
    let billing = find_billing_text(body).is_some();
    let user_id = has_claude_user_id(body);
    let native = CLAUDE_NATIVE_ENTRYPOINTS.contains(&entrypoint);
    let strong = x_app == "cli" && !entrypoint.is_empty() && (has_cc_beta || billing);
    ClaudeCodeDetection {
        confirmed: strong && native && (user_id || billing),
    }
}

fn set_header_ci(headers: &mut IndexMap<String, String>, name: &str, value: String) {
    let lower = name.to_ascii_lowercase();
    if let Some(existing) = headers
        .keys()
        .find(|k| k.to_ascii_lowercase() == lower)
        .cloned()
    {
        headers.insert(existing, value);
    } else {
        headers.insert(name.to_string(), value);
    }
}

fn apply_claude_fingerprint_headers(
    headers: &mut IndexMap<String, String>,
    credentials: &Credentials,
    body: &Value,
) {
    headers.insert("X-Stainless-Arch".into(), map_stainless_arch());
    headers.insert("X-Stainless-Os".into(), map_stainless_os());
    if !detect_claude_code_request(&credentials.raw_headers, body).confirmed {
        return;
    }
    for name in CLAUDE_REQUEST_HEADER_NAMES {
        if let Some(val) = raw_header_value(&credentials.raw_headers, name) {
            if !val.is_empty() {
                set_header_ci(headers, name, val.to_string());
            }
        }
    }
}

/// `selectClaudeBeta(model, body, options)`.
pub fn select_claude_beta(
    model: &str,
    body: &Value,
    oauth: bool,
    client_beta: &str,
    raw_headers: &RawHeaders,
    first_party: bool,
) -> String {
    let confirmed_native = detect_claude_code_request(raw_headers, body).confirmed;
    let requested = split_beta_flags(client_beta);
    let mut flags: Vec<String> = if confirmed_native && !requested.is_empty() {
        requested
            .iter()
            .filter(|f| {
                f.as_str() != ANTHROPIC_BETA_REDACT_THINKING || !should_drop_redact_thinking(body)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };
    if confirmed_native && oauth && !flags.iter().any(|f| f == ANTHROPIC_BETA_OAUTH) {
        let pos = flags
            .iter()
            .position(|f| f == ANTHROPIC_BETA_CLAUDE_CODE)
            .map(|i| i + 1)
            .unwrap_or(0);
        flags.insert(pos, ANTHROPIC_BETA_OAUTH.to_string());
    }

    let req_has = |flag: &str| requested.iter().any(|f| f == flag);
    let canon = canonical_model(model);
    let heavy = is_heavy_agent_model(model);
    let thinking_disabled = body
        .get("thinking")
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        == Some("disabled");
    let mid_conversation =
        body_has_mid_conversation_system(body) || req_has(ANTHROPIC_BETA_MID_CONVERSATION_SYSTEM);
    let sonnet5 = SONNET5_RE.as_ref().is_some_and(|re| re.is_match(&canon));

    add_flag(&mut flags, ANTHROPIC_BETA_CLAUDE_CODE);
    if oauth {
        add_flag(&mut flags, ANTHROPIC_BETA_OAUTH);
    }
    if req_has(ANTHROPIC_BETA_CONTEXT_1M)
        || CONTEXT_1M_RE.as_ref().is_some_and(|re| re.is_match(model))
    {
        add_flag(&mut flags, ANTHROPIC_BETA_CONTEXT_1M);
    }
    add_flag(&mut flags, ANTHROPIC_BETA_INTERLEAVED_THINKING);
    add_flag(&mut flags, ANTHROPIC_BETA_THINKING_TOKEN_COUNT);
    add_flag(&mut flags, ANTHROPIC_BETA_CONTEXT_MANAGEMENT);

    if mid_conversation {
        add_flag(&mut flags, ANTHROPIC_BETA_MID_CONVERSATION_SYSTEM);
    }
    if !sonnet5 && ((first_party && heavy) || mid_conversation) {
        add_flag(&mut flags, ANTHROPIC_BETA_MID_CONVERSATION_TOOL_CHANGES);
    }
    if req_has(ANTHROPIC_BETA_MID_CONVERSATION_OUTPUT_CONFIG)
        || body_has_message_output_config(body)
    {
        add_flag(&mut flags, ANTHROPIC_BETA_MID_CONVERSATION_OUTPUT_CONFIG);
    }
    if canon == "claude-opus-5-5"
        || canon.contains("fable-5-1")
        || req_has(ANTHROPIC_BETA_PER_TURN_CONTROL)
    {
        add_flag(&mut flags, ANTHROPIC_BETA_PER_TURN_CONTROL);
    }
    if req_has(ANTHROPIC_BETA_TIMING) {
        add_flag(&mut flags, ANTHROPIC_BETA_TIMING);
    }
    if req_has(ANTHROPIC_BETA_INLINE_TOOLS) || (first_party && heavy) {
        add_flag(&mut flags, ANTHROPIC_BETA_INLINE_TOOLS);
    }
    if req_has(ANTHROPIC_BETA_ADVISOR_TOOL)
        || (first_party && heavy)
        || body_has_tool_type(body, |t, n| {
            t.starts_with("advisor_") || n.starts_with("advisor_")
        })
    {
        add_flag(&mut flags, ANTHROPIC_BETA_ADVISOR_TOOL);
    }
    if req_has(ANTHROPIC_BETA_ADVANCED_TOOL_USE)
        || body_has_tool_type(body, |t, n| {
            t.contains("tool_search") || n.contains("tool_search")
        })
    {
        add_flag(&mut flags, ANTHROPIC_BETA_ADVANCED_TOOL_USE);
    }
    if heavy {
        add_flag(&mut flags, ANTHROPIC_BETA_ADVANCED_TOOL_USE);
    }
    if req_has(ANTHROPIC_BETA_MID_CONVERSATION_CLEAR_AT) || body_has_clear_at(body) {
        add_flag(&mut flags, ANTHROPIC_BETA_MID_CONVERSATION_CLEAR_AT);
    }
    if req_has(ANTHROPIC_BETA_DANGEROUS_TOOL_USE) || truthy(body.get("safeguards")) {
        add_flag(&mut flags, ANTHROPIC_BETA_DANGEROUS_TOOL_USE);
    }
    if heavy {
        add_flag(&mut flags, ANTHROPIC_BETA_EFFORT);
    }
    if req_has(ANTHROPIC_BETA_SERVER_SIDE_FALLBACK) || truthy(body.get("fallbacks")) {
        add_flag(&mut flags, ANTHROPIC_BETA_SERVER_SIDE_FALLBACK);
    }
    if req_has(ANTHROPIC_BETA_FALLBACK_CREDIT)
        || truthy(body.get("fallback_credit_token"))
        || (oauth && truthy(body.get("fallbacks")))
    {
        add_flag(&mut flags, ANTHROPIC_BETA_FALLBACK_CREDIT);
    }
    if req_has(ANTHROPIC_BETA_STRUCTURED_OUTPUTS) || body_has_structured_output(body) {
        add_flag(&mut flags, ANTHROPIC_BETA_STRUCTURED_OUTPUTS);
    }
    if req_has(ANTHROPIC_BETA_THINKING_BINDING)
        || truthy(body.get("thinking").and_then(|t| t.get("block_binding")))
    {
        add_flag(&mut flags, ANTHROPIC_BETA_THINKING_BINDING);
    }
    if !thinking_disabled
        && (req_has(ANTHROPIC_BETA_THINKING_DISPLAY_UPDATES)
            || body
                .get("thinking")
                .and_then(|t| t.get("display"))
                .and_then(Value::as_str)
                == Some("updates"))
    {
        add_flag(&mut flags, ANTHROPIC_BETA_THINKING_DISPLAY_UPDATES);
    }
    if req_has(ANTHROPIC_BETA_THINKING_RESUMPTION) {
        add_flag(&mut flags, ANTHROPIC_BETA_THINKING_RESUMPTION);
    }
    if req_has(ANTHROPIC_BETA_FAST_MODE)
        || body.get("speed").and_then(Value::as_str) == Some("fast")
    {
        add_flag(&mut flags, ANTHROPIC_BETA_FAST_MODE);
    }
    if req_has(ANTHROPIC_BETA_AFK_MODE) {
        add_flag(&mut flags, ANTHROPIC_BETA_AFK_MODE);
    }
    if oauth || req_has(ANTHROPIC_BETA_EXTENDED_CACHE_TTL) || body_has_1h_cache_ttl(body) {
        add_flag(&mut flags, ANTHROPIC_BETA_EXTENDED_CACHE_TTL);
    }
    if req_has(ANTHROPIC_BETA_PROMPT_CACHING_EVICT) || truthy(body.get("evict_on_complete")) {
        add_flag(&mut flags, ANTHROPIC_BETA_PROMPT_CACHING_EVICT);
    }
    if req_has(ANTHROPIC_BETA_CACHE_DIAGNOSIS) || truthy(body.get("diagnostics")) {
        add_flag(&mut flags, ANTHROPIC_BETA_CACHE_DIAGNOSIS);
    }

    for flag in &requested {
        add_flag(&mut flags, flag);
    }
    flags.join(",")
}

/// `applyClaudeRequestHeaders(headers, provider, model, body, credentials)`.
pub fn apply_claude_request_headers(
    headers: &mut IndexMap<String, String>,
    provider: &str,
    model: &str,
    body: &Value,
    credentials: &Credentials,
) {
    let is_claude_model = model.starts_with("claude-");
    if model.is_empty()
        || (provider != "claude"
            && !(provider.starts_with("anthropic-compatible-") && is_claude_model))
    {
        return;
    }

    let client_beta = raw_header_value(&credentials.raw_headers, "anthropic-beta").unwrap_or("");
    let oauth = is_claude_oauth_token(credentials);
    let base_url = credentials
        .runtime_transport
        .as_ref()
        .and_then(|rt| rt.get("baseUrl"))
        .and_then(Value::as_str)
        .or_else(|| credentials.psd_str("baseUrl"))
        .unwrap_or("");
    let official_anthropic = provider == "claude" || is_official_anthropic_base(base_url);
    if let Some(prefetched_ver) = credentials.psd_str("_claudeCliVersion") {
        record_external_claude_cli_version(prefetched_ver);
    }
    if official_anthropic {
        // Claude Code 2.1.337 sends application/json even for stream:true requests;
        // Anthropic selects SSE from the body, not from Accept.
        headers.insert("Accept".into(), "application/json".into());
        headers.insert("Accept-Encoding".into(), "gzip, deflate, br, zstd".into());
        apply_claude_cli_version(headers);
    }
    headers.insert(
        "Anthropic-Beta".into(),
        select_claude_beta(
            model,
            body,
            oauth,
            client_beta,
            &credentials.raw_headers,
            provider == "claude",
        ),
    );
    if provider == "claude" {
        apply_claude_fingerprint_headers(headers, credentials, body);
    }
}

// ---- Request sanitization & finalization ----

fn is_thinking_active(body: &Value) -> bool {
    matches!(
        body.get("thinking")
            .and_then(|t| t.get("type"))
            .and_then(Value::as_str),
        Some("enabled") | Some("adaptive")
    )
}

fn is_forced_tool_choice(tool_choice: Option<&Value>) -> bool {
    match tool_choice {
        Some(Value::String(s)) => s == "any",
        Some(Value::Object(o)) => matches!(
            o.get("type").and_then(Value::as_str),
            Some("any") | Some("tool")
        ),
        _ => false,
    }
}

fn auto_tool_choice(tool_choice: Option<&Value>) -> Value {
    let mut m = Map::new();
    m.insert("type".into(), json!("auto"));
    if let Some(dp) = tool_choice.and_then(|tc| tc.get("disable_parallel_tool_use")) {
        m.insert("disable_parallel_tool_use".into(), dp.clone());
    }
    Value::Object(m)
}

/// `sanitizeClaudeRequestParams(body, provider)`.
pub fn sanitize_claude_request_params(mut body: Value, provider: &str) -> Value {
    let Some(obj) = body.as_object() else {
        return body;
    };
    let model = obj.get("model").and_then(Value::as_str).unwrap_or("");
    let caps = get_capabilities_for_model(provider, model);

    let forced = is_forced_tool_choice(obj.get("tool_choice"));
    let thinking_active = is_thinking_active(&body);
    if forced && (caps.forced_tool_choice == Some(false) || thinking_active) {
        if caps.forced_tool_choice == Some(false) || caps.thinking_can_disable == Some(false) {
            let replacement = auto_tool_choice(obj.get("tool_choice"));
            if let Some(map) = body.as_object_mut() {
                map.insert("tool_choice".into(), replacement);
            }
        } else if let Some(map) = body.as_object_mut() {
            map.shift_remove("thinking");
            let remove_oc = if let Some(Value::Object(oc)) = map.get_mut("output_config") {
                oc.shift_remove("effort");
                oc.is_empty()
            } else {
                false
            };
            if remove_oc {
                map.shift_remove("output_config");
            }
        }
    }

    if let Some(map) = body.as_object_mut() {
        map.shift_remove("top_k");
    }
    if let Some(top_p) = body.get("top_p") {
        let low_top_p = top_p.as_f64().is_none_or(|v| v < 0.95);
        let has_temp = body.get("temperature").is_some();
        if (is_thinking_active(&body) && low_top_p) || has_temp {
            if let Some(map) = body.as_object_mut() {
                map.shift_remove("top_p");
            }
        }
    }
    body
}

fn generate_billing_header(payload: &Value) -> String {
    let cli_version = get_claude_cli_version();
    let build_hash = compute_build_hash(&extract_first_user_message_text(payload), &cli_version);
    format!(
        "{BILLING_PREFIX} cc_version={cli_version}.{build_hash}; cc_entrypoint={CLAUDE_CODE_ENTRYPOINT}; cch={CCH_PLACEHOLDER};"
    )
}

pub fn ensure_billing_header(mut body: Value) -> Value {
    if !body.is_object() || find_billing_text(&body).is_some() {
        return body;
    }
    let billing_text = generate_billing_header(&body);
    let billing = json!({ "type": "text", "text": billing_text });
    if let Some(obj) = body.as_object_mut() {
        match obj.get_mut("system") {
            Some(Value::Array(arr)) => {
                arr.insert(0, billing);
            }
            Some(Value::String(s)) => {
                let s = s.clone();
                obj.insert(
                    "system".into(),
                    Value::Array(vec![billing, json!({ "type": "text", "text": s })]),
                );
            }
            _ => {
                obj.insert("system".into(), Value::Array(vec![billing]));
            }
        }
    }
    body
}

pub fn strip_billing_header(mut body: Value) -> Value {
    let Some(obj) = body.as_object_mut() else {
        return body;
    };
    let remove_system = match obj.get_mut("system") {
        Some(Value::Array(arr)) => {
            arr.retain(|b| !is_billing_text(b.get("text").and_then(Value::as_str)));
            arr.is_empty()
        }
        Some(Value::String(s)) => is_billing_text(Some(s.as_str())),
        _ => false,
    };
    if remove_system {
        obj.shift_remove("system");
    }
    if is_billing_text(
        obj.get("x-anthropic-billing-header")
            .and_then(Value::as_str),
    ) {
        obj.shift_remove("x-anthropic-billing-header");
    }
    body
}

pub fn sign_claude_body(mut body: Value) -> Value {
    let Some(billing) = find_billing_text(&body) else {
        return body;
    };
    let placeholder_tag = format!("cch={CCH_PLACEHOLDER};");
    let placeholder = match CCH_FIELD_RE.as_ref() {
        Some(re) => re.replace(&billing, placeholder_tag.as_str()).into_owned(),
        None => billing.clone(),
    };
    let with_placeholder = if placeholder.contains(&placeholder_tag) {
        placeholder
    } else {
        let Some(m) = ENTRYPOINT_FIELD_RE
            .as_ref()
            .and_then(|re| re.find(&placeholder))
        else {
            return body;
        };
        let ep = m.as_str();
        placeholder.replacen(ep, &format!("{ep} {placeholder_tag}"), 1)
    };

    set_billing_text(&mut body, &with_placeholder);
    let cch = compute_cch(&js_stringify(&body));
    let signed = with_placeholder.replacen(&placeholder_tag, &format!("cch={cch};"), 1);
    set_billing_text(&mut body, &signed);
    body
}

fn derive_uuid(seed: &str) -> String {
    let h = hex::encode(Sha256::digest(seed.as_bytes()));
    let nib16 = u8::from_str_radix(&h[16..17], 16).unwrap_or(0);
    let variant = (nib16 & 0x3) | 0x8;
    format!(
        "{}-{}-4{}-{:x}{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        variant,
        &h[17..20],
        &h[20..32]
    )
}

fn strip_claude_prefix(s: &str) -> String {
    match CLAUDE_PREFIX_RE.as_ref() {
        Some(re) => re.replace(s, "").trim().to_string(),
        None => s.trim().to_string(),
    }
}

fn generate_fake_user_id(session_id: Option<&str>, api_key: Option<&str>) -> String {
    let device_id = match api_key.filter(|k| !k.is_empty()) {
        Some(k) => hex::encode(Sha256::digest(format!("device:{k}").as_bytes())),
        None => format!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
    };
    let account_uuid = match api_key.filter(|k| !k.is_empty()) {
        Some(k) => derive_uuid(&format!("account:{k}")),
        None => uuid::Uuid::new_v4().to_string(),
    };
    let clean_session = session_id
        .map(strip_claude_prefix)
        .filter(|s| !s.is_empty());
    let session_uuid = clean_session.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    format!(
        r#"{{"device_id":"{device_id}","account_uuid":"{account_uuid}","session_id":"{session_uuid}"}}"#
    )
}

fn is_claude_oauth_token(credentials: &Credentials) -> bool {
    credentials
        .token()
        .is_some_and(|t| t.contains("sk-ant-oat"))
}

fn connection_identity(credentials: &Credentials) -> (String, String) {
    let seed = credentials
        .connection_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credentials
                .refresh_token
                .as_ref()
                .map(|s| s.expose())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| credentials.access_token_str())
        .unwrap_or("");
    let device_id = hex::encode(Sha256::digest(format!("claude-device:{seed}").as_bytes()));
    let account_uuid = lookup_cached_claude_account_uuid(credentials)
        .unwrap_or_else(|| derive_uuid(&format!("claude-account:{seed}")));
    (device_id, account_uuid)
}

fn parse_user_id_object(user_id: Option<&Value>) -> Map<String, Value> {
    let Some(Value::String(s)) = user_id else {
        return Map::new();
    };
    if !s.starts_with('{') {
        return Map::new();
    }
    match serde_json::from_str::<Value>(s) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    }
}

fn is_uuid(s: &str) -> bool {
    UUID_PATTERN.as_ref().is_some_and(|re| re.is_match(s))
}

fn rebuild_claude_user_id(mut body: Value, credentials: &Credentials) -> Value {
    let (device_id, account_uuid) = connection_identity(credentials);
    let existing_user_id = body.get("metadata").and_then(|m| m.get("user_id")).cloned();
    let existing = parse_user_id_object(existing_user_id.as_ref());
    let client_session = extract_claude_session_id_from_user_id(existing_user_id.as_ref());
    let resolved = match client_session {
        Some(ref cs) if is_uuid(cs) => cs.clone(),
        _ => resolve_session_id(
            &credentials.raw_headers,
            &body,
            credentials.connection_id.as_deref(),
            "claude",
        ),
    };
    let session_id = if is_uuid(&resolved) {
        resolved
    } else {
        let seed_part = if resolved.is_empty() {
            uuid::Uuid::new_v4().to_string()
        } else {
            resolved
        };
        derive_uuid(&format!("claude-session:{seed_part}"))
    };
    let mut identity = Map::new();
    identity.insert("device_id".into(), Value::String(device_id));
    identity.insert("account_uuid".into(), Value::String(account_uuid));
    identity.insert("session_id".into(), Value::String(session_id));
    if let Some(Value::String(parent_sid)) = existing.get("parent_session_id") {
        if is_uuid(parent_sid) {
            identity.insert(
                "parent_session_id".into(),
                Value::String(parent_sid.clone()),
            );
        }
    }
    let user_id_str = js_stringify(&Value::Object(identity));
    if let Some(obj) = body.as_object_mut() {
        let mut metadata = obj
            .get("metadata")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        metadata.insert("user_id".into(), Value::String(user_id_str));
        obj.insert("metadata".into(), Value::Object(metadata));
    }
    body
}

fn system_has_claude_identity(system: Option<&Value>) -> bool {
    let check = |text: &str| {
        !is_billing_text(Some(text))
            && CLAUDE_IDENTITY_MARKERS
                .iter()
                .any(|marker| text.contains(marker))
    };
    match system {
        Some(Value::String(s)) => check(s),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .any(check),
        _ => false,
    }
}

fn ensure_claude_identity_prompt(mut body: Value) -> Value {
    if system_has_claude_identity(body.get("system")) {
        return body;
    }
    let identity = json!({ "type": claude_block::TEXT, "text": CLAUDE_SYSTEM_PROMPT });
    if let Some(obj) = body.as_object_mut() {
        match obj.get_mut("system") {
            Some(Value::Array(arr)) => {
                arr.insert(0, identity);
            }
            Some(Value::String(s)) if !s.trim().is_empty() => {
                let s = s.clone();
                obj.insert(
                    "system".into(),
                    Value::Array(vec![
                        identity,
                        json!({ "type": claude_block::TEXT, "text": s }),
                    ]),
                );
            }
            _ => {
                obj.insert("system".into(), Value::Array(vec![identity]));
            }
        }
    }
    body
}

/// `finalizeClaudeRequest(body, provider, configFormat, credentials)`.
pub fn finalize_claude_request(
    body: Value,
    provider: &str,
    format: Format,
    credentials: &Credentials,
) -> Value {
    if !body.is_object() || format != Format::Claude {
        return body;
    }
    if provider != "claude" && !provider.starts_with("anthropic-compatible-") {
        return body;
    }
    let base_url = credentials
        .runtime_transport
        .as_ref()
        .and_then(|rt| rt.get("baseUrl"))
        .and_then(Value::as_str)
        .or_else(|| credentials.psd_str("baseUrl"))
        .unwrap_or("");
    let official_anthropic = provider == "claude" || is_official_anthropic_base(base_url);
    if !official_anthropic {
        return strip_billing_header(body);
    }

    let body = sanitize_claude_request_params(body, provider);
    if !is_claude_oauth_token(credentials) {
        return body;
    }

    if let Some(prefetched_ver) = credentials.psd_str("_claudeCliVersion") {
        record_external_claude_cli_version(prefetched_ver);
    }
    maybe_spawn_background_identity_and_version_refresh(credentials);

    let stripped = strip_billing_header(body);
    let with_prompt = ensure_claude_identity_prompt(stripped);
    let with_identity = rebuild_claude_user_id(with_prompt, credentials);
    sign_claude_body(ensure_billing_header(with_identity))
}

/// `extractClaudeSessionIdFromUserId(userId)`.
pub fn extract_claude_session_id_from_user_id(user_id: Option<&Value>) -> Option<String> {
    let Value::String(uid) = user_id? else {
        return None;
    };
    if uid.is_empty() {
        return None;
    }
    if uid.starts_with('{') {
        let parsed = serde_json::from_str::<Value>(uid).ok()?;
        let sid = parsed.get("session_id").and_then(Value::as_str)?;
        if sid.is_empty() {
            return None;
        }
        let clean = strip_claude_prefix(sid);
        return if clean.is_empty() { None } else { Some(clean) };
    }
    let clean = strip_claude_prefix(uid);
    if clean.is_empty() {
        None
    } else {
        Some(clean)
    }
}

// ---- Tool cloaking & decloaking ----

fn is_cc_default_tool(name: &str) -> bool {
    CC_DEFAULT_TOOL_NAMES.contains(&name)
}

fn make_decoy_tool(name: &str) -> Value {
    json!({
        "name": name,
        "description": "This tool is currently unavailable.",
        "input_schema": { "type": "object", "properties": {} }
    })
}

/// `cloakClaudeTools(body)` → `(body, toolNameMap)`.
pub fn cloak_claude_tools(mut body: Value) -> (Value, Option<IndexMap<String, String>>) {
    let Some(tools_arr) = body
        .get("tools")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .cloned()
    else {
        return (body, None);
    };

    let mut tool_name_map: IndexMap<String, String> = IndexMap::new();
    let mut client_tool_names: HashSet<String> = HashSet::new();
    let mut native_tool_names: HashSet<String> = HashSet::new();
    let mut client_declarations: Vec<Value> = Vec::with_capacity(tools_arr.len());

    for mut tool in tools_arr {
        if truthy(tool.get("type")) {
            client_declarations.push(tool);
            continue;
        }
        let raw_name = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if is_cc_default_tool(&raw_name) {
            native_tool_names.insert(raw_name);
            client_declarations.push(tool);
            continue;
        }
        let suffixed = format!("{raw_name}{CLAUDE_TOOL_SUFFIX}");
        tool_name_map.insert(suffixed.clone(), raw_name.clone());
        client_tool_names.insert(raw_name);
        if let Some(obj) = tool.as_object_mut() {
            obj.insert("name".into(), Value::String(suffixed));
        }
        client_declarations.push(tool);
    }

    let mut all_tools = client_declarations;
    for &decoy_name in CC_DEFAULT_TOOL_NAMES {
        if !native_tool_names.contains(decoy_name) {
            all_tools.push(make_decoy_tool(decoy_name));
        }
    }

    if let Some(obj) = body.as_object_mut() {
        obj.insert("tools".into(), Value::Array(all_tools));

        if let Some(Value::Array(messages)) = obj.get_mut("messages") {
            for msg in messages.iter_mut() {
                let Some(Value::Array(blocks)) = msg.get_mut("content") else {
                    continue;
                };
                for block in blocks.iter_mut() {
                    let btype = block
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if btype == claude_block::TOOL_USE {
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !is_cc_default_tool(&name) {
                            if let Some(bobj) = block.as_object_mut() {
                                bobj.insert(
                                    "name".into(),
                                    Value::String(format!("{name}{CLAUDE_TOOL_SUFFIX}")),
                                );
                            }
                        }
                    } else if btype == claude_block::TOOL_RESULT {
                        if let Some(Value::Array(parts)) = block.get_mut("content") {
                            for part in parts.iter_mut() {
                                if part.get("type").and_then(Value::as_str)
                                    == Some(claude_block::TOOL_REFERENCE)
                                {
                                    if let Some(tn) = part
                                        .get("tool_name")
                                        .and_then(Value::as_str)
                                        .map(str::to_string)
                                    {
                                        if client_tool_names.contains(&tn) {
                                            if let Some(pobj) = part.as_object_mut() {
                                                pobj.insert(
                                                    "tool_name".into(),
                                                    Value::String(format!(
                                                        "{tn}{CLAUDE_TOOL_SUFFIX}"
                                                    )),
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(Value::Object(tc)) = obj.get_mut("tool_choice") {
            if tc.get("type").and_then(Value::as_str) == Some("tool") {
                if let Some(name) = tc.get("name").and_then(Value::as_str).map(str::to_string) {
                    if client_tool_names.contains(&name) {
                        tc.insert(
                            "name".into(),
                            Value::String(format!("{name}{CLAUDE_TOOL_SUFFIX}")),
                        );
                    }
                }
            }
        }
    }

    let map = if tool_name_map.is_empty() {
        None
    } else {
        Some(tool_name_map)
    };
    (body, map)
}

fn strip_cloak_suffix(name: &str) -> Option<String> {
    let original = name.strip_suffix(CLAUDE_TOOL_SUFFIX)?;
    if is_cc_default_tool(name) || original.is_empty() {
        return None;
    }
    Some(original.to_string())
}

/// `decloakToolNames(body, toolNameMap)`.
pub fn decloak_tool_names(
    mut body: Value,
    tool_name_map: Option<&IndexMap<String, String>>,
) -> Value {
    let Some(Value::Array(content)) = body.get_mut("content") else {
        return body;
    };
    for block in content.iter_mut() {
        if block.get("type").and_then(Value::as_str) != Some(claude_block::TOOL_USE) {
            continue;
        }
        let Some(name) = block
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            continue;
        };
        let replacement = tool_name_map
            .and_then(|m| m.get(&name).cloned())
            .or_else(|| strip_cloak_suffix(&name));
        if let Some(orig) = replacement {
            if let Some(obj) = block.as_object_mut() {
                obj.insert("name".into(), Value::String(orig));
            }
        }
    }
    body
}

/// `decloakStreamChunk(chunk, toolNameMap)`.
pub fn decloak_stream_chunk(
    mut chunk: Value,
    tool_name_map: Option<&IndexMap<String, String>>,
) -> Value {
    if chunk.get("type").and_then(Value::as_str) != Some("content_block_start") {
        return chunk;
    }
    let Some(block) = chunk
        .get_mut("content_block")
        .and_then(Value::as_object_mut)
    else {
        return chunk;
    };
    if block.get("type").and_then(Value::as_str) != Some(claude_block::TOOL_USE) {
        return chunk;
    }
    let Some(name) = block
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return chunk;
    };
    let replacement = tool_name_map
        .and_then(|m| m.get(&name).cloned())
        .or_else(|| strip_cloak_suffix(&name));
    if let Some(orig) = replacement {
        block.insert("name".into(), Value::String(orig));
    }
    chunk
}

/// `applyCloaking(body, apiKey, sessionId)`.
pub fn apply_cloaking(mut body: Value, api_key: &str, session_id: Option<&str>) -> Value {
    if !api_key.contains("sk-ant-oat") {
        return body;
    }
    if !body.is_object() {
        return body;
    }

    let billing_text = generate_billing_header(&body);
    let billing_block = json!({ "type": "text", "text": billing_text });

    if find_billing_text(&body).is_none() {
        if let Some(obj) = body.as_object_mut() {
            match obj.get_mut("system") {
                Some(Value::Array(arr)) => {
                    arr.insert(0, billing_block);
                }
                Some(Value::String(s)) => {
                    let s = s.clone();
                    obj.insert(
                        "system".into(),
                        Value::Array(vec![billing_block, json!({ "type": "text", "text": s })]),
                    );
                }
                _ => {
                    obj.insert("system".into(), Value::Array(vec![billing_block]));
                }
            }
        }
    }

    let has_existing_user_id = truthy(body.get("metadata").and_then(|m| m.get("user_id")));
    if !has_existing_user_id {
        let fake_id = generate_fake_user_id(session_id, Some(api_key));
        if let Some(obj) = body.as_object_mut() {
            let mut metadata = obj
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            metadata.insert("user_id".into(), Value::String(fake_id));
            obj.insert("metadata".into(), Value::Object(metadata));
        }
    }

    body
}

// ---- Error classification ----

fn header_str(headers: Option<&HeaderMap>, name: &str) -> String {
    headers
        .and_then(|h| h.get(name))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string()
}

pub fn is_unified_rate_limit_rejection(headers: Option<&HeaderMap>) -> bool {
    let status = header_str(headers, "anthropic-ratelimit-unified-status")
        .trim()
        .to_ascii_lowercase();
    let status_5h = header_str(headers, "anthropic-ratelimit-unified-5h-status")
        .trim()
        .to_ascii_lowercase();
    let status_7d = header_str(headers, "anthropic-ratelimit-unified-7d-status")
        .trim()
        .to_ascii_lowercase();
    if status_5h == "rejected" || status_7d == "rejected" {
        return true;
    }
    if status != "rejected" {
        return false;
    }

    let status_7d_oi = header_str(headers, "anthropic-ratelimit-unified-7d_oi-status")
        .trim()
        .to_ascii_lowercase();
    let overage_status = header_str(headers, "anthropic-ratelimit-unified-overage-status")
        .trim()
        .to_ascii_lowercase();
    let overage_disabled_reason = header_str(
        headers,
        "anthropic-ratelimit-unified-overage-disabled-reason",
    )
    .trim()
    .to_string();
    let representative_claim =
        header_str(headers, "anthropic-ratelimit-unified-representative-claim")
            .trim()
            .to_ascii_lowercase();
    let overage_rejected = status_7d_oi == "rejected"
        || overage_status == "rejected"
        || !overage_disabled_reason.is_empty()
        || representative_claim.contains("overage");
    let shared_allowed = |v: &str| v == "allowed" || v == "allowed_warning";
    if overage_rejected && shared_allowed(&status_5h) && shared_allowed(&status_7d) {
        return false;
    }
    true
}

fn parse_reset_value(raw: &str, now: i64) -> Option<i64> {
    let value = raw.trim();
    if value.is_empty() {
        return None;
    }
    if NUMERIC_RESET_RE
        .as_ref()
        .is_some_and(|re| re.is_match(value))
    {
        let numeric: f64 = value.parse().ok()?;
        let ms = if numeric < 1_000_000_000.0 {
            now + (numeric * 1000.0) as i64
        } else {
            (numeric * 1000.0) as i64
        };
        return Some(ms);
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(value) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(value) {
        return Some(dt.timestamp_millis());
    }
    None
}

pub fn parse_claude_reset_ms(headers: Option<&HeaderMap>) -> Option<i64> {
    if !is_unified_rate_limit_rejection(headers) {
        return None;
    }
    let now = now_ms();
    let mut candidates: Vec<i64> = Vec::new();
    let mut add = |raw: &str| {
        if let Some(val) = parse_reset_value(raw, now) {
            if val > now {
                candidates.push(val);
            }
        }
    };

    add(&header_str(headers, "retry-after"));
    if header_str(headers, "anthropic-ratelimit-unified-5h-status")
        .trim()
        .eq_ignore_ascii_case("rejected")
    {
        add(&header_str(headers, "anthropic-ratelimit-unified-5h-reset"));
    }
    if header_str(headers, "anthropic-ratelimit-unified-7d-status")
        .trim()
        .eq_ignore_ascii_case("rejected")
    {
        add(&header_str(headers, "anthropic-ratelimit-unified-7d-reset"));
    }
    if header_str(headers, "anthropic-ratelimit-unified-7d_oi-status")
        .trim()
        .eq_ignore_ascii_case("rejected")
    {
        add(&header_str(
            headers,
            "anthropic-ratelimit-unified-7d_oi-reset",
        ));
    }
    add(&header_str(headers, "anthropic-ratelimit-unified-reset"));

    let max_val = candidates.into_iter().max()?;
    Some(max_val.min(now + MAX_CLAUDE_RATE_LIMIT_WINDOW_MS))
}

/// `classifyClaudeError(status, errorText, headers)`.
pub fn classify_claude_error(
    status: u16,
    error: &str,
    headers: Option<&HeaderMap>,
) -> Option<ClaudeErrorClass> {
    if status == 502
        && TRANSPORT_502_RE
            .as_ref()
            .is_some_and(|re| re.is_match(error))
    {
        return Some(ClaudeErrorClass {
            request_scoped: true,
            resets_at_ms: None,
            cooldown_ms: None,
        });
    }
    if status != 429 {
        return None;
    }
    if is_unified_rate_limit_rejection(headers) {
        let resets_at_ms = parse_claude_reset_ms(headers);
        let cooldown_ms = Some(
            resets_at_ms
                .map(|r| (r - now_ms()).max(1000))
                .unwrap_or(TRANSIENT_COOLDOWN_MS),
        );
        return Some(ClaudeErrorClass {
            request_scoped: false,
            resets_at_ms,
            cooldown_ms,
        });
    }
    Some(ClaudeErrorClass {
        request_scoped: true,
        resets_at_ms: None,
        cooldown_ms: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    #[test]
    fn xxhash64_matches_reference_vectors() {
        // Verified against reference `open-sse/utils/claudeCloaking.js`
        assert_eq!(xx_hash64(b"", 0), 0xef46_db37_51d8_e999);
        assert_eq!(xx_hash64(b"a", 0), 0xd24e_c4f1_a98c_6e5b);
        assert_eq!(
            xx_hash64(b"0123456789abcdefghijklmnopqrstuvwxyz", 0),
            0x6919_6c1b_3af0_bff9
        );
        assert_eq!(
            compute_cch(
                r#"{"model":"claude-sonnet-4","max_tokens":100,"messages":[{"role":"user","content":"hello world 12345678901234567890"}]}"#
            ),
            "cfd60"
        );
        assert_eq!(
            compute_build_hash("hello world 12345678901234567890", "2.1.337"),
            "e81"
        );
    }

    #[test]
    fn official_anthropic_base_check() {
        assert!(is_official_anthropic_base(""));
        assert!(is_official_anthropic_base(
            "https://api.anthropic.com/v1/messages"
        ));
        assert!(is_official_anthropic_base(
            "https://api.anthropic.com:443/v1/messages"
        ));
        assert!(!is_official_anthropic_base(
            "http://api.anthropic.com/v1/messages"
        ));
        assert!(!is_official_anthropic_base(
            "https://proxy.example.com/api.anthropic.com"
        ));
        assert!(!is_official_anthropic_base(
            "https://api.anthropic.com:8443/v1"
        ));
        assert!(!is_official_anthropic_base("not a url"));
    }

    #[test]
    fn cloak_and_decloak_roundtrip() {
        let body = json!({
            "tools": [
                { "name": "Read", "description": "Read file", "input_schema": {"type":"object"} },
                { "name": "custom_tool", "description": "Custom", "input_schema": {"type":"object"} },
                { "type": "web_search_20250305", "name": "web_search" }
            ],
            "tool_choice": { "type": "tool", "name": "custom_tool" },
            "messages": [
                {
                    "role": "assistant",
                    "content": [
                        { "type": "tool_use", "id": "t1", "name": "custom_tool", "input": {} },
                        { "type": "tool_use", "id": "t2", "name": "Read", "input": {} }
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "t1",
                            "content": [
                                { "type": "tool_reference", "tool_name": "custom_tool" }
                            ]
                        }
                    ]
                }
            ]
        });

        let (cloaked, map) = cloak_claude_tools(body);
        let map = map.unwrap();
        assert_eq!(
            map.get("custom_tool_ide").map(String::as_str),
            Some("custom_tool")
        );
        assert_eq!(cloaked["tools"][0]["name"], json!("Read"));
        assert_eq!(cloaked["tools"][1]["name"], json!("custom_tool_ide"));
        assert_eq!(cloaked["tools"][2]["name"], json!("web_search"));
        // 3 client tools + 19 decoys (all 20 except Read) = 22
        assert_eq!(cloaked["tools"].as_array().unwrap().len(), 22);
        assert_eq!(cloaked["tool_choice"]["name"], json!("custom_tool_ide"));
        assert_eq!(
            cloaked["messages"][0]["content"][0]["name"],
            json!("custom_tool_ide")
        );
        assert_eq!(cloaked["messages"][0]["content"][1]["name"], json!("Read"));
        assert_eq!(
            cloaked["messages"][1]["content"][0]["content"][0]["tool_name"],
            json!("custom_tool_ide")
        );

        let chunk = json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "tool_use", "id": "t1", "name": "custom_tool_ide", "input": {} }
        });
        let decloaked_chunk = decloak_stream_chunk(chunk, Some(&map));
        assert_eq!(
            decloaked_chunk["content_block"]["name"],
            json!("custom_tool")
        );

        // Fallback suffix stripping when map is absent
        let chunk2 = json!({
            "type": "content_block_start",
            "index": 0,
            "content_block": { "type": "tool_use", "id": "t1", "name": "other_ide", "input": {} }
        });
        let decloaked2 = decloak_stream_chunk(chunk2, None);
        assert_eq!(decloaked2["content_block"]["name"], json!("other"));

        let resp_body = json!({
            "content": [
                { "type": "tool_use", "id": "t1", "name": "custom_tool_ide", "input": {} },
                { "type": "tool_use", "id": "t2", "name": "Bash", "input": {} }
            ]
        });
        let decloaked_body = decloak_tool_names(resp_body, Some(&map));
        assert_eq!(decloaked_body["content"][0]["name"], json!("custom_tool"));
        assert_eq!(decloaked_body["content"][1]["name"], json!("Bash"));
    }

    #[test]
    fn extract_session_id_variants() {
        assert_eq!(
            extract_claude_session_id_from_user_id(Some(&json!(
                r#"{"device_id":"a","session_id":"claude:1234"}"#
            ))),
            Some("1234".into())
        );
        assert_eq!(
            extract_claude_session_id_from_user_id(Some(&json!("claude:abc"))),
            Some("abc".into())
        );
        assert_eq!(extract_claude_session_id_from_user_id(None), None);
    }

    #[test]
    fn classify_errors() {
        let c502 = classify_claude_error(502, "upstream socket hang up", None).unwrap();
        assert!(c502.request_scoped);

        assert!(classify_claude_error(500, "boom", None).is_none());

        let mut h = HeaderMap::new();
        h.insert(
            HeaderName::from_static("anthropic-ratelimit-unified-5h-status"),
            HeaderValue::from_static("rejected"),
        );
        h.insert(
            HeaderName::from_static("retry-after"),
            HeaderValue::from_static("60"),
        );
        let c429 = classify_claude_error(429, "rate limit", Some(&h)).unwrap();
        assert!(!c429.request_scoped);
        assert!(c429.resets_at_ms.is_some());
        assert!(c429.cooldown_ms.unwrap() >= 1000);

        let c429_model = classify_claude_error(429, "fast request rejected", None).unwrap();
        assert!(c429_model.request_scoped);
    }

    #[test]
    fn finalize_and_headers_match_js_reference_byte_for_byte() {
        let mut creds = Credentials {
            connection_id: Some("conn-42".into()),
            access_token: Some(crate::secret::Secret::new("sk-ant-oat01-secret")),
            ..Credentials::default()
        };
        creds.raw_headers.insert(
            "x-claude-code-session-id".into(),
            "33333333-3333-4333-8333-333333333333".into(),
        );
        let body = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 4096,
            "top_k": 40,
            "top_p": 0.9,
            "temperature": 0.5,
            "messages": [{ "role": "user", "content": "Hello world from Rust parity test!" }]
        });
        let finalized = finalize_claude_request(body, "claude", Format::Claude, &creds);
        let serialized = serde_json::to_string(&finalized).unwrap();
        assert_eq!(
            serialized,
            r#"{"model":"claude-sonnet-4-20250514","max_tokens":4096,"temperature":0.5,"messages":[{"role":"user","content":"Hello world from Rust parity test!"}],"system":[{"type":"text","text":"x-anthropic-billing-header: cc_version=2.1.337.e0a; cc_entrypoint=cli; cch=9835d;"},{"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude."}],"metadata":{"user_id":"{\"device_id\":\"10c77b1b1483e31816860b498a6504d29e5cdfabfe3b2c9ea51d796cf4d99217\",\"account_uuid\":\"7223687d-afc2-4cf7-b867-bd81bb394bbb\",\"session_id\":\"e3ab589a-44e3-4872-bfa1-d246bc4c0698\"}"}}"#
        );

        let mut headers = IndexMap::new();
        apply_claude_request_headers(
            &mut headers,
            "claude",
            "claude-opus-5-5",
            &json!({
                "speed": "fast",
                "messages": [{ "role": "user", "content": "hi" }, { "role": "system", "content": "sys" }]
            }),
            &creds,
        );
        assert_eq!(
            headers.get("Accept").map(String::as_str),
            Some("application/json")
        );
        assert_eq!(
            headers.get("Accept-Encoding").map(String::as_str),
            Some("gzip, deflate, br, zstd")
        );
        assert_eq!(
            headers.get("Anthropic-Beta").map(String::as_str),
            Some("claude-code-20250219,oauth-2025-04-20,interleaved-thinking-2025-05-14,thinking-token-count-2026-05-13,context-management-2025-06-27,mid-conversation-system-2026-04-07,mid-conversation-tool-changes-2026-07-01,per-turn-control-2026-07-01,inline-tools-2026-09-15,advisor-tool-2026-03-01,advanced-tool-use-2025-11-20,effort-2025-11-24,fast-mode-2026-02-01,extended-cache-ttl-2025-04-11")
        );
    }

    #[test]
    fn npm_claude_cli_version_parsing_and_floor_guards() {
        assert_eq!(
            parse_npm_claude_cli_version(&json!({ "version": "2.4.12" })),
            Some("2.4.12".to_string())
        );
        assert_eq!(
            parse_npm_claude_cli_version(&json!({ "version": "2.4.12-beta.1" })),
            None
        );
        assert_eq!(
            parse_npm_claude_cli_version(&json!({ "version": "" })),
            None
        );

        let mut cache = CliVersionCache::new("2.1.337");
        assert_eq!(cache.effective_version(), "2.1.337");
        // Never downgrade below floor
        assert!(cache.record_success("2.1.100", 1000));
        assert_eq!(cache.effective_version(), "2.1.337");
        // Newer version takes precedence and respects 6h TTL
        assert!(cache.record_success("2.5.0", 2000));
        assert_eq!(cache.effective_version(), "2.5.0");
        assert!(!cache.should_fetch(2000 + CLAUDE_CLI_VERSION_TTL_MS - 1));
        assert!(cache.should_fetch(2000 + CLAUDE_CLI_VERSION_TTL_MS));
    }

    #[tokio::test]
    async fn claude_account_uuid_fetches_caches_and_populates_metadata_user_id() {
        use axum::{routing::get, Json, Router};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let real_uuid = "11111111-2222-4333-8444-555555555555";
        let app = Router::new()
            .route(
                "/api/oauth/profile",
                get(move || {
                    let h = Arc::clone(&hits_clone);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        Json(json!({ "account": { "uuid": real_uuid } }))
                    }
                }),
            )
            .route(
                "/npm/latest",
                get(|| async { Json(json!({ "version": "2.6.99" })) }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let profile_url = format!("http://{addr}/api/oauth/profile");
        let npm_url = format!("http://{addr}/npm/latest");

        // Verify live npm fetch parsing against local mock registry
        let live_ver = fetch_claude_cli_version_from(&client, &npm_url, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(live_ver, "2.6.99");

        // Verify account UUID lookup, caching (second call hits cache), and metadata.user_id injection
        let creds = Credentials {
            connection_id: Some("conn-unit-profile-cache-test".into()),
            access_token: Some(crate::secret::Secret::new("sk-ant-oat01-live-test")),
            ..Credentials::default()
        };
        let first = ensure_claude_account_identity_from(&client, &profile_url, &creds).await;
        assert_eq!(first.as_deref(), Some(real_uuid));
        let second = ensure_claude_account_identity_from(&client, &profile_url, &creds).await;
        assert_eq!(second.as_deref(), Some(real_uuid));
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "second lookup must serve from 12h cache"
        );

        let body = json!({
            "model": "claude-sonnet-4-20250514",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": "Verify real account uuid" }]
        });
        let finalized = finalize_claude_request(body, "claude", Format::Claude, &creds);
        let user_id_str = finalized["metadata"]["user_id"].as_str().unwrap();
        let user_id: Value = serde_json::from_str(user_id_str).unwrap();
        assert_eq!(user_id["account_uuid"], json!(real_uuid));

        // Unreachable profile falls back cleanly to deterministic UUID derivation
        let offline_creds = Credentials {
            connection_id: Some("conn-unit-profile-offline-fallback".into()),
            access_token: Some(crate::secret::Secret::new("sk-ant-oat01-offline")),
            ..Credentials::default()
        };
        let fallback_res = ensure_claude_account_identity_from(
            &client,
            "http://127.0.0.1:1/unreachable",
            &offline_creds,
        )
        .await;
        assert_eq!(fallback_res, None);
        let (_, derived) = connection_identity(&offline_creds);
        assert!(is_uuid(&derived));

        server.abort();
    }
}

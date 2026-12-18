//! Pure-HTTP Web Provider Executors:
//! - `deepseek-web`: 23-round Keccak `DeepSeekHashV1` PoW solver, `/users/current` token exchange,
//!   `/chat_session/create`, `/chat/create_pow_challenge`, `/chat/completion` SSE normalization +
//!   750ms `FINISHED` drain terminator, and `<tool>` / DSML tool-call translation
//!   (reference: `open-sse/lib/deepseek-pow-hash.js`, `open-sse/lib/deepseek-pow.js`,
//!   `open-sse/executors/deepseek-web.js`, `open-sse/executors/deepseek-web/{pow,stream-format}.js`,
//!   `open-sse/executors/deepseek-web-done-terminator.js`,
//!   `open-sse/translator/{deepseekWebTools,deepseekWebToolBinding}.js`).
//! - `perplexity-web`: pure-HTTP cookie SSE client for `/rest/sse/perplexity_ask`, model/thinking
//!   mapping, FNV-1a follow-up session cache, and SSE delta/thinking/citation parsing
//!   (reference: `open-sse/executors/perplexity-web.js`).
//! - `uc-web`: pure-HTTP Clerk `__client` -> `__session` JWT minting + cookie rotation tracking,
//!   `/v2/image-gen` & `/image_to_video` + signed-URL upload + HEAD polling
//!   (reference: `open-sse/executors/uc-web.js`).
//! - `veoaifree-web`: pure-HTTP WordPress `admin-ajax.php` CSRF nonce + image/video generation +
//!   SSRF-safe MP4 artifact download with retry
//!   (reference: `open-sse/executors/veoaifree-web.js`).
//! - `chatgpt-web` pure-HTTP subset: FNV-1a Sentinel PoW solver, `delta_encoding: v1` JSON patch
//!   decoder, `/backend-api/f/conversation` chat + tool binding, image sniffing/attachment validation,
//!   and `picture_v2` image generation
//!   (reference: `open-sse/executors/chatgpt-web/{chatHttp,imageGenHttp,sentinel,deltaV1,attachments,imageSniff,adapter}.js`,
//!   `open-sse/executors/chatgpt-web.js`, `open-sse/executors/chatgptWebTools.js`).

use crate::config::RuntimeConfig;
use crate::executor::default::ExecuteRequest;
use crate::executor::providers::{build_synthetic_json_response, build_synthetic_response};
use crate::executor::{ExecuteResponse, ExecutorError, HttpClients};
use crate::formats::Format;
use crate::registry;
use crate::translator::concerns::web_tools::{
    generate_tool_nonce, get_requested_tool_names, parse_loose_json_object,
    parse_tool_calls_from_text_full, resolve_requested_tool_name,
    serialize_tools_to_prompt_with_nonce, RequestedToolName,
};
use crate::types::Credentials;
use base64::Engine;
use bytes::Bytes;
use chrono::{Local, Utc};
use futures_util::StreamExt;
use indexmap::IndexMap;
use rand::Rng;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::Client;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use url::Url;
use uuid::Uuid;

// ─────────────────────────────────────────────────────────────────────────────
// Public Dispatcher
// ─────────────────────────────────────────────────────────────────────────────

/// Returns `true` when `provider` is handled by this pure-HTTP web executor module.
pub fn handles_provider(provider: &str) -> bool {
    matches!(
        provider,
        "deepseek-web" | "perplexity-web" | "uc-web" | "veoaifree-web" | "chatgpt-web"
    )
}

/// Execute a request against one of the pure-HTTP web providers.
pub async fn execute_provider(
    provider: &str,
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    match provider {
        "deepseek-web" => execute_deepseek_web(clients, cfg, req).await,
        "perplexity-web" => execute_perplexity_web(clients, cfg, req).await,
        "uc-web" => execute_uc_web(clients, cfg, req).await,
        "veoaifree-web" => execute_veoaifree_web(clients, cfg, req).await,
        "chatgpt-web" => execute_chatgpt_web(clients, cfg, req).await,
        other => Err(ExecutorError::Config(format!(
            "Unsupported pure-HTTP web provider: {other}"
        ))),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared HTTP / SSE / String Utilities
// ─────────────────────────────────────────────────────────────────────────────

const SSE_DONE: &str = "data: [DONE]\n\n";

fn sse_headers_no_buffer() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        reqwest::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    headers
}

fn sse_chunk_line(payload: &Value) -> String {
    format!("data: {payload}\n\n")
}

fn build_sse_response_from_string(body: String) -> reqwest::Response {
    build_synthetic_response(200, &sse_headers_no_buffer(), reqwest::Body::from(body))
}

fn build_sse_response_from_rx(
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> reqwest::Response {
    let stream = ReceiverStream::new(rx);
    build_synthetic_response(
        200,
        &sse_headers_no_buffer(),
        reqwest::Body::wrap_stream(stream),
    )
}

fn build_upstream_error_json(
    status: u16,
    message: &str,
    err_type: &str,
    code: Option<Value>,
) -> reqwest::Response {
    let mut err = Map::new();
    err.insert("message".into(), Value::String(message.to_string()));
    err.insert("type".into(), Value::String(err_type.to_string()));
    if let Some(c) = code {
        err.insert("code".into(), c);
    }
    build_synthetic_json_response(status, &json!({ "error": Value::Object(err) }))
}

fn build_header_map(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            out.insert(name, val);
        }
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

fn now_epoch_secs() -> i64 {
    Utc::now().timestamp()
}

fn now_epoch_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn random_base36_suffix(len: usize) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut rng = rand::rng();
    let mut out = String::with_capacity(len);
    for _ in 0..len {
        let idx = rng.random_range(0..ALPHABET.len());
        if let Some(&b) = ALPHABET.get(idx) {
            out.push(b as char);
        }
    }
    out
}

fn parse_cookie_jar(header: &str) -> IndexMap<String, String> {
    let mut jar = IndexMap::new();
    for part in header.split(';') {
        if let Some((name, val)) = part.split_once('=') {
            let trimmed_name = name.trim();
            if !trimmed_name.is_empty() {
                jar.insert(trimmed_name.to_string(), val.trim().to_string());
            }
        }
    }
    jar
}

fn build_cookie_header(jar: &IndexMap<String, String>) -> String {
    jar.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn read_set_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        let pair = raw.split(';').next().unwrap_or("");
        if let Some((k, v)) = pair.split_once('=') {
            if k.trim() == name {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let standard = payload_b64.replace('-', "+").replace('_', "/");
    let pad = (4 - (standard.len() % 4)) % 4;
    let padded = format!("{standard}{}", "=".repeat(pad));
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()?;
    serde_json::from_slice::<Value>(&decoded).ok()
}

fn strip_markdown_images(text: &str) -> String {
    static MD_IMG_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"!\[[^\]]*\]\([^\)]*\)").ok());
    match MD_IMG_RE.as_ref() {
        Some(re) => re.replace_all(text, "").into_owned(),
        None => text.to_string(),
    }
}

fn strip_ranges_lines(text: &str, ranges: &[(usize, usize)]) -> String {
    static TRIPLE_NL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\n{3,}").ok());
    let mut content = text.to_string();
    let mut sorted = ranges.to_vec();
    sorted.sort_by(|a, b| b.0.cmp(&a.0));
    for (r_start, r_end) in sorted {
        if r_start > r_end || r_end > content.len() {
            continue;
        }
        if !content.is_char_boundary(r_start) || !content.is_char_boundary(r_end) {
            continue;
        }
        let line_start = content
            .get(..r_start)
            .and_then(|p| p.rfind('\n'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let next_nl = content
            .get(r_end..)
            .and_then(|s| s.find('\n'))
            .map(|rel| r_end + rel);
        let line_end = next_nl.unwrap_or(content.len());
        let before = content.get(line_start..r_start).unwrap_or("");
        let after = content.get(r_end..line_end).unwrap_or("");
        let remove_whole = before.trim().is_empty() && after.trim().is_empty();
        let start = if remove_whole { line_start } else { r_start };
        let end = if remove_whole {
            next_nl.map(|nl| nl + 1).unwrap_or(line_end)
        } else {
            r_end
        };
        if let (Some(head), Some(tail)) = (content.get(..start), content.get(end..)) {
            content = format!("{head}{tail}");
        }
    }
    let collapsed = match TRIPLE_NL.as_ref() {
        Some(re) => re.replace_all(&content, "\n\n").into_owned(),
        None => content,
    };
    collapsed.trim().to_string()
}

fn to_args_json_string(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "{}".to_string(),
        Some(Value::String(s)) => {
            if let Some(obj) = parse_loose_json_object(s) {
                Value::Object(obj).to_string()
            } else {
                s.clone()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn build_tool_reminder(tool_prompt: &str) -> String {
    let names: Vec<&str> = tool_prompt
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix("- ")?;
            let name = rest.split(':').next().unwrap_or(rest).trim();
            if name.is_empty() {
                None
            } else {
                Some(name)
            }
        })
        .collect();
    let suffix = if names.is_empty() {
        String::new()
    } else {
        format!(": {}", names.join(", "))
    };
    format!(
        "\n\n[Client protocol reminder: the client-tool contract in the system instructions is active in this conversation. These client tools ARE available via the <tool> block protocol{suffix}.]"
    )
}

/// Dual-placement tool contract injection (`prepareToolMessages` in `webTools.js`).
fn prepare_web_tool_messages(
    body: &Value,
    messages: &[Value],
) -> (bool, Vec<Value>, Vec<Value>, String) {
    let requested_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if requested_tools.is_empty() {
        return (false, requested_tools, messages.to_vec(), String::new());
    }
    let nonce = generate_tool_nonce();
    let tool_prompt = serialize_tools_to_prompt_with_nonce(&requested_tools, &nonce);
    if tool_prompt.is_empty() {
        return (true, requested_tools, messages.to_vec(), nonce);
    }

    let mut effective = messages.to_vec();
    let reminder = build_tool_reminder(&tool_prompt);
    for msg in effective.iter_mut().rev() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        if let Some(obj) = msg.as_object_mut() {
            match obj.get("content").cloned() {
                Some(Value::String(s)) => {
                    obj.insert("content".into(), Value::String(format!("{s}{reminder}")));
                }
                Some(Value::Array(mut arr)) => {
                    arr.push(json!({ "type": "text", "text": reminder }));
                    obj.insert("content".into(), Value::Array(arr));
                }
                _ => {}
            }
        }
        break;
    }
    effective.push(json!({ "role": "system", "content": tool_prompt }));
    (true, requested_tools, effective, nonce)
}

// ─────────────────────────────────────────────────────────────────────────────
// Section 1: DeepSeekHashV1 (23-round Keccak SHA3-256) & DeepSeek Web Executor
// ─────────────────────────────────────────────────────────────────────────────

const DEEPSEEK_POW_ROUNDS: usize = 23;
const DEEPSEEK_POW_BLOCK: usize = 136;
pub const MAX_DEEPSEEK_POW_DIFFICULTY: u64 = 250_000;
const DEEPSEEK_POW_MAX_SALT_LEN: usize = 1024;
const DEEPSEEK_POW_TIMEOUT_MS: u64 = 10_000;
const DEEPSEEK_FINISHED_DRAIN_MS: u64 = 750;
const DEEPSEEK_WEB_BASE: &str = "https://chat.deepseek.com";
const DEEPSEEK_API_BASE: &str = "https://chat.deepseek.com/api";
const DEEPSEEK_COMPLETION_URL: &str = "https://chat.deepseek.com/api/v0/chat/completion";
const DEEPSEEK_DEFAULT_AUTO_HISTORY_WINDOW: usize = 20;
const DEEPSEEK_CACHE_MAX_SIZE: usize = 100;

struct DeepSeekKeccakTables {
    pi: [usize; 24],
    rotl: [u32; 24],
    iota_h: [u32; 24],
    iota_l: [u32; 24],
}

static DEEPSEEK_KECCAK_TABLES: LazyLock<DeepSeekKeccakTables> = LazyLock::new(|| {
    let mut pi = [0usize; 24];
    let mut rotl = [0u32; 24];
    let mut iota_h = [0u32; 24];
    let mut iota_l = [0u32; 24];

    let mut r: u64 = 1;
    let mut x: usize = 1;
    let mut y: usize = 0;
    for round in 0..24usize {
        let nx = y;
        let ny = (2 * x + 3 * y) % 5;
        x = nx;
        y = ny;
        if let Some(slot) = pi.get_mut(round) {
            *slot = 2 * (5 * y + x);
        }
        if let Some(slot) = rotl.get_mut(round) {
            *slot = (((round + 1) * (round + 2)) / 2 % 64) as u32;
        }
        let mut t: u64 = 0;
        for j in 0..7u32 {
            r = ((r << 1) ^ ((r >> 7) * 0x71)) % 256;
            if (r & 2) != 0 {
                t ^= 1u64 << ((1u64 << j) - 1);
            }
        }
        if let Some(slot) = iota_h.get_mut(round) {
            *slot = (t & 0xFFFF_FFFF) as u32;
        }
        if let Some(slot) = iota_l.get_mut(round) {
            *slot = ((t >> 32) & 0xFFFF_FFFF) as u32;
        }
    }

    DeepSeekKeccakTables {
        pi,
        rotl,
        iota_h,
        iota_l,
    }
});

#[inline]
fn ds_rotl_sh(h: u32, l: u32, s: u32) -> u32 {
    if s == 0 {
        h
    } else if s >= 32 {
        l
    } else {
        (h << s) | (l >> (32 - s))
    }
}

#[inline]
fn ds_rotl_sl(h: u32, l: u32, s: u32) -> u32 {
    if s == 0 {
        l
    } else if s >= 32 {
        h
    } else {
        (l << s) | (h >> (32 - s))
    }
}

#[inline]
fn ds_rotl_bh(h: u32, l: u32, s: u32) -> u32 {
    let d = s.saturating_sub(32);
    if d == 0 {
        l
    } else if d >= 32 {
        h
    } else {
        (l << d) | (h >> (64 - s))
    }
}

#[inline]
fn ds_rotl_bl(h: u32, l: u32, s: u32) -> u32 {
    let d = s.saturating_sub(32);
    if d == 0 {
        h
    } else if d >= 32 {
        l
    } else {
        (h << d) | (l >> (64 - s))
    }
}

#[inline]
fn ds_rotl_h(h: u32, l: u32, s: u32) -> u32 {
    if s > 32 {
        ds_rotl_bh(h, l, s)
    } else {
        ds_rotl_sh(h, l, s)
    }
}

#[inline]
fn ds_rotl_l(h: u32, l: u32, s: u32) -> u32 {
    if s > 32 {
        ds_rotl_bl(h, l, s)
    } else {
        ds_rotl_sl(h, l, s)
    }
}

/// Exact 23-round Keccak-f[1600] permutation matching `open-sse/lib/deepseek-pow-hash.js`.
///
/// Operates on the 50 little-endian `u32` words overlaid onto the 200-byte sponge buffer
/// (note: round 0 is skipped when `rounds == 23`, and `h`/`l` intentionally follow the
/// noble-hashes split-word convention used by DeepSeek's reference JS).
fn deepseek_keccak_p(state_bytes: &mut [u8; 200], rounds: usize) {
    let tables = &*DEEPSEEK_KECCAK_TABLES;
    let mut s = [0u32; 50];
    for (dst, chunk) in s.iter_mut().zip(state_bytes.chunks_exact(4)) {
        if let Ok(arr) = <[u8; 4]>::try_from(chunk) {
            *dst = u32::from_le_bytes(arr);
        }
    }

    let mut b = [0u32; 10];
    let start_round = 24usize.saturating_sub(rounds);
    for round in start_round..24usize {
        // Theta parity
        b.fill(0);
        for row in s.chunks_exact(10) {
            for (dst, &val) in b.iter_mut().zip(row.iter()) {
                *dst ^= val;
            }
        }
        // Theta diffusion
        for x in (0..10usize).step_by(2) {
            let idx1 = (x + 8) % 10;
            let idx0 = (x + 2) % 10;
            let b0 = b.get(idx0).copied().unwrap_or(0);
            let b1 = b.get(idx0 + 1).copied().unwrap_or(0);
            let th = ds_rotl_h(b0, b1, 1) ^ b.get(idx1).copied().unwrap_or(0);
            let tl = ds_rotl_l(b0, b1, 1) ^ b.get(idx1 + 1).copied().unwrap_or(0);
            for row in s.chunks_exact_mut(10) {
                if let Some(cell) = row.get_mut(x) {
                    *cell ^= th;
                }
                if let Some(cell) = row.get_mut(x + 1) {
                    *cell ^= tl;
                }
            }
        }
        // Rho + Pi
        let mut cur_h = s.get(2).copied().unwrap_or(0);
        let mut cur_l = s.get(3).copied().unwrap_or(0);
        for t in 0..24usize {
            let shift = tables.rotl.get(t).copied().unwrap_or(0);
            let th = ds_rotl_h(cur_h, cur_l, shift);
            let tl = ds_rotl_l(cur_h, cur_l, shift);
            let pi_idx = tables.pi.get(t).copied().unwrap_or(0);
            cur_h = s.get(pi_idx).copied().unwrap_or(0);
            cur_l = s.get(pi_idx + 1).copied().unwrap_or(0);
            if let Some(cell) = s.get_mut(pi_idx) {
                *cell = th;
            }
            if let Some(cell) = s.get_mut(pi_idx + 1) {
                *cell = tl;
            }
        }
        // Chi
        for row in s.chunks_exact_mut(10) {
            if let [r0, r1, r2, r3, r4, r5, r6, r7, r8, r9] = row {
                let (b0, b1, b2, b3) = (*r0, *r1, *r2, *r3);
                *r0 ^= !*r2 & *r4;
                *r1 ^= !*r3 & *r5;
                *r2 ^= !*r4 & *r6;
                *r3 ^= !*r5 & *r7;
                *r4 ^= !*r6 & *r8;
                *r5 ^= !*r7 & *r9;
                *r6 ^= !*r8 & b0;
                *r7 ^= !*r9 & b1;
                *r8 ^= !b0 & b2;
                *r9 ^= !b1 & b3;
            }
        }
        // Iota
        if let Some(cell) = s.get_mut(0) {
            *cell ^= tables.iota_h.get(round).copied().unwrap_or(0);
        }
        if let Some(cell) = s.get_mut(1) {
            *cell ^= tables.iota_l.get(round).copied().unwrap_or(0);
        }
    }

    for (&word, chunk) in s.iter().zip(state_bytes.chunks_exact_mut(4)) {
        chunk.copy_from_slice(&word.to_le_bytes());
    }
}

/// Compute the 32-byte `DeepSeekHashV1` digest (23-round SHA3-256 Keccak) of `input`.
pub fn deepseek_hash_v1_digest(input: &[u8]) -> [u8; 32] {
    let mut state = [0u8; 200];
    let mut pos = 0usize;
    for &byte in input {
        if let Some(slot) = state.get_mut(pos) {
            *slot ^= byte;
        }
        pos += 1;
        if pos == DEEPSEEK_POW_BLOCK {
            deepseek_keccak_p(&mut state, DEEPSEEK_POW_ROUNDS);
            pos = 0;
        }
    }
    if let Some(slot) = state.get_mut(pos) {
        *slot ^= 0x06;
    }
    if let Some(slot) = state.get_mut(DEEPSEEK_POW_BLOCK - 1) {
        *slot ^= 0x80;
    }
    deepseek_keccak_p(&mut state, DEEPSEEK_POW_ROUNDS);
    let mut out = [0u8; 32];
    if let Some(head) = state.get(..32) {
        out.copy_from_slice(head);
    }
    out
}

/// Solve a `DeepSeekHashV1` proof-of-work challenge (`findDeepSeekPowNonce` + `validateChallenge`).
///
/// Finds `nonce` in `0..difficulty` such that
/// `DeepSeekHashV1(format!("{salt}_{expire_at}_{nonce}")) == hex_decode(challenge)`.
pub fn solve_deepseek_hash_v1(
    challenge: &str,
    salt: &str,
    difficulty: u64,
    expire_at: i64,
) -> Option<u64> {
    if challenge.len() != 64 || !challenge.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if salt.is_empty() || salt.len() > DEEPSEEK_POW_MAX_SALT_LEN {
        return None;
    }
    if difficulty == 0 || difficulty > MAX_DEEPSEEK_POW_DIFFICULTY || expire_at < 0 {
        return None;
    }

    let target_vec = hex::decode(challenge).ok()?;
    let target: [u8; 32] = target_vec.try_into().ok()?;

    let prefix = format!("{salt}_{expire_at}_");
    let mut snap_state = [0u8; 200];
    let mut snap_pos = 0usize;
    for &byte in prefix.as_bytes() {
        if let Some(slot) = snap_state.get_mut(snap_pos) {
            *slot ^= byte;
        }
        snap_pos += 1;
        if snap_pos == DEEPSEEK_POW_BLOCK {
            deepseek_keccak_p(&mut snap_state, DEEPSEEK_POW_ROUNDS);
            snap_pos = 0;
        }
    }

    let mut digits = [0u8; 20];
    for nonce in 0..difficulty {
        let mut st = snap_state;
        let mut p = snap_pos;

        // Format decimal ASCII digits of `nonce` on stack without allocation.
        let mut n = nonce;
        let mut d_start = digits.len();
        if n == 0 {
            d_start = digits.len() - 1;
            if let Some(slot) = digits.get_mut(d_start) {
                *slot = b'0';
            }
        } else {
            while n > 0 && d_start > 0 {
                d_start -= 1;
                if let Some(slot) = digits.get_mut(d_start) {
                    *slot = b'0' + (n % 10) as u8;
                }
                n /= 10;
            }
        }

        if let Some(slice) = digits.get(d_start..) {
            for &ch in slice {
                if let Some(slot) = st.get_mut(p) {
                    *slot ^= ch;
                }
                p += 1;
                if p == DEEPSEEK_POW_BLOCK {
                    deepseek_keccak_p(&mut st, DEEPSEEK_POW_ROUNDS);
                    p = 0;
                }
            }
        }

        if let Some(slot) = st.get_mut(p) {
            *slot ^= 0x06;
        }
        if let Some(slot) = st.get_mut(DEEPSEEK_POW_BLOCK - 1) {
            *slot ^= 0x80;
        }
        deepseek_keccak_p(&mut st, DEEPSEEK_POW_ROUNDS);

        if st.get(..32) == Some(target.as_slice()) {
            return Some(nonce);
        }
    }
    None
}

#[derive(Debug, Clone)]
struct DeepSeekPowChallenge {
    algorithm: String,
    challenge: String,
    salt: String,
    signature: String,
    difficulty: u64,
    expire_at: i64,
    target_path: String,
}

fn encode_deepseek_pow_response(challenge: &DeepSeekPowChallenge, answer: u64) -> String {
    let payload = json!({
        "algorithm": challenge.algorithm,
        "challenge": challenge.challenge,
        "salt": challenge.salt,
        "answer": answer,
        "signature": challenge.signature,
        "target_path": challenge.target_path,
    });
    base64::engine::general_purpose::STANDARD.encode(payload.to_string().as_bytes())
}

#[derive(Debug, Clone)]
struct CachedDeepSeekToken {
    access_token: String,
    expires_at: i64,
}

#[derive(Debug, Clone)]
struct CachedDeepSeekSession {
    session_id: String,
    last_message_id: Option<Value>,
}

static DS_TOKEN_CACHE: LazyLock<Mutex<IndexMap<String, CachedDeepSeekToken>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));
static DS_SESSION_CACHE: LazyLock<Mutex<IndexMap<String, CachedDeepSeekSession>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

fn ds_token_cache_get(user_token: &str) -> Option<String> {
    let now = now_epoch_secs();
    let guard = DS_TOKEN_CACHE.lock().ok()?;
    guard
        .get(user_token)
        .filter(|entry| entry.expires_at > now)
        .map(|entry| entry.access_token.clone())
}

fn ds_token_cache_set(user_token: &str, access_token: String) {
    if let Ok(mut guard) = DS_TOKEN_CACHE.lock() {
        if guard.len() >= DEEPSEEK_CACHE_MAX_SIZE && !guard.contains_key(user_token) {
            guard.shift_remove_index(0);
        }
        guard.insert(
            user_token.to_string(),
            CachedDeepSeekToken {
                access_token,
                expires_at: now_epoch_secs() + 3600,
            },
        );
    }
}

fn ds_token_cache_delete(user_token: &str) {
    if let Ok(mut guard) = DS_TOKEN_CACHE.lock() {
        guard.shift_remove(user_token);
    }
}

fn ds_session_cache_get(user_token: &str) -> Option<CachedDeepSeekSession> {
    let guard = DS_SESSION_CACHE.lock().ok()?;
    guard.get(user_token).cloned()
}

fn ds_session_cache_set(user_token: &str, session_id: String, last_message_id: Option<Value>) {
    if let Ok(mut guard) = DS_SESSION_CACHE.lock() {
        if guard.len() >= DEEPSEEK_CACHE_MAX_SIZE && !guard.contains_key(user_token) {
            guard.shift_remove_index(0);
        }
        guard.insert(
            user_token.to_string(),
            CachedDeepSeekSession {
                session_id,
                last_message_id,
            },
        );
    }
}

fn ds_session_cache_delete(user_token: &str) {
    if let Ok(mut guard) = DS_SESSION_CACHE.lock() {
        guard.shift_remove(user_token);
    }
}

fn deepseek_fake_headers() -> IndexMap<String, String> {
    let mut h = IndexMap::new();
    h.insert("Accept".into(), "*/*".into());
    h.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
    h.insert("Origin".into(), DEEPSEEK_WEB_BASE.into());
    h.insert("Referer".into(), format!("{DEEPSEEK_WEB_BASE}/"));
    h.insert(
        "User-Agent".into(),
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36".into(),
    );
    h.insert("X-Client-Bundle-Id".into(), "com.deepseek.chat".into());
    h.insert("X-Client-Locale".into(), "en-US".into());
    h.insert("X-Client-Platform".into(), "web".into());
    h.insert("X-Client-Version".into(), "2.0.0".into());
    h
}

fn generate_deepseek_fake_cookie() -> String {
    let ts = now_epoch_ms();
    let mut rng = rand::rng();
    let mut hex_id = String::with_capacity(18);
    for _ in 0..18 {
        let nibble: u8 = rng.random_range(0..16);
        let ch = match nibble {
            0..=9 => (b'0' + nibble) as char,
            _ => (b'a' + (nibble - 10)) as char,
        };
        hex_id.push(ch);
    }
    let u1 = Uuid::new_v4();
    let u2 = Uuid::new_v4();
    format!(
        "intercom-HWWAFSESTIME={ts}; HWWAFSESID={hex_id}; Hm_lvt_{u1}={}; _frid={u2}",
        ts / 1000
    )
}

fn extract_deepseek_user_token(credentials: &Credentials) -> Option<String> {
    let raw = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str())?;
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        if let Some(val) = parsed.get("value").and_then(Value::as_str) {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    Some(raw.to_string())
}

// ── DeepSeek stream-format.js ────────────────────────────────────────────────

fn is_deepseek_thinking_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("think") || m.contains("r1") || m.contains("reason")
}

fn is_deepseek_search_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("search") || m.contains("fold")
}

fn clean_deepseek_token(text: &str) -> String {
    static LEAD_SEARCH_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^(?:SEARCH|WEB_SEARCH|SEARCHING)\s*").ok());
    let no_fin = text.replace("FINISHED", "");
    match LEAD_SEARCH_RE.as_ref() {
        Some(re) => re.replace(&no_fin, "").into_owned(),
        None => no_fin,
    }
}

fn format_deepseek_stream_content(raw: &str, model: &str) -> String {
    static CITATION_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\[citation:(\d+)\]").ok());
    let text = clean_deepseek_token(raw);
    if !is_deepseek_search_model(model) {
        return text;
    }
    let Some(re) = CITATION_RE.as_ref() else {
        return text;
    };
    if model.to_ascii_lowercase().contains("search-silent") {
        re.replace_all(&text, "").into_owned()
    } else {
        re.replace_all(&text, "[$1]").into_owned()
    }
}

#[derive(Debug, Clone)]
struct DeepSeekSearchResult {
    cite_index: Option<i64>,
    title: String,
    url: String,
}

fn append_deepseek_search_citations(
    search_results: &[DeepSeekSearchResult],
    model: &str,
) -> String {
    if search_results.is_empty() || model.to_ascii_lowercase().contains("search-silent") {
        return String::new();
    }
    let mut cited: Vec<&DeepSeekSearchResult> = search_results
        .iter()
        .filter(|r| r.cite_index.is_some_and(|idx| idx != 0))
        .collect();
    cited.sort_by_key(|r| r.cite_index.unwrap_or(0));
    cited
        .into_iter()
        .map(|r| format!("[{}]: [{}]({})", r.cite_index.unwrap_or(0), r.title, r.url))
        .collect::<Vec<_>>()
        .join("\n")
}

fn resolve_deepseek_model_options(model: &str, body: &Value) -> (&'static str, bool, bool) {
    let m = model.to_ascii_lowercase();
    let model_type = if m.contains("pro") || m.contains("expert") {
        "expert"
    } else {
        "default"
    };
    let reasoning_effort_truthy = body.get("reasoning_effort").is_some_and(|v| match v {
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::Null => false,
        _ => true,
    });
    let thinking_enabled = m.contains("r1")
        || m.contains("think")
        || m.contains("reason")
        || body.get("thinking_enabled").and_then(Value::as_bool) == Some(true)
        || body.get("thinking").and_then(Value::as_bool) == Some(true)
        || reasoning_effort_truthy;
    let search_enabled = m.contains("search")
        || body.get("search_enabled").and_then(Value::as_bool) == Some(true)
        || body.get("search").and_then(Value::as_bool) == Some(true)
        || body.get("web_search").and_then(Value::as_bool) == Some(true);
    (model_type, thinking_enabled, search_enabled)
}

fn extract_ds_message_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|it| it.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|it| it.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

/// Port of `messagesToPrompt(messages, historyWindow)` in `deepseek-web.js`.
fn messages_to_deepseek_prompt(messages: &[Value], history_window: usize) -> String {
    if messages.is_empty() {
        return String::new();
    }
    let mut system_parts: Vec<String> = Vec::new();
    let mut conversation: Vec<(&'static str, String)> = Vec::new();
    let mut call_name_by_id: HashMap<String, String> = HashMap::new();
    let mut last_user_content = String::new();

    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        let text = extract_ds_message_text(m.get("content")).trim().to_string();
        match role {
            "system" => {
                if !text.is_empty() {
                    system_parts.push(text);
                }
            }
            "user" | "assistant" => {
                if !text.is_empty() {
                    let r = if role == "assistant" {
                        "assistant"
                    } else {
                        "user"
                    };
                    conversation.push((r, text.clone()));
                }
                if role == "user" {
                    last_user_content = text;
                }
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        if let (Some(id), Some(name)) = (
                            c.get("id").and_then(Value::as_str),
                            c.pointer("/function/name").and_then(Value::as_str),
                        ) {
                            call_name_by_id.insert(id.to_string(), name.to_string());
                        }
                    }
                }
            }
            "tool" => {
                if !text.is_empty() {
                    let name = m
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .and_then(|id| call_name_by_id.get(id).map(String::as_str))
                        .or_else(|| m.get("name").and_then(Value::as_str))
                        .unwrap_or("tool");
                    conversation.push(("tool", format!("({name}) {text}")));
                }
            }
            _ => {}
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !system_parts.is_empty() {
        parts.push(system_parts.join("\n\n"));
    }

    let effective_window = if history_window > 0 {
        history_window
    } else if conversation.len() > 1 {
        DEEPSEEK_DEFAULT_AUTO_HISTORY_WINDOW
    } else {
        0
    };

    if effective_window > 0 && conversation.len() > 1 {
        let start = conversation.len().saturating_sub(effective_window);
        let transcript = conversation
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .map(|(role, text)| match *role {
                "assistant" => format!("Assistant: {text}"),
                "tool" => format!("Tool result {text}"),
                _ => format!("User: {text}"),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        parts.push(transcript);
    } else if !last_user_content.is_empty() {
        parts.push(last_user_content);
    }

    strip_markdown_images(&parts.join("\n\n"))
}

// ── DeepSeek Web Tool Translation (`deepseekWebTools.js` + `deepseekWebToolBinding.js`) ──

fn serialize_deepseek_tool_prompt(tools: &[Value], nonce: &str) -> String {
    if tools.is_empty() || nonce.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = Vec::new();
    for t in tools {
        let Some(fn_obj) = t.get("function").and_then(Value::as_object) else {
            continue;
        };
        let Some(name) = fn_obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let desc = fn_obj
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        let params = if let Some(schema_obj) = fn_obj.get("parameters").and_then(Value::as_object) {
            let mut bound = schema_obj.clone();
            let mut props = schema_obj
                .get("properties")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            props.insert("_nonce".into(), json!({ "type": "string", "const": nonce }));
            let mut req_list: Vec<String> = schema_obj
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            if !req_list.iter().any(|k| k == "_nonce") {
                req_list.push("_nonce".to_string());
            }
            bound.insert("properties".into(), Value::Object(props));
            bound.insert(
                "required".into(),
                Value::Array(req_list.into_iter().map(Value::String).collect()),
            );
            Value::Object(bound).to_string()
        } else {
            fn_obj
                .get("parameters")
                .filter(|v| !v.is_null())
                .map(ToString::to_string)
                .unwrap_or_default()
        };

        let mut line = format!("- {name}");
        if !desc.is_empty() {
            line.push_str(&format!(": {desc}"));
        }
        if !params.is_empty() {
            line.push_str(&format!("\n  parameters: {params}"));
        }
        lines.push(line);
    }

    if lines.is_empty() {
        return String::new();
    }

    let mut out = vec![
        "You can call tools. To call a tool, output ONLY this exact block (no markdown fence):".to_string(),
        format!("<tool>{{\"name\": \"<tool_name>\", \"arguments\": {{ ... }}, \"_nonce\": \"{nonce}\"}}</tool>"),
        "Rules:".to_string(),
        "- Use exactly <tool>...</tool>. Do NOT use <tool:name>, <tool_call>, <name>, <parameter>, id=/name= attributes, <｜｜DSML｜｜> markers, or code fences.".to_string(),
        format!("- Include the secret binding \"_nonce\": \"{nonce}\" exactly as shown."),
        "- \"name\" must be one of the tools below; \"arguments\" must be a JSON object.".to_string(),
        "- When a tool is needed, emit the <tool> block instead of only describing the plan.".to_string(),
        "- Emit one <tool> block per call; you may put several blocks back to back.".to_string(),
        "- If your runtime forces DSML instead, every DSML invoke MUST include this exact binding:".to_string(),
        format!("<｜｜DSML｜｜ parameter name=\"_nonce\" string=\"true\">{nonce}</｜｜DSML｜｜ parameter>"),
        "  A DSML invoke without that binding is invalid and will be rejected.".to_string(),
        "- If no tool is needed, just answer normally without any <tool> block.".to_string(),
        String::new(),
        "Available tools:".to_string(),
    ];
    out.extend(lines);
    out.join("\n")
}

fn build_deepseek_tool_conversation_prompt(messages: &[Value], tool_system_prompt: &str) -> String {
    let mut system_parts: Vec<String> = Vec::new();
    if !tool_system_prompt.is_empty() {
        system_parts.push(tool_system_prompt.to_string());
    }
    let mut lines: Vec<String> = Vec::new();
    let mut call_name_by_id: HashMap<String, String> = HashMap::new();
    let mut saw_tool_activity = false;

    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" => {
                let t = extract_ds_message_text(m.get("content")).trim().to_string();
                if !t.is_empty() {
                    system_parts.push(t);
                }
            }
            "user" => {
                let t = extract_ds_message_text(m.get("content")).trim().to_string();
                if !t.is_empty() {
                    lines.push(format!("User: {t}"));
                }
            }
            "assistant" => {
                let t = extract_ds_message_text(m.get("content")).trim().to_string();
                let mut parts: Vec<String> = Vec::new();
                if !t.is_empty() {
                    parts.push(t);
                }
                if let Some(calls) = m.get("tool_calls").and_then(Value::as_array) {
                    for c in calls {
                        let name = c
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let args = match c.pointer("/function/arguments") {
                            Some(Value::String(s)) if !s.is_empty() => s.clone(),
                            Some(other) => other.to_string(),
                            None => "{}".to_string(),
                        };
                        if let Some(id) = c.get("id").and_then(Value::as_str) {
                            call_name_by_id.insert(id.to_string(), name.to_string());
                        }
                        let name_json = Value::String(name.to_string()).to_string();
                        parts.push(format!(
                            "<tool>{{\"name\": {name_json}, \"arguments\": {args}}}</tool>"
                        ));
                        saw_tool_activity = true;
                    }
                }
                if !parts.is_empty() {
                    lines.push(format!("Assistant: {}", parts.join("\n")));
                }
            }
            "tool" => {
                let t = extract_ds_message_text(m.get("content")).trim().to_string();
                let name = m
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .and_then(|id| call_name_by_id.get(id).map(String::as_str))
                    .or_else(|| m.get("name").and_then(Value::as_str))
                    .unwrap_or("tool");
                let out = if t.is_empty() { "(no output)" } else { &t };
                lines.push(format!("Tool result ({name}): {out}"));
                saw_tool_activity = true;
            }
            _ => {}
        }
    }

    let mut parts: Vec<String> = Vec::new();
    if !system_parts.is_empty() {
        parts.push(system_parts.join("\n\n"));
    }
    if !lines.is_empty() {
        parts.push(lines.join("\n\n"));
    }
    if saw_tool_activity {
        parts.push(
            "Continue the task using the tool results above. Do NOT repeat tool calls that already succeeded; perform the next step or give the final answer.".to_string(),
        );
    }
    strip_markdown_images(&parts.join("\n\n"))
}

fn validate_json_schema_value(schema: &Value, val: &Value) -> bool {
    if let Some(b) = schema.as_bool() {
        return b;
    }
    let Some(obj) = schema.as_object() else {
        return true;
    };
    if let Some(expected_const) = obj.get("const") {
        if val != expected_const {
            return false;
        }
    }
    if let Some(enum_vals) = obj.get("enum").and_then(Value::as_array) {
        if !enum_vals.iter().any(|e| e == val) {
            return false;
        }
    }
    if let Some(ty) = obj.get("type") {
        let matches_type = |t: &str| match t {
            "object" => val.is_object(),
            "array" => val.is_array(),
            "string" => val.is_string(),
            "boolean" => val.is_boolean(),
            "null" => val.is_null(),
            "integer" => val.is_i64() || val.is_u64(),
            "number" => val.is_number(),
            _ => true,
        };
        let ok = match ty {
            Value::String(s) => matches_type(s),
            Value::Array(arr) => arr.iter().filter_map(Value::as_str).any(matches_type),
            _ => true,
        };
        if !ok {
            return false;
        }
    }
    if let Some(val_obj) = val.as_object() {
        if let Some(req) = obj.get("required").and_then(Value::as_array) {
            for r in req.iter().filter_map(Value::as_str) {
                if !val_obj.contains_key(r) {
                    return false;
                }
            }
        }
        let props = obj.get("properties").and_then(Value::as_object);
        if let Some(props_map) = props {
            for (k, sub_schema) in props_map {
                if let Some(v) = val_obj.get(k) {
                    if !validate_json_schema_value(sub_schema, v) {
                        return false;
                    }
                }
            }
        }
        if obj.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
            if let Some(props_map) = props {
                if val_obj.keys().any(|k| !props_map.contains_key(k)) {
                    return false;
                }
            }
        }
    }
    if let (Some(val_arr), Some(item_schema)) = (val.as_array(), obj.get("items")) {
        if item_schema.is_object() || item_schema.is_boolean() {
            for item in val_arr {
                if !validate_json_schema_value(item_schema, item) {
                    return false;
                }
            }
        }
    }
    true
}

fn validate_deepseek_tool_arguments(
    requested_tools: &[Value],
    name: &str,
    args: &Map<String, Value>,
) -> bool {
    let Some(def) = requested_tools
        .iter()
        .find(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(name))
    else {
        return false;
    };
    let Some(schema) = def.pointer("/function/parameters") else {
        return true;
    };
    if !schema.is_object() && !schema.is_boolean() {
        return false;
    }
    validate_json_schema_value(schema, &Value::Object(args.clone()))
}

fn has_malformed_deepseek_tool_markup(text: &str) -> bool {
    static DSML_MARKUP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)</?(?:｜｜|\|\|?)DSML(?:｜｜|\|\|?)\s*(?:calls|invoke|parameter)\b").ok()
    });
    static TOOL_TAG_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)</?(?:tool|tool_call)(?::|\s|>)").ok());
    if text.trim().is_empty() {
        return false;
    }
    if DSML_MARKUP_RE.as_ref().is_some_and(|re| re.is_match(text)) {
        return true;
    }
    TOOL_TAG_RE.as_ref().is_some_and(|re| re.is_match(text))
}

fn has_malformed_deepseek_tool_intent(text: &str, requested_tools: &[Value]) -> bool {
    if has_malformed_deepseek_tool_markup(text) {
        return true;
    }
    if text.trim().is_empty() {
        return false;
    }
    let Some(parsed) = parse_loose_json_object(text) else {
        return false;
    };
    if !parsed.contains_key("arguments") {
        return false;
    }
    let emitted = parsed
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            parsed
                .get("command")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        });
    let Some(emitted_name) = emitted else {
        return false;
    };
    let requested = get_requested_tool_names(requested_tools);
    resolve_requested_tool_name(emitted_name, &requested).is_some()
}

fn get_xml_attr(attrs: &str, name: &str) -> Option<String> {
    let pattern = format!(r#"\b{}\s*=\s*(?:"|')"#, regex::escape(name));
    let re = Regex::new(&pattern).ok()?;
    let m = re.find(attrs)?;
    let quote = m.as_str().chars().last()?;
    let tail = attrs.get(m.end()..)?;
    let mut out = String::new();
    let mut chars = tail.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
            continue;
        }
        if ch == quote {
            break;
        }
        out.push(ch);
    }
    Some(out)
}

fn get_xml_child(inner: &str, tag: &str) -> Option<String> {
    let pattern = format!(
        r"(?is)<{}\b[^>]*>(.*?)</{}>",
        regex::escape(tag),
        regex::escape(tag)
    );
    let re = Regex::new(&pattern).ok()?;
    let caps = re.captures(inner)?;
    Some(caps.get(1)?.as_str().trim().to_string())
}

fn build_args_from_parameters(inner: &str) -> Option<Map<String, Value>> {
    static OPEN_PARAM_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)<parameter\b([^>]*?)(/?)>").ok());
    static CLOSE_PARAM_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)</parameter>").ok());

    let open_re = OPEN_PARAM_RE.as_ref()?;
    let close_re = CLOSE_PARAM_RE.as_ref()?;
    let matches: Vec<(usize, usize, String, bool)> = open_re
        .captures_iter(inner)
        .filter_map(|c| {
            let full = c.get(0)?;
            let attrs = c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default();
            let self_closing = c.get(2).is_some_and(|m| m.as_str() == "/");
            Some((full.start(), full.end(), attrs, self_closing))
        })
        .collect();
    if matches.is_empty() {
        return None;
    }

    let mut out = Map::new();
    for (idx, (_start, end, attrs, self_closing)) in matches.iter().enumerate() {
        let Some(name) = get_xml_attr(attrs, "name").filter(|s| !s.is_empty()) else {
            continue;
        };
        let next_start = matches
            .get(idx + 1)
            .map(|(s, _, _, _)| *s)
            .unwrap_or(inner.len());
        let body_val = if *self_closing {
            None
        } else {
            let window = inner.get(*end..next_start).unwrap_or("");
            close_re
                .find(window)
                .map(|cm| window.get(..cm.start()).unwrap_or("").trim().to_string())
        };
        let value = get_xml_attr(attrs, "content")
            .or(body_val)
            .unwrap_or_default();
        out.insert(name, Value::String(value));
    }

    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn salvage_leading_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (rel_idx, ch) in text.get(start..)?.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                let end = start + rel_idx + ch.len_utf8();
                return text.get(start..end);
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct DsToolTagToken {
    start: usize,
    end: usize,
    closing: bool,
    suffix: String,
    attrs: String,
}

#[derive(Debug, Clone)]
struct DsToolBlock {
    open: DsToolTagToken,
    close_end: usize,
    inner_start: usize,
    inner_end: usize,
}

fn tokenize_ds_tool_tags(text: &str) -> Vec<DsToolTagToken> {
    static TAG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"<(/?)(?:tool_call|tool)(:[A-Za-z0-9_.+-]+)?((?:\s[^>]*)?)/?>").ok()
    });
    let Some(re) = TAG_RE.as_ref() else {
        return Vec::new();
    };
    re.captures_iter(text)
        .filter_map(|c| {
            let full = c.get(0)?;
            let closing = c.get(1).is_some_and(|m| m.as_str() == "/");
            let suffix = c
                .get(2)
                .map(|m| m.as_str().trim_start_matches(':').to_string())
                .unwrap_or_default();
            let attrs = c.get(3).map(|m| m.as_str().to_string()).unwrap_or_default();
            Some(DsToolTagToken {
                start: full.start(),
                end: full.end(),
                closing,
                suffix,
                attrs,
            })
        })
        .collect()
}

fn pair_ds_tool_blocks(tokens: &[DsToolTagToken], text_len: usize) -> Vec<DsToolBlock> {
    let mut blocks = Vec::new();
    let mut stack: Vec<DsToolTagToken> = Vec::new();
    for tok in tokens {
        if !tok.closing {
            stack.push(tok.clone());
            continue;
        }
        if let Some(open) = stack.pop() {
            let inner_start = open.end;
            blocks.push(DsToolBlock {
                open,
                close_end: tok.end,
                inner_start,
                inner_end: tok.start,
            });
        }
    }
    for open in stack {
        let inner_start = open.end;
        blocks.push(DsToolBlock {
            open,
            close_end: text_len,
            inner_start,
            inner_end: text_len,
        });
    }
    blocks
}

fn build_schema_param_map(requested_tools: &[Value]) -> HashMap<String, HashSet<String>> {
    let mut map = HashMap::new();
    for t in requested_tools {
        let Some(name) = t.pointer("/function/name").and_then(Value::as_str) else {
            continue;
        };
        let keys: HashSet<String> = t
            .pointer("/function/parameters/properties")
            .and_then(Value::as_object)
            .map(|props| props.keys().cloned().collect())
            .unwrap_or_default();
        map.insert(name.to_string(), keys);
    }
    map
}

fn extract_ds_call(
    tag_name: &str,
    inner_raw: &str,
    requested: &[RequestedToolName],
    schema_map: &HashMap<String, HashSet<String>>,
) -> Option<(String, String)> {
    let inner = inner_raw.trim();
    let name_child = get_xml_child(inner, "name");
    let args_child =
        get_xml_child(inner, "arguments").or_else(|| get_xml_child(inner, "parameters"));
    let param_obj = if args_child.is_some() {
        None
    } else {
        build_args_from_parameters(inner)
    };
    let has_xml = name_child.is_some() || args_child.is_some() || param_obj.is_some();

    let mut json_obj = if has_xml {
        None
    } else {
        parse_loose_json_object(inner)
    };
    if json_obj.is_none() && !has_xml {
        if let Some(salvaged) = salvage_leading_json_object(inner) {
            json_obj = parse_loose_json_object(salvaged);
        }
    }

    let json_name = json_obj.as_ref().and_then(|o| {
        o.get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                o.get("type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .map(str::to_string)
    });

    let child_resolved = name_child
        .as_deref()
        .and_then(|n| resolve_requested_tool_name(n, requested));
    let json_resolved = json_name
        .as_deref()
        .and_then(|n| resolve_requested_tool_name(n, requested));
    let tag_resolved = if tag_name.is_empty() {
        None
    } else {
        resolve_requested_tool_name(tag_name, requested)
    };

    let mut name: Option<String> = None;
    let mut name_from_tag = false;
    let candidates: [(Option<&str>, bool); 6] = [
        (child_resolved.as_deref(), false),
        (json_resolved.as_deref(), false),
        (tag_resolved.as_deref(), true),
        (name_child.as_deref(), false),
        (json_name.as_deref(), false),
        (
            if tag_name.is_empty() {
                None
            } else {
                Some(tag_name)
            },
            true,
        ),
    ];
    for (cand, from_tag) in candidates {
        if name.is_none() {
            if let Some(v) = cand.filter(|s| !s.is_empty()) {
                name = Some(v.to_string());
                name_from_tag = from_tag;
            }
        }
    }

    if name.is_none() && tag_name.is_empty() {
        if let Some(cmd) = json_obj
            .as_ref()
            .and_then(|o| o.get("command"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            if let Some(resolved) = resolve_requested_tool_name(cmd, requested) {
                name = Some(resolved);
                name_from_tag = false;
            }
        }
    }

    if name.is_none() && !schema_map.is_empty() {
        if let Some(ref po) = param_obj {
            if !po.is_empty() {
                let mut matches: Vec<&str> = Vec::new();
                for (tool_name, schema_keys) in schema_map {
                    if !schema_keys.is_empty() && po.keys().all(|k| schema_keys.contains(k)) {
                        matches.push(tool_name.as_str());
                    }
                }
                if matches.len() == 1 {
                    if let Some(&only) = matches.first() {
                        name = Some(only.to_string());
                        name_from_tag = false;
                    }
                }
            }
        }
    }

    let final_name = name?;
    let args_str = if let Some(ac) = args_child {
        if let Some(obj) = parse_loose_json_object(&ac) {
            Value::Object(obj).to_string()
        } else {
            to_args_json_string(Some(&Value::String(ac)))
        }
    } else if let Some(po) = param_obj {
        Value::Object(po).to_string()
    } else if let Some(jo) = json_obj {
        if let Some(a) = jo.get("arguments") {
            to_args_json_string(Some(a))
        } else if let Some(p) = jo.get("params") {
            to_args_json_string(Some(p))
        } else if name_from_tag {
            Value::Object(jo).to_string()
        } else {
            let mut rest = Map::new();
            for (k, v) in jo {
                if !matches!(
                    k.as_str(),
                    "name" | "type" | "id" | "command" | "arguments" | "params"
                ) {
                    rest.insert(k, v);
                }
            }
            Value::Object(rest).to_string()
        }
    } else {
        "{}".to_string()
    };

    Some((final_name, args_str))
}

#[derive(Debug, Clone)]
struct DsmlTagPos {
    start: usize,
    end: usize,
    attrs: String,
}

fn collect_dsml_tags(source: &str, kind: &str, base: usize) -> Vec<DsmlTagPos> {
    let pat = format!(
        r"(?i)(?:</?[｜|]{{2}}DSML[｜|]{{2}}\s*{kind}\b([^>]*)>|<[｜|]{{2}}DSML[｜|]{{2}}\s*/\s*{kind}\s*>)"
    );
    let Ok(re) = Regex::new(&pat) else {
        return Vec::new();
    };
    re.captures_iter(source)
        .filter_map(|c| {
            let m = c.get(0)?;
            let attrs = c.get(1).map(|g| g.as_str().to_string()).unwrap_or_default();
            Some(DsmlTagPos {
                start: base + m.start(),
                end: base + m.end(),
                attrs,
            })
        })
        .collect()
}

fn build_dsml_call(
    open: &DsmlTagPos,
    close: Option<&DsmlTagPos>,
    text: &str,
    text_end: usize,
    requested: &[RequestedToolName],
) -> Option<(usize, usize, String, Map<String, Value>)> {
    let raw_name = get_xml_attr(&open.attrs, "name").filter(|s| !s.is_empty())?;
    let inner_end = close.map(|c| c.start).unwrap_or(text_end);
    let inner = text.get(open.end..inner_end)?;
    let ptags = collect_dsml_tags(inner, "parameter", open.end);
    let mut args = Map::new();
    let mut consumed_end = open.end;

    for (k, p_open) in ptags.iter().enumerate() {
        let Some(p_name) = get_xml_attr(&p_open.attrs, "name").filter(|s| !s.is_empty()) else {
            continue;
        };
        let p_close = ptags.get(k + 1);
        let val_end = p_close.map(|c| c.start).unwrap_or(inner_end);
        let raw_body = text.get(p_open.end..val_end).unwrap_or("").trim();
        let val = if !raw_body.is_empty() {
            raw_body.to_string()
        } else {
            get_xml_attr(&p_open.attrs, "content").unwrap_or_default()
        };
        args.insert(p_name, Value::String(val));
        consumed_end = p_close.map(|c| c.end).unwrap_or(inner_end);
    }

    let has_non_empty = args
        .values()
        .any(|v| v.as_str().is_some_and(|s| !s.is_empty()));
    if !has_non_empty {
        return None;
    }
    let name = resolve_requested_tool_name(&raw_name, requested).unwrap_or(raw_name);
    let end = close.map(|c| c.end).unwrap_or(consumed_end);
    Some((open.start, end, name, args))
}

type DsmlCall = (usize, usize, String, Map<String, Value>);

fn parse_dsml_blocks(
    text: &str,
    requested: &[RequestedToolName],
) -> (Vec<DsmlCall>, Vec<(usize, usize)>) {
    static HAS_DSML_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)</?[｜|]{2}DSML[｜|]{2}\s*(?:calls|invoke|parameter)\b").ok()
    });
    static CALLS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?is)<[｜|]{2}DSML[｜|]{2}\s*calls\s*>(.*?)(?:</[｜|]{2}DSML[｜|]{2}\s*calls\s*>|<[｜|]{2}DSML[｜|]{2}\s*/\s*calls\s*>)").ok()
    });
    static CLOSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)(?:</[｜|]{2}DSML[｜|]{2}\s*calls\s*>|<[｜|]{2}DSML[｜|]{2}\s*/\s*calls\s*>)\s*$",
        )
        .ok()
    });

    if !HAS_DSML_RE.as_ref().is_some_and(|re| re.is_match(text)) {
        return (Vec::new(), Vec::new());
    }

    let mut out = Vec::new();
    let mut strip = Vec::new();
    let mut envelope_ranges: Vec<(usize, usize)> = Vec::new();

    if let Some(calls_re) = CALLS_RE.as_ref() {
        for cm in calls_re.captures_iter(text) {
            let Some(full) = cm.get(0) else { continue };
            let Some(body_m) = cm.get(1) else { continue };
            envelope_ranges.push((full.start(), full.end()));
            let body_base = body_m.start();
            strip.push((full.start(), body_base));
            let close_start = CLOSE_RE
                .as_ref()
                .and_then(|re| re.find(full.as_str()))
                .map(|m| full.start() + m.start())
                .unwrap_or(full.end());
            strip.push((close_start, full.end()));

            let tags = collect_dsml_tags(body_m.as_str(), "invoke", body_base);
            let mut i = 0usize;
            while i < tags.len() {
                let Some(t) = tags.get(i) else { break };
                if get_xml_attr(&t.attrs, "name").is_none() {
                    i += 1;
                    continue;
                }
                let next = tags.get(i + 1);
                if let Some(call) = build_dsml_call(t, next, text, body_m.end(), requested) {
                    out.push(call);
                }
                if next.is_some() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
        }
    }

    let root_tags: Vec<DsmlTagPos> = collect_dsml_tags(text, "invoke", 0)
        .into_iter()
        .filter(|t| {
            !envelope_ranges
                .iter()
                .any(|&(s, e)| t.start >= s && t.end <= e)
        })
        .collect();
    let mut i = 0usize;
    while i < root_tags.len() {
        let Some(t) = root_tags.get(i) else { break };
        if get_xml_attr(&t.attrs, "name").is_none() {
            i += 1;
            continue;
        }
        let next = root_tags.get(i + 1);
        if let Some(call) = build_dsml_call(t, next, text, text.len(), requested) {
            out.push(call);
        }
        if next.is_some() {
            i += 2;
        } else {
            i += 1;
        }
    }

    out.sort_by_key(|c| c.0);
    (out, strip)
}

fn normalize_deepseek_markup(input: &str) -> String {
    static DSML_OPEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)<[｜|]{1,2}DSML[｜|]{1,2}\s+(calls|invoke|parameter)([^>]*)>").ok()
    });
    static DSML_CLOSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)</[｜|]{1,2}DSML[｜|]{1,2}\s+(calls|invoke|parameter)\s*>").ok()
    });
    static MARKER_DETECT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)[｜|]{1,2}DSML[｜|]{1,2}|<parameter\b|</(?:parameter|invoke|arguments|calls|tool_calls|function_calls)>").ok()
    });
    static DISCLAIMER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)\s*This response is AI-generated, for reference only\.\s*$").ok()
    });
    static CALLS_CLEAN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)</?(?:[｜|]{1,2})DSML(?:[｜|]{1,2})\s*(?:calls|tool_calls|function_calls)>",
        )
        .ok()
    });
    static INVOKE_NORM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)<(/?)(?:(?:[｜|]{1,2})DSML(?:[｜|]{1,2})\s*)?invoke\b").ok()
    });
    static PARAM_NORM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)<(/?)(?:(?:[｜|]{1,2})DSML(?:[｜|]{1,2})\s*)?parameter\b").ok()
    });
    static TRAIL_CLOSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)(\}\s*)</(?:parameter|invoke|calls|tool_calls|function_calls)>").ok()
    });
    static BARE_PARAM_WRAP_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?is)((?:<parameter\b.*?</parameter>\s*)+)").ok());

    let mut text = input.to_string();
    if text.contains("DSML") {
        if let Some(re) = DSML_OPEN_RE.as_ref() {
            text = re
                .replace_all(&text, |caps: &regex::Captures<'_>| {
                    let word = caps
                        .get(1)
                        .map(|m| m.as_str().to_ascii_lowercase())
                        .unwrap_or_default();
                    let attrs = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                    if word == "calls" {
                        return String::new();
                    }
                    let name_attr = get_xml_attr(attrs, "name")
                        .map(|n| format!(" name=\"{n}\""))
                        .unwrap_or_default();
                    if word == "invoke" {
                        format!("<tool{name_attr}>")
                    } else {
                        format!("<parameter{name_attr}>")
                    }
                })
                .into_owned();
        }
        if let Some(re) = DSML_CLOSE_RE.as_ref() {
            text = re
                .replace_all(&text, |caps: &regex::Captures<'_>| {
                    let word = caps
                        .get(1)
                        .map(|m| m.as_str().to_ascii_lowercase())
                        .unwrap_or_default();
                    if word == "calls" {
                        String::new()
                    } else if word == "invoke" {
                        "</tool>".to_string()
                    } else {
                        "</parameter>".to_string()
                    }
                })
                .into_owned();
        }
    }

    if MARKER_DETECT_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&text))
        || text.contains("This response is AI-generated, for reference only.")
    {
        if let Some(re) = DISCLAIMER_RE.as_ref() {
            text = re.replace(&text, "").into_owned();
        }
        if let Some(re) = CALLS_CLEAN_RE.as_ref() {
            text = re.replace_all(&text, "").into_owned();
        }
        if let Some(re) = INVOKE_NORM_RE.as_ref() {
            text = re.replace_all(&text, "<${1}tool").into_owned();
        }
        if let Some(re) = PARAM_NORM_RE.as_ref() {
            text = re.replace_all(&text, "<${1}parameter").into_owned();
        }
        if let Some(re) = TRAIL_CLOSE_RE.as_ref() {
            text = re.replace_all(&text, "$1").into_owned();
        }
        if text.to_ascii_lowercase().contains("<parameter")
            && !text.to_ascii_lowercase().contains("<tool")
        {
            if let Some(re) = BARE_PARAM_WRAP_RE.as_ref() {
                text = re.replace_all(&text, "<tool>$1</tool>").into_owned();
            }
        }
    }
    text
}

fn finalize_deepseek_bound_calls(
    raw_text: &str,
    content: String,
    tool_calls: Vec<Value>,
    requested_tools: &[Value],
    nonce: &str,
    strict_all: bool,
) -> (String, Option<Vec<Value>>) {
    if tool_calls.is_empty() {
        return (content, None);
    }
    let mut cleaned = Vec::with_capacity(tool_calls.len());
    for mut call in tool_calls {
        let Some(name) = call
            .pointer("/function/name")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return (raw_text.to_string(), None);
        };
        let raw_args = call
            .pointer("/function/arguments")
            .and_then(Value::as_str)
            .unwrap_or("{}");
        let Some(mut args) = parse_loose_json_object(raw_args) else {
            return (raw_text.to_string(), None);
        };

        let has_nonce = args.contains_key("_nonce");
        if !strict_all && !has_nonce {
            cleaned.push(call);
            continue;
        }
        if let Some(found_nonce) = args.remove("_nonce") {
            if !nonce.is_empty() && found_nonce.as_str() != Some(nonce) {
                return (raw_text.to_string(), None);
            }
        }
        if !requested_tools.is_empty()
            && !validate_deepseek_tool_arguments(requested_tools, &name, &args)
        {
            return (raw_text.to_string(), None);
        }
        if let Some(fn_obj) = call.get_mut("function").and_then(Value::as_object_mut) {
            fn_obj.insert(
                "arguments".into(),
                Value::String(Value::Object(args).to_string()),
            );
        }
        cleaned.push(call);
    }
    (content, Some(cleaned))
}

fn parse_native_deepseek_calls(
    text: &str,
    id_seed: &str,
    requested_tools: &[Value],
) -> (String, Option<Vec<Value>>, bool) {
    static NATIVE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?s)(?:<\|tool_call_begin\|>|<｜tool▁call▁begin｜>)[\s\n]*([^<\s]+)[\s\n]*(?:<\|tool_call_argument_begin\|>|<｜tool▁call▁argument▁begin｜>)(.*?)(?:<\|tool_call_argument_end\|>|<｜tool▁call▁argument▁end｜>)[\s\n]*(?:<\|tool_call_end\|>|<｜tool▁call▁end｜>)").ok()
    });
    static DSML_NATIVE_INVOKE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))invoke\b([^>]*)>(.*?)</(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))invoke\s*>").ok()
    });
    static DSML_NATIVE_PARAM_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))parameter\b([^>]*)>(.*?)(?:</(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))parameter\s*>|<(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))parameter\s*>)").ok()
    });
    static DSML_WRAPPER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))calls\s*>.*?</(?:(?:\|DSML\|)|(?:｜｜DSML｜｜))calls\s*>").ok()
    });

    let requested = get_requested_tool_names(requested_tools);
    let mut calls: Vec<Value> = Vec::new();
    let mut ranges: Vec<(usize, usize)> = Vec::new();

    if let Some(re) = NATIVE_RE.as_ref() {
        for caps in re.captures_iter(text) {
            let (Some(full), Some(name_m), Some(args_m)) = (caps.get(0), caps.get(1), caps.get(2))
            else {
                continue;
            };
            let Some(resolved) = resolve_requested_tool_name(name_m.as_str(), &requested) else {
                continue;
            };
            let Ok(Value::Object(mut parsed)) =
                serde_json::from_str::<Value>(args_m.as_str().trim())
            else {
                continue;
            };
            coerce_deepseek_string_args(&mut parsed, &resolved, requested_tools);
            calls.push(json!({
                "id": format!("{id_seed}_{}", calls.len()),
                "type": "function",
                "function": {
                    "name": resolved,
                    "arguments": Value::Object(parsed).to_string(),
                }
            }));
            ranges.push((full.start(), full.end()));
        }
    }

    if let Some(re) = DSML_NATIVE_INVOKE_RE.as_ref() {
        for caps in re.captures_iter(text) {
            let (Some(full), Some(attrs_m), Some(body_m)) = (caps.get(0), caps.get(1), caps.get(2))
            else {
                continue;
            };
            let Some(raw_name) = get_xml_attr(attrs_m.as_str(), "name") else {
                continue;
            };
            let Some(resolved) = resolve_requested_tool_name(&raw_name, &requested) else {
                continue;
            };
            let mut args = Map::new();
            let mut found = false;
            if let Some(pre) = DSML_NATIVE_PARAM_RE.as_ref() {
                for pcaps in pre.captures_iter(body_m.as_str()) {
                    if let (Some(pa), Some(pv)) = (pcaps.get(1), pcaps.get(2)) {
                        if let Some(p_name) = get_xml_attr(pa.as_str(), "name") {
                            let raw = pv.as_str().trim();
                            let val = serde_json::from_str::<Value>(raw)
                                .unwrap_or_else(|_| Value::String(raw.to_string()));
                            args.insert(p_name, val);
                            found = true;
                        }
                    }
                }
            }
            if !found && !body_m.as_str().trim().is_empty() {
                continue;
            }
            coerce_deepseek_string_args(&mut args, &resolved, requested_tools);
            calls.push(json!({
                "id": format!("{id_seed}_{}", calls.len()),
                "type": "function",
                "function": {
                    "name": resolved,
                    "arguments": Value::Object(args).to_string(),
                }
            }));
            ranges.push((full.start(), full.end()));
        }
    }

    if !calls.is_empty() {
        if let Some(wre) = DSML_WRAPPER_RE.as_ref() {
            for m in wre.find_iter(text) {
                if ranges.iter().any(|&(s, e)| s >= m.start() && e <= m.end()) {
                    ranges.push((m.start(), m.end()));
                }
            }
        }
    }

    let recognized = text.contains("|DSML|")
        || text.contains("｜｜DSML｜｜")
        || text.contains("<|tool_call_")
        || text.contains("<｜tool▁call▁");
    if calls.is_empty() {
        (text.to_string(), None, recognized)
    } else {
        (strip_ranges_lines(text, &ranges), Some(calls), recognized)
    }
}

fn coerce_deepseek_string_args(args: &mut Map<String, Value>, name: &str, tools: &[Value]) {
    let Some(props) = tools
        .iter()
        .find(|t| t.pointer("/function/name").and_then(Value::as_str) == Some(name))
        .and_then(|t| t.pointer("/function/parameters/properties"))
        .and_then(Value::as_object)
    else {
        return;
    };
    for (k, v) in args.iter_mut() {
        if props
            .get(k)
            .and_then(|p| p.get("type"))
            .and_then(Value::as_str)
            == Some("string")
            && !v.is_string()
        {
            *v = Value::String(v.to_string());
        }
    }
}

/// Port of `parseDeepSeekToolCalls(text, idSeed, requestedTools)` in `deepseekWebTools.js`.
pub fn parse_deepseek_tool_calls(
    raw_text: &str,
    id_seed: &str,
    requested_tools: &[Value],
    nonce: &str,
) -> (String, Option<Vec<Value>>) {
    static DISCLAIMER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)\s*This response is AI-generated, for reference only\.\s*$").ok()
    });
    static DSML_ANY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)</?[｜|]{2}DSML[｜|]{2}\s*(?:calls|invoke|parameter)\b[^>]*>|<[｜|]{2}DSML[｜|]{2}\s*/\s*(?:calls|invoke|parameter)\s*>").ok()
    });
    static CLEAN_PARAM_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?is)<parameter\b[^>]*>.*?(?:</parameter>|$)").ok());
    static CLEAN_STRAY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)</?(?:parameter|invoke|tool|calls|tool_calls|function_calls)\b[^>]*>").ok()
    });
    static TRIPLE_NL: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\n{3,}").ok());

    if raw_text.is_empty() {
        return (String::new(), None);
    }

    let mut text = match DISCLAIMER_RE.as_ref() {
        Some(re) => re.replace(raw_text, "").into_owned(),
        None => raw_text.to_string(),
    };

    let requested = get_requested_tool_names(requested_tools);
    let (dsml_calls, dsml_strip_raw) = parse_dsml_blocks(&text, &requested);
    let has_dsml = !dsml_calls.is_empty();

    if !has_dsml {
        let has_tag_block = text.contains("<tool")
            && (text.contains("<tool ") || text.contains("<tool>") || text.contains("<tool:"));
        let (native_content, native_calls, native_recog) =
            parse_native_deepseek_calls(&text, id_seed, requested_tools);
        if native_recog && (native_calls.is_some() || !has_tag_block) {
            return match native_calls {
                Some(calls) => finalize_deepseek_bound_calls(
                    &text,
                    native_content,
                    calls,
                    requested_tools,
                    nonce,
                    true,
                ),
                None => (text, None),
            };
        }
        text = normalize_deepseek_markup(&text);
    }

    let tokens = tokenize_ds_tool_tags(&text);
    if tokens.is_empty() && !has_dsml {
        let (clean, calls) = parse_tool_calls_from_text_full(
            &text,
            id_seed,
            if requested_tools.is_empty() {
                None
            } else {
                Some(requested_tools)
            },
            if nonce.is_empty() { None } else { Some(nonce) },
        );
        return finalize_deepseek_bound_calls(&text, clean, calls, requested_tools, nonce, true);
    }

    let schema_map = build_schema_param_map(requested_tools);
    let blocks = pair_ds_tool_blocks(&tokens, text.len());

    let mut leaf_blocks: Vec<&DsToolBlock> = blocks
        .iter()
        .enumerate()
        .filter(|(i, b)| {
            !blocks.iter().enumerate().any(|(j, o)| {
                *i != j && o.open.start >= b.inner_start && o.close_end <= b.inner_end
            })
        })
        .map(|(_, b)| b)
        .collect();
    leaf_blocks.sort_by_key(|b| b.open.start);

    let mut found: Vec<(usize, usize, String, String)> = Vec::new();
    for block in leaf_blocks {
        let tag_name = if !block.open.suffix.is_empty() {
            block.open.suffix.clone()
        } else {
            get_xml_attr(&block.open.attrs, "name")
                .or_else(|| get_xml_attr(&block.open.attrs, "id"))
                .unwrap_or_default()
        };
        let raw_inner = text.get(block.inner_start..block.inner_end).unwrap_or("");
        let inner = match DSML_ANY_RE.as_ref() {
            Some(re) => re.replace_all(raw_inner, "").into_owned(),
            None => raw_inner.to_string(),
        };
        let Some((call_name, call_args)) =
            extract_ds_call(&tag_name, &inner, &requested, &schema_map)
        else {
            continue;
        };
        if !nonce.is_empty() {
            if let Some(parsed_inner) = parse_loose_json_object(&inner) {
                if parsed_inner.get("name").and_then(Value::as_str).is_some() {
                    if let Some(nval) = parsed_inner.get("_nonce") {
                        if nval.as_str() != Some(nonce) {
                            continue;
                        }
                    }
                }
            }
        }
        found.push((block.open.start, block.close_end, call_name, call_args));
    }

    let dsml_strip = if has_dsml {
        for (start, end, name, args) in dsml_calls {
            found.push((start, end, name, Value::Object(args).to_string()));
        }
        dsml_strip_raw
    } else {
        Vec::new()
    };

    if found.is_empty() {
        return (text, None);
    }

    found.sort_by_key(|f| f.0);
    let mut tool_calls = Vec::with_capacity(found.len());
    let mut accepted_ranges = Vec::with_capacity(found.len());
    for (start, end, name, args) in found {
        tool_calls.push(json!({
            "id": format!("{id_seed}_{}", tool_calls.len()),
            "type": "function",
            "function": {
                "name": name,
                "arguments": args,
            }
        }));
        accepted_ranges.push((start, end));
    }

    let mut ranges = accepted_ranges.clone();
    ranges.extend(dsml_strip);
    for tok in &tokens {
        if !accepted_ranges
            .iter()
            .any(|&(s, e)| tok.start >= s && tok.end <= e)
        {
            ranges.push((tok.start, tok.end));
        }
    }

    let mut content = strip_ranges_lines(&text, &ranges);
    if !tool_calls.is_empty() {
        if let Some(re) = CLEAN_PARAM_RE.as_ref() {
            content = re.replace_all(&content, "").into_owned();
        }
        if let Some(re) = CLEAN_STRAY_RE.as_ref() {
            content = re.replace_all(&content, "").into_owned();
        }
        if let Some(re) = TRIPLE_NL.as_ref() {
            content = re.replace_all(&content, "\n\n").into_owned();
        }
        content = content.trim().to_string();
    }

    finalize_deepseek_bound_calls(&text, content, tool_calls, requested_tools, nonce, false)
}

// ── DeepSeek SSE Parser (`transformSSE` / `collectSSEContent`) ───────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeepSeekStreamEvent {
    Content(String),
    Reasoning(String),
    Finished,
    Done,
}

/// Stateful DeepSeek Web SSE line parser (handles fragments, thinking/content paths,
/// search_results + BATCH cite_index updates, and `response/status=FINISHED`).
pub struct DeepSeekSseParser {
    model: String,
    thinking_model: bool,
    current_path: String,
    search_results: Vec<DeepSeekSearchResult>,
    pub saw_finished: bool,
    pub last_message_id: Option<Value>,
}

impl DeepSeekSseParser {
    pub fn new(model: &str) -> Self {
        let m = if model.trim().is_empty() {
            "deepseek-web".to_string()
        } else {
            model.trim().to_string()
        };
        let thinking_model = is_deepseek_thinking_model(&m);
        Self {
            model: m,
            thinking_model,
            current_path: String::new(),
            search_results: Vec::new(),
            saw_finished: false,
            last_message_id: None,
        }
    }

    fn emit_by_path(&self, raw: &str, out: &mut Vec<DeepSeekStreamEvent>) {
        let text = format_deepseek_stream_content(raw, &self.model);
        if text.is_empty() {
            return;
        }
        let path = if !self.current_path.is_empty() {
            self.current_path.as_str()
        } else if self.thinking_model {
            "thinking"
        } else if is_deepseek_search_model(&self.model) {
            "content"
        } else {
            ""
        };
        if path == "thinking" {
            out.push(DeepSeekStreamEvent::Reasoning(text));
        } else {
            out.push(DeepSeekStreamEvent::Content(text));
        }
    }

    fn apply_fragment_type(&mut self, frag: &Value) {
        let ty = frag
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if ty == "THINK" {
            self.current_path = "thinking".to_string();
        } else if ty == "ANSWER" || ty == "RESPONSE" {
            self.current_path = "content".to_string();
        }
    }

    fn handle_fragment(
        &mut self,
        frag: &Value,
        set_path_from_type: bool,
        out: &mut Vec<DeepSeekStreamEvent>,
    ) {
        if set_path_from_type {
            self.apply_fragment_type(frag);
        }
        let Some(content) = frag
            .get("content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        if !set_path_from_type {
            self.apply_fragment_type(frag);
        }
        self.emit_by_path(content, out);
    }

    /// Parse one SSE line (without trailing `\n`) into zero or more normalized events.
    pub fn process_line(&mut self, raw_line: &str) -> Vec<DeepSeekStreamEvent> {
        static CITE_IDX_RE: LazyLock<Option<Regex>> =
            LazyLock::new(|| Regex::new(r"^(\d+)/cite_index$").ok());

        let line = raw_line.trim_end_matches('\r');
        let Some(rest) = line.strip_prefix("data:") else {
            return Vec::new();
        };
        let payload = rest.trim();
        if payload == "[DONE]" {
            return vec![DeepSeekStreamEvent::Done];
        }
        let Ok(data) = serde_json::from_str::<Value>(payload) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        let p = data.get("p").and_then(Value::as_str);
        let o = data.get("o").and_then(Value::as_str);
        let v = data.get("v");

        if let Some(resp_obj) = v.and_then(|val| val.get("response")) {
            if let Some(mid) = resp_obj
                .get("message_id")
                .or_else(|| resp_obj.get("id"))
                .filter(|m| !m.is_null())
            {
                self.last_message_id = Some(mid.clone());
            }
            if resp_obj.get("thinking_enabled").and_then(Value::as_bool) == Some(true) {
                self.current_path = "thinking".to_string();
            } else if resp_obj.get("thinking_enabled").and_then(Value::as_bool) == Some(false) {
                self.current_path = "content".to_string();
            }
            if let Some(frags) = resp_obj.get("fragments").and_then(Value::as_array) {
                for frag in frags {
                    self.handle_fragment(frag, false, &mut out);
                }
            }
        }

        if p == Some("response/fragments") {
            if let Some(arr) = v.and_then(Value::as_array) {
                for frag in arr {
                    self.handle_fragment(frag, true, &mut out);
                }
            } else if let Some(obj) = v.filter(|val| val.is_object()) {
                self.handle_fragment(obj, true, &mut out);
            }
        }

        if p == Some("response") {
            if let Some(arr) = v.and_then(Value::as_array) {
                for entry in arr {
                    if entry.get("p").and_then(Value::as_str) == Some("response")
                        && entry
                            .pointer("/v/thinking_enabled")
                            .and_then(Value::as_bool)
                            == Some(true)
                    {
                        self.current_path = "thinking".to_string();
                    }
                }
            }
        }

        if p == Some("response/search_status") {
            return out;
        }

        if p == Some("response/search_results") {
            if let Some(arr) = v.and_then(Value::as_array) {
                if o != Some("BATCH") {
                    self.search_results.clear();
                    for item in arr {
                        self.search_results.push(DeepSeekSearchResult {
                            cite_index: item.get("cite_index").and_then(Value::as_i64),
                            title: item
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            url: item
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                        });
                    }
                } else if let Some(re) = CITE_IDX_RE.as_ref() {
                    for op in arr {
                        let op_p = op.get("p").and_then(Value::as_str).unwrap_or("");
                        if let Some(caps) = re.captures(op_p) {
                            if let Some(idx) =
                                caps.get(1).and_then(|m| m.as_str().parse::<usize>().ok())
                            {
                                if let Some(target) = self.search_results.get_mut(idx) {
                                    target.cite_index = op.get("v").and_then(Value::as_i64);
                                }
                            }
                        }
                    }
                }
            }
            return out;
        }

        if let Some(s) = v.and_then(Value::as_str) {
            if p == Some("response/status") && s == "FINISHED" {
                self.saw_finished = true;
                out.push(DeepSeekStreamEvent::Finished);
                return out;
            }
            self.emit_by_path(s, &mut out);
        } else if p == Some("response") {
            if let Some(arr) = v.and_then(Value::as_array) {
                for entry in arr {
                    if let Some(inner) = entry.get("v").and_then(Value::as_array) {
                        let joined: String = inner
                            .iter()
                            .filter_map(|it| it.get("content").and_then(Value::as_str))
                            .collect();
                        if !joined.is_empty() {
                            self.emit_by_path(&joined, &mut out);
                        }
                    }
                }
            }
        }

        out
    }

    pub fn citations_markdown(&self) -> String {
        append_deepseek_search_citations(&self.search_results, &self.model)
    }
}

fn parse_deepseek_error_payload(payload: &Value) -> Option<(i64, String)> {
    let obj = payload.as_object()?;
    let code = obj.get("code").and_then(Value::as_i64)?;
    if code == 0 {
        return None;
    }
    let msg = obj
        .get("msg")
        .and_then(Value::as_str)
        .or_else(|| payload.pointer("/data/biz_msg").and_then(Value::as_str))
        .unwrap_or("");
    let message = if msg.is_empty() {
        format!("DeepSeek error {code}")
    } else {
        msg.to_string()
    };
    Some((code, message))
}

async fn acquire_deepseek_access_token(
    clients: &HttpClients,
    credentials: &Credentials,
    timeout: Duration,
    user_token: &str,
) -> Result<String, String> {
    if let Some(cached) = ds_token_cache_get(user_token) {
        return Ok(cached);
    }

    let url = format!("{DEEPSEEK_API_BASE}/v0/users/current");
    let client = clients.client_for(&url, Some(credentials))?;
    let mut headers = deepseek_fake_headers();
    headers.insert("Authorization".into(), format!("Bearer {user_token}"));

    let resp = tokio::time::timeout(
        timeout,
        client.get(&url).headers(build_header_map(&headers)).send(),
    )
    .await
    .map_err(|_| "DeepSeek users/current timed out".to_string())?
    .map_err(|e| format!("users/current request failed: {e}"))?;

    let status = resp.status().as_u16();
    if status == 401 || status == 403 {
        return Err(
            "Token invalid or expired — get a new userToken from DeepSeek localStorage".to_string(),
        );
    }
    if !resp.status().is_success() {
        return Err(format!("users/current HTTP {status}"));
    }

    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("users/current invalid JSON: {e}"))?;
    if let Some((code, msg)) = parse_deepseek_error_payload(&json) {
        ds_token_cache_delete(user_token);
        return Err(format!("DeepSeek rejected token: {msg} (code={code})"));
    }
    let token = json
        .pointer("/data/biz_data/token")
        .or_else(|| json.pointer("/biz_data/token"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            let err_msg = json
                .get("msg")
                .or_else(|| json.pointer("/data/biz_msg"))
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            format!("Failed to acquire token: {err_msg}")
        })?
        .to_string();

    ds_token_cache_set(user_token, token.clone());
    Ok(token)
}

async fn create_deepseek_session(
    clients: &HttpClients,
    credentials: &Credentials,
    timeout: Duration,
    access_token: &str,
) -> Result<String, String> {
    let url = format!("{DEEPSEEK_API_BASE}/v0/chat_session/create");
    let client = clients.client_for(&url, Some(credentials))?;
    let mut headers = deepseek_fake_headers();
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    headers.insert("Cookie".into(), generate_deepseek_fake_cookie());

    let resp = tokio::time::timeout(
        timeout,
        client
            .post(&url)
            .headers(build_header_map(&headers))
            .body("{}")
            .send(),
    )
    .await
    .map_err(|_| "chat_session/create timed out".to_string())?
    .map_err(|e| format!("chat_session/create request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "chat_session/create HTTP {}",
            resp.status().as_u16()
        ));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("chat_session/create invalid JSON: {e}"))?;
    let id = json
        .pointer("/data/biz_data/chat_session/id")
        .or_else(|| json.pointer("/biz_data/chat_session/id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("No session id: code={:?}", json.get("code")))?;
    Ok(id.to_string())
}

async fn delete_deepseek_session(client: Client, access_token: String, session_id: String) {
    let url = format!("{DEEPSEEK_API_BASE}/v0/chat_session/delete");
    let mut headers = deepseek_fake_headers();
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    let body = json!({ "chat_session_id": session_id }).to_string();
    let _ = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&url)
            .headers(build_header_map(&headers))
            .body(body)
            .send(),
    )
    .await;
}

async fn request_deepseek_pow_challenge(
    clients: &HttpClients,
    credentials: &Credentials,
    timeout: Duration,
    access_token: &str,
    target_path: &str,
) -> Result<DeepSeekPowChallenge, String> {
    let url = format!("{DEEPSEEK_API_BASE}/v0/chat/create_pow_challenge");
    let client = clients.client_for(&url, Some(credentials))?;
    let mut headers = deepseek_fake_headers();
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));

    let body = json!({ "target_path": target_path }).to_string();
    let resp = tokio::time::timeout(
        timeout,
        client
            .post(&url)
            .headers(build_header_map(&headers))
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| "create_pow_challenge timed out".to_string())?
    .map_err(|e| format!("create_pow_challenge request failed: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "create_pow_challenge HTTP {}",
            resp.status().as_u16()
        ));
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|e| format!("create_pow_challenge invalid JSON: {e}"))?;
    let c = json
        .pointer("/data/biz_data/challenge")
        .or_else(|| json.pointer("/biz_data/challenge"))
        .and_then(Value::as_object)
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?;

    let algorithm = c
        .get("algorithm")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?
        .to_string();
    let challenge = c
        .get("challenge")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?
        .to_string();
    let salt = c
        .get("salt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?
        .to_string();
    let signature = c
        .get("signature")
        .and_then(Value::as_str)
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?
        .to_string();
    let difficulty = c
        .get("difficulty")
        .and_then(Value::as_u64)
        .filter(|&d| d >= 1)
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?;
    let expire_at = c
        .get("expire_at")
        .and_then(Value::as_i64)
        .filter(|&e| e >= 0)
        .ok_or_else(|| "Invalid DeepSeek PoW challenge".to_string())?;

    Ok(DeepSeekPowChallenge {
        algorithm,
        challenge,
        salt,
        signature,
        difficulty,
        expire_at,
        target_path: target_path.to_string(),
    })
}

async fn solve_deepseek_pow_async(challenge: &DeepSeekPowChallenge) -> Result<String, String> {
    if challenge.algorithm != "DeepSeekHashV1" {
        return Err(format!(
            "Unsupported DeepSeek PoW algorithm: {}",
            challenge.algorithm
        ));
    }
    let ch = challenge.challenge.clone();
    let salt = challenge.salt.clone();
    let diff = challenge.difficulty;
    let exp = challenge.expire_at;

    let answer = tokio::time::timeout(
        Duration::from_millis(DEEPSEEK_POW_TIMEOUT_MS),
        tokio::task::spawn_blocking(move || solve_deepseek_hash_v1(&ch, &salt, diff, exp)),
    )
    .await
    .map_err(|_| format!("DeepSeek PoW computation exceeded {DEEPSEEK_POW_TIMEOUT_MS}ms"))?
    .map_err(|e| format!("DeepSeek PoW worker failed: {e}"))?
    .ok_or_else(|| "PoW solver failed".to_string())?;

    Ok(encode_deepseek_pow_response(challenge, answer))
}

async fn collect_deepseek_sse_content(
    response: reqwest::Response,
    model: &str,
) -> Result<(String, String, Option<Value>), String> {
    let mut parser = DeepSeekSseParser::new(model);
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut stream = response.bytes_stream();
    let mut buf = String::new();

    while let Some(item) = stream.next().await {
        let bytes = item.map_err(|e| format!("DeepSeek SSE read error: {e}"))?;
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line = buf.get(..nl).unwrap_or("").to_string();
            buf = buf.get(nl + 1..).unwrap_or("").to_string();
            for ev in parser.process_line(&line) {
                match ev {
                    DeepSeekStreamEvent::Content(t) => content.push_str(&t),
                    DeepSeekStreamEvent::Reasoning(t) => reasoning.push_str(&t),
                    DeepSeekStreamEvent::Finished | DeepSeekStreamEvent::Done => {}
                }
            }
        }
    }
    if !buf.trim().is_empty() {
        for ev in parser.process_line(&buf) {
            match ev {
                DeepSeekStreamEvent::Content(t) => content.push_str(&t),
                DeepSeekStreamEvent::Reasoning(t) => reasoning.push_str(&t),
                DeepSeekStreamEvent::Finished | DeepSeekStreamEvent::Done => {}
            }
        }
    }

    let citations = parser.citations_markdown();
    if !citations.is_empty() {
        content.push_str("\n\n");
        content.push_str(&citations);
    }

    if !parser.saw_finished {
        return Err(
            "DeepSeek web session ended before completion (no FINISHED signal received) — likely a dropped cookie session or network interruption upstream. Retry the request.".to_string(),
        );
    }

    Ok((content, reasoning, parser.last_message_id))
}

fn spawn_deepseek_sse_transform(
    response: reqwest::Response,
    model: String,
    cleanup: Option<(Client, String, String)>,
    persist_update: Option<(String, String)>,
) -> reqwest::Response {
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
    tokio::spawn(async move {
        let id = format!("chatcmpl-{}-{}", now_epoch_ms(), random_base36_suffix(6));
        let created = now_epoch_secs();
        let mut parser = DeepSeekSseParser::new(&model);
        let mut emitted_role = false;
        let mut stream = response.bytes_stream();
        let mut buf = String::new();
        let mut drain_deadline: Option<tokio::time::Instant> = None;

        let make_chunk = |delta: Value, finish: Option<&str>| -> Bytes {
            let payload = json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "system_fingerprint": null,
                "choices": [{
                    "index": 0,
                    "delta": delta,
                    "finish_reason": finish,
                    "logprobs": null,
                }]
            });
            Bytes::from(sse_chunk_line(&payload))
        };

        async fn send_chunk(tx: &mpsc::Sender<Result<Bytes, std::io::Error>>, b: Bytes) -> bool {
            tx.send(Ok(b)).await.is_ok()
        }

        loop {
            let next_item = if let Some(deadline) = drain_deadline {
                tokio::select! {
                    item = stream.next() => Some(item),
                    _ = tokio::time::sleep_until(deadline) => None,
                }
            } else {
                Some(stream.next().await)
            };

            let Some(maybe_chunk) = next_item else {
                // 750ms FINISHED drain elapsed: close stream cleanly.
                break;
            };
            let Some(chunk_res) = maybe_chunk else {
                break;
            };
            let Ok(bytes) = chunk_res else {
                break;
            };

            buf.push_str(&String::from_utf8_lossy(&bytes));
            let mut should_stop = false;
            while let Some(nl) = buf.find('\n') {
                let line = buf.get(..nl).unwrap_or("").to_string();
                buf = buf.get(nl + 1..).unwrap_or("").to_string();
                let events = parser.process_line(&line);
                if events.is_empty() && drain_deadline.is_some() && line.starts_with("data:") {
                    drain_deadline = Some(
                        tokio::time::Instant::now()
                            + Duration::from_millis(DEEPSEEK_FINISHED_DRAIN_MS),
                    );
                }
                for ev in events {
                    match ev {
                        DeepSeekStreamEvent::Content(text) => {
                            if !emitted_role {
                                emitted_role = true;
                                if !send_chunk(
                                    &tx,
                                    make_chunk(json!({"role":"assistant","content":""}), None),
                                )
                                .await
                                {
                                    should_stop = true;
                                    break;
                                }
                            }
                            if !send_chunk(&tx, make_chunk(json!({"content": text}), None)).await {
                                should_stop = true;
                                break;
                            }
                        }
                        DeepSeekStreamEvent::Reasoning(text) => {
                            if !emitted_role {
                                emitted_role = true;
                                if !send_chunk(
                                    &tx,
                                    make_chunk(json!({"role":"assistant","content":""}), None),
                                )
                                .await
                                {
                                    should_stop = true;
                                    break;
                                }
                            }
                            if !send_chunk(
                                &tx,
                                make_chunk(json!({"reasoning_content": text}), None),
                            )
                            .await
                            {
                                should_stop = true;
                                break;
                            }
                        }
                        DeepSeekStreamEvent::Finished => {
                            drain_deadline = Some(
                                tokio::time::Instant::now()
                                    + Duration::from_millis(DEEPSEEK_FINISHED_DRAIN_MS),
                            );
                        }
                        DeepSeekStreamEvent::Done => {
                            should_stop = true;
                            break;
                        }
                    }
                    if drain_deadline.is_some() {
                        drain_deadline = Some(
                            tokio::time::Instant::now()
                                + Duration::from_millis(DEEPSEEK_FINISHED_DRAIN_MS),
                        );
                    }
                }
                if should_stop {
                    break;
                }
            }
            if should_stop {
                break;
            }
        }

        let citations = parser.citations_markdown();
        if !citations.is_empty() {
            if !emitted_role {
                emitted_role = true;
                let _ = send_chunk(
                    &tx,
                    make_chunk(json!({"role":"assistant","content":""}), None),
                )
                .await;
            }
            let _ = send_chunk(
                &tx,
                make_chunk(json!({"content": format!("\n\n{citations}")}), None),
            )
            .await;
        }
        if !emitted_role {
            let _ = send_chunk(
                &tx,
                make_chunk(json!({"role":"assistant","content":""}), None),
            )
            .await;
        }
        let _ = send_chunk(&tx, make_chunk(json!({}), Some("stop"))).await;
        let _ = send_chunk(&tx, Bytes::from_static(SSE_DONE.as_bytes())).await;

        if let Some((user_token, sid)) = persist_update {
            if parser.last_message_id.is_some() {
                ds_session_cache_set(&user_token, sid, parser.last_message_id);
            }
        }
        if let Some((client, access_token, sid)) = cleanup {
            delete_deepseek_session(client, access_token, sid).await;
        }
    });

    build_sse_response_from_rx(rx)
}

fn build_deepseek_tool_aware_result(
    stream: bool,
    client_model: &str,
    content: &str,
    reasoning_content: &str,
    tool_calls: Option<Vec<Value>>,
    req_headers: IndexMap<String, String>,
    request_payload: Value,
) -> ExecuteResponse {
    let has_calls = tool_calls.as_ref().is_some_and(|c| !c.is_empty());
    let finish_reason = if has_calls { "tool_calls" } else { "stop" };
    let id = format!("chatcmpl-{}", now_epoch_ms());
    let created = now_epoch_secs();

    if stream {
        let mut sse = String::new();
        let emit = |sse: &mut String, delta: Value, finish: Option<&str>| {
            sse.push_str(&sse_chunk_line(&json!({
                "id": id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": client_model,
                "system_fingerprint": null,
                "choices": [{
                    "index": 0,
                    "delta": delta,
                    "finish_reason": finish,
                    "logprobs": null,
                }]
            })));
        };
        emit(
            &mut sse,
            json!({ "role": "assistant", "content": "" }),
            None,
        );
        if !reasoning_content.is_empty() {
            emit(
                &mut sse,
                json!({ "reasoning_content": reasoning_content }),
                None,
            );
        }
        if !content.is_empty() {
            emit(&mut sse, json!({ "content": content }), None);
        }
        if let Some(calls) = tool_calls {
            let indexed: Vec<Value> = calls
                .into_iter()
                .enumerate()
                .map(|(i, tc)| {
                    json!({
                        "index": i,
                        "id": tc.get("id").cloned().unwrap_or(Value::Null),
                        "type": "function",
                        "function": {
                            "name": tc.pointer("/function/name").cloned().unwrap_or(Value::Null),
                            "arguments": tc.pointer("/function/arguments").cloned().unwrap_or(Value::String("{}".into())),
                        }
                    })
                })
                .collect();
            emit(&mut sse, json!({ "tool_calls": indexed }), None);
        }
        emit(&mut sse, json!({}), Some(finish_reason));
        sse.push_str(SSE_DONE);

        return ExecuteResponse {
            response: build_sse_response_from_string(sse),
            url: DEEPSEEK_COMPLETION_URL.to_string(),
            headers: req_headers,
            transformed_body: request_payload,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        };
    }

    let mut message = Map::new();
    message.insert("role".into(), Value::String("assistant".into()));
    message.insert("content".into(), Value::String(content.to_string()));
    if !reasoning_content.is_empty() {
        message.insert(
            "reasoning_content".into(),
            Value::String(reasoning_content.to_string()),
        );
    }
    if let Some(calls) = tool_calls.filter(|c| !c.is_empty()) {
        message.insert("tool_calls".into(), Value::Array(calls));
        if content.is_empty() {
            message.insert("content".into(), Value::Null);
        }
    }
    let openai_resp = json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": client_model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason,
            "logprobs": null,
        }],
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
    });
    ExecuteResponse {
        response: build_synthetic_json_response(200, &openai_resp),
        url: DEEPSEEK_COMPLETION_URL.to_string(),
        headers: req_headers,
        transformed_body: request_payload,
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    }
}

async fn execute_deepseek_web(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let body = &req.body;
    let requested_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_tools = !requested_tools.is_empty();
    let tool_nonce = if has_tools {
        generate_tool_nonce()
    } else {
        String::new()
    };
    let tool_system_prompt = if has_tools {
        serialize_deepseek_tool_prompt(&requested_tools, &tool_nonce)
    } else {
        String::new()
    };

    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut prompt_messages = Vec::with_capacity(messages.len() + 1);
    if !tool_system_prompt.is_empty() {
        prompt_messages.push(json!({ "role": "system", "content": tool_system_prompt }));
    }
    prompt_messages.extend(messages.iter().cloned());

    let Some(user_token) = extract_deepseek_user_token(req.credentials) else {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                400,
                "Missing userToken — paste it from DeepSeek localStorage (DevTools → Application → Local Storage → chat.deepseek.com → userToken)",
                "upstream_error",
                Some(Value::String("HTTP_400".into())),
            ),
            url: DEEPSEEK_COMPLETION_URL.to_string(),
            headers: IndexMap::new(),
            transformed_body: body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    };

    let (model_type, thinking_enabled, search_enabled) =
        resolve_deepseek_model_options(req.model, body);
    let persist_session = req
        .credentials
        .provider_specific_data
        .get("persistSession")
        .and_then(Value::as_bool)
        == Some(true);
    let history_window = req
        .credentials
        .provider_specific_data
        .get("historyWindow")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let ref_file_ids = body
        .get("ref_file_ids")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let explicit_parent_id = body.get("parent_message_id").cloned();

    let timeout = cfg.fetch_connect_timeout;
    let access_token =
        match acquire_deepseek_access_token(clients, req.credentials, timeout, &user_token).await {
            Ok(tok) => tok,
            Err(msg) => {
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        502,
                        &format!("DeepSeek error: {msg}"),
                        "upstream_error",
                        Some(Value::String("HTTP_502".into())),
                    ),
                    url: DEEPSEEK_COMPLETION_URL.to_string(),
                    headers: IndexMap::new(),
                    transformed_body: body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        };

    let prompt = if has_tools {
        build_deepseek_tool_conversation_prompt(&messages, &tool_system_prompt)
    } else {
        messages_to_deepseek_prompt(&prompt_messages, history_window)
    };

    let client = clients
        .client_for(DEEPSEEK_COMPLETION_URL, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;

    let (mut session_id, mut reused_session, mut parent_msg_id) = if persist_session {
        if let Some(cached) = ds_session_cache_get(&user_token) {
            (cached.session_id, true, cached.last_message_id)
        } else {
            match create_deepseek_session(clients, req.credentials, timeout, &access_token).await {
                Ok(created) => {
                    ds_session_cache_set(&user_token, created.clone(), None);
                    (created, false, None)
                }
                Err(msg) => {
                    return Ok(ExecuteResponse {
                        response: build_upstream_error_json(
                            502,
                            &format!("DeepSeek error: {msg}"),
                            "upstream_error",
                            Some(Value::String("HTTP_502".into())),
                        ),
                        url: DEEPSEEK_COMPLETION_URL.to_string(),
                        headers: IndexMap::new(),
                        transformed_body: body.clone(),
                        response_format: Some(Format::OpenAi),
                        renamed_tool_names: None,
                    });
                }
            }
        }
    } else {
        match create_deepseek_session(clients, req.credentials, timeout, &access_token).await {
            Ok(created) => (created, false, None),
            Err(msg) => {
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        502,
                        &format!("DeepSeek error: {msg}"),
                        "upstream_error",
                        Some(Value::String("HTTP_502".into())),
                    ),
                    url: DEEPSEEK_COMPLETION_URL.to_string(),
                    headers: IndexMap::new(),
                    transformed_body: body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        }
    };

    if explicit_parent_id.is_some() {
        parent_msg_id = explicit_parent_id.clone();
    }

    let tz_offset_secs = Local::now().offset().local_minus_utc();

    let perform_completion =
        |sid: String, parent_id: Option<Value>, completion_prompt: String, access_token: String| {
            let client = client.clone();
            let ref_file_ids = ref_file_ids.clone();
            async move {
                let challenge = request_deepseek_pow_challenge(
                    clients,
                    req.credentials,
                    timeout,
                    &access_token,
                    "/api/v0/chat/completion",
                )
                .await?;
                let pow_answer = solve_deepseek_pow_async(&challenge).await?;
                let mut req_headers = deepseek_fake_headers();
                req_headers.insert("Content-Type".into(), "application/json".into());
                req_headers.insert("Authorization".into(), format!("Bearer {access_token}"));
                req_headers.insert("X-Ds-Pow-Response".into(), pow_answer);
                req_headers.insert(
                    "X-Client-Timezone-Offset".into(),
                    tz_offset_secs.to_string(),
                );
                req_headers.insert("Cookie".into(), generate_deepseek_fake_cookie());

                let request_payload = json!({
                    "chat_session_id": sid,
                    "parent_message_id": parent_id.unwrap_or(Value::Null),
                    "model_type": model_type,
                    "prompt": completion_prompt,
                    "ref_file_ids": ref_file_ids,
                    "thinking_enabled": thinking_enabled,
                    "search_enabled": search_enabled,
                    "preempt": false,
                });
                let resp = tokio::time::timeout(
                    timeout,
                    client
                        .post(DEEPSEEK_COMPLETION_URL)
                        .headers(build_header_map(&req_headers))
                        .body(request_payload.to_string())
                        .send(),
                )
                .await
                .map_err(|_| "DeepSeek completion timed out".to_string())?
                .map_err(|e| format!("DeepSeek completion request failed: {e}"))?;

                Ok::<(reqwest::Response, IndexMap<String, String>, Value), String>((
                    resp,
                    req_headers,
                    request_payload,
                ))
            }
        };

    let (mut resp, mut req_headers, mut request_payload) = match perform_completion(
        session_id.clone(),
        parent_msg_id.clone(),
        prompt.clone(),
        access_token.clone(),
    )
    .await
    {
        Ok(triple) => triple,
        Err(msg) => {
            return Ok(ExecuteResponse {
                response: build_upstream_error_json(
                    502,
                    &format!("DeepSeek error: {msg}"),
                    "upstream_error",
                    Some(Value::String("HTTP_502".into())),
                ),
                url: DEEPSEEK_COMPLETION_URL.to_string(),
                headers: IndexMap::new(),
                transformed_body: body.clone(),
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
    };

    // Stale persisted session retry
    if !resp.status().is_success() && persist_session && reused_session {
        ds_session_cache_delete(&user_token);
        if let Ok(fresh_sid) =
            create_deepseek_session(clients, req.credentials, timeout, &access_token).await
        {
            ds_session_cache_set(&user_token, fresh_sid.clone(), None);
            session_id = fresh_sid;
            reused_session = false;
            if let Ok(triple) = perform_completion(
                session_id.clone(),
                None,
                prompt.clone(),
                access_token.clone(),
            )
            .await
            {
                resp = triple.0;
                req_headers = triple.1;
                request_payload = triple.2;
            }
        }
    }
    let _ = reused_session;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let mut err_msg = if status == 401 || status == 403 {
            ds_token_cache_delete(&user_token);
            "DeepSeek token expired — get a fresh userToken from localStorage.".to_string()
        } else if status == 429 {
            "DeepSeek rate limited. Wait and retry.".to_string()
        } else {
            format!("DeepSeek API error ({status})")
        };
        if let Ok(err_body) = resp.json::<Value>().await {
            if let Some((code, msg)) = parse_deepseek_error_payload(&err_body) {
                err_msg = format!("DeepSeek error {code}: {msg}");
            }
        }
        if persist_session {
            ds_session_cache_delete(&user_token);
        }
        tokio::spawn(delete_deepseek_session(
            client.clone(),
            access_token.clone(),
            session_id.clone(),
        ));
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                status,
                &err_msg,
                "upstream_error",
                Some(Value::String(format!("HTTP_{status}"))),
            ),
            url: DEEPSEEK_COMPLETION_URL.to_string(),
            headers: req_headers,
            transformed_body: request_payload,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Check for HTTP 200 with DeepSeek error JSON
    let ct = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ct.contains("application/json") {
        let text = resp.text().await.unwrap_or_default();
        if let Ok(json_body) = serde_json::from_str::<Value>(&text) {
            if let Some((code, msg)) = parse_deepseek_error_payload(&json_body) {
                let err_msg = format!("DeepSeek error {code}: {msg}");
                let status = if code == 40003 {
                    ds_token_cache_delete(&user_token);
                    401
                } else if code == 40002 {
                    429
                } else {
                    502
                };
                if persist_session {
                    ds_session_cache_delete(&user_token);
                }
                tokio::spawn(delete_deepseek_session(
                    client.clone(),
                    access_token.clone(),
                    session_id.clone(),
                ));
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        status,
                        &err_msg,
                        "upstream_error",
                        Some(json!(code)),
                    ),
                    url: DEEPSEEK_COMPLETION_URL.to_string(),
                    headers: req_headers,
                    transformed_body: request_payload,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
            if !persist_session {
                tokio::spawn(delete_deepseek_session(
                    client.clone(),
                    access_token.clone(),
                    session_id.clone(),
                ));
            }
            return Ok(ExecuteResponse {
                response: build_synthetic_json_response(200, &json_body),
                url: DEEPSEEK_COMPLETION_URL.to_string(),
                headers: req_headers,
                transformed_body: request_payload,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                502,
                "DeepSeek returned invalid JSON response",
                "upstream_error",
                Some(Value::String("HTTP_502".into())),
            ),
            url: DEEPSEEK_COMPLETION_URL.to_string(),
            headers: req_headers,
            transformed_body: request_payload,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let client_model = if req.model.trim().is_empty() {
        "deepseek-web"
    } else {
        req.model.trim()
    };

    // Tool-call mode: buffer, parse, repair once on malformed envelope
    if has_tools {
        let (mut content, mut reasoning, mut last_mid) =
            match collect_deepseek_sse_content(resp, client_model).await {
                Ok(v) => v,
                Err(msg) => {
                    if !persist_session {
                        delete_deepseek_session(client.clone(), access_token.clone(), session_id)
                            .await;
                    }
                    return Ok(ExecuteResponse {
                        response: build_upstream_error_json(
                            502,
                            &format!("DeepSeek error: {msg}"),
                            "upstream_error",
                            Some(Value::String("HTTP_502".into())),
                        ),
                        url: DEEPSEEK_COMPLETION_URL.to_string(),
                        headers: req_headers,
                        transformed_body: request_payload,
                        response_format: Some(Format::OpenAi),
                        renamed_tool_names: None,
                    });
                }
            };

        let id_seed = format!("call-{}", now_epoch_ms());
        let (mut parsed_content, mut parsed_calls) =
            parse_deepseek_tool_calls(&content, &id_seed, &requested_tools, &tool_nonce);

        if has_malformed_deepseek_tool_intent(&parsed_content, &requested_tools) {
            ds_session_cache_delete(&user_token);
            delete_deepseek_session(client.clone(), access_token.clone(), session_id.clone()).await;
            if let Ok(fresh_sid) =
                create_deepseek_session(clients, req.credentials, timeout, &access_token).await
            {
                session_id = fresh_sid;
                if persist_session {
                    ds_session_cache_set(&user_token, session_id.clone(), None);
                }
                let repair_prompt = [
                    prompt.as_str(),
                    "Your previous response used an invalid tool envelope and was rejected.",
                    "Retry the requested next action from scratch. Follow the client tool contract exactly, including its _nonce binding and argument schema. Do not emit bare JSON or unbound DSML.",
                ]
                .join("\n\n");
                match perform_completion(
                    session_id.clone(),
                    None,
                    repair_prompt,
                    access_token.clone(),
                )
                .await
                {
                    Ok((repair_resp, repair_headers, repair_payload))
                        if repair_resp.status().is_success() =>
                    {
                        req_headers = repair_headers;
                        request_payload = repair_payload;
                        if let Ok((c2, r2, m2)) =
                            collect_deepseek_sse_content(repair_resp, client_model).await
                        {
                            content = c2;
                            reasoning = r2;
                            last_mid = m2;
                            let seed2 = format!("call-{}", now_epoch_ms());
                            let (pc2, calls2) = parse_deepseek_tool_calls(
                                &content,
                                &seed2,
                                &requested_tools,
                                &tool_nonce,
                            );
                            parsed_content = pc2;
                            parsed_calls = calls2;
                            if has_malformed_deepseek_tool_markup(&parsed_content) {
                                if !persist_session {
                                    delete_deepseek_session(client, access_token, session_id).await;
                                }
                                return Ok(ExecuteResponse {
                                    response: build_upstream_error_json(
                                        502,
                                        "DeepSeek emitted an invalid tool call after repair.",
                                        "upstream_error",
                                        Some(Value::String("HTTP_502".into())),
                                    ),
                                    url: DEEPSEEK_COMPLETION_URL.to_string(),
                                    headers: req_headers,
                                    transformed_body: request_payload,
                                    response_format: Some(Format::OpenAi),
                                    renamed_tool_names: None,
                                });
                            }
                        }
                    }
                    _ => {
                        if !persist_session {
                            delete_deepseek_session(client, access_token, session_id).await;
                        }
                        return Ok(ExecuteResponse {
                            response: build_upstream_error_json(
                                502,
                                "DeepSeek tool-call repair request failed.",
                                "upstream_error",
                                Some(Value::String("HTTP_502".into())),
                            ),
                            url: DEEPSEEK_COMPLETION_URL.to_string(),
                            headers: req_headers,
                            transformed_body: request_payload,
                            response_format: Some(Format::OpenAi),
                            renamed_tool_names: None,
                        });
                    }
                }
            }
        }

        if persist_session {
            if last_mid.is_some() {
                ds_session_cache_set(&user_token, session_id, last_mid);
            }
        } else {
            delete_deepseek_session(client, access_token, session_id).await;
        }
        return Ok(build_deepseek_tool_aware_result(
            req.stream,
            client_model,
            &parsed_content,
            &reasoning,
            parsed_calls,
            req_headers,
            request_payload,
        ));
    }

    if req.stream {
        let cleanup = if persist_session {
            None
        } else {
            Some((client.clone(), access_token.clone(), session_id.clone()))
        };
        let persist_update = if persist_session {
            Some((user_token.clone(), session_id.clone()))
        } else {
            None
        };
        let response =
            spawn_deepseek_sse_transform(resp, client_model.to_string(), cleanup, persist_update);
        return Ok(ExecuteResponse {
            response,
            url: DEEPSEEK_COMPLETION_URL.to_string(),
            headers: req_headers,
            transformed_body: request_payload,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let (content, reasoning, last_mid) =
        match collect_deepseek_sse_content(resp, client_model).await {
            Ok(v) => v,
            Err(msg) => {
                if !persist_session {
                    delete_deepseek_session(client, access_token, session_id).await;
                }
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        502,
                        &format!("DeepSeek error: {msg}"),
                        "upstream_error",
                        Some(Value::String("HTTP_502".into())),
                    ),
                    url: DEEPSEEK_COMPLETION_URL.to_string(),
                    headers: req_headers,
                    transformed_body: request_payload,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        };

    if persist_session {
        if last_mid.is_some() {
            ds_session_cache_set(&user_token, session_id, last_mid);
        }
    } else {
        delete_deepseek_session(client, access_token, session_id).await;
    }

    let mut message = Map::new();
    message.insert("role".into(), Value::String("assistant".into()));
    message.insert("content".into(), Value::String(content));
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), Value::String(reasoning));
    }
    let resp_model = if req.model.is_empty() {
        model_type
    } else {
        req.model
    };
    let openai_resp = json!({
        "id": format!("chatcmpl-{}", now_epoch_ms()),
        "object": "chat.completion",
        "created": now_epoch_secs(),
        "model": resp_model,
        "choices": [{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": "stop",
            "logprobs": null,
        }],
        "usage": { "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 },
    });

    Ok(ExecuteResponse {
        response: build_synthetic_json_response(200, &openai_resp),
        url: DEEPSEEK_COMPLETION_URL.to_string(),
        headers: req_headers,
        transformed_body: request_payload,
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Section 2: Perplexity Web (`perplexity-web.js`)
// ─────────────────────────────────────────────────────────────────────────────

const PPLX_DEFAULT_ENDPOINT: &str = "https://www.perplexity.ai/rest/sse/perplexity_ask";
const PPLX_API_VERSION: &str = "2.18";
const PPLX_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36";
const PPLX_SESSION_MAX_AGE_MS: i64 = 3_600_000;
const PPLX_SESSION_MAX_ENTRIES: usize = 200;

#[derive(Debug, Clone)]
struct PplxSessionEntry {
    backend_uuid: String,
    ts_ms: i64,
}

static PPLX_SESSION_CACHE: LazyLock<Mutex<HashMap<String, PplxSessionEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PplxTurn {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone)]
pub struct PplxParsedMessages {
    pub system_msg: String,
    pub history: Vec<PplxTurn>,
    pub current_msg: String,
}

/// FNV-1a hash matching `sessionKey(history)` in `perplexity-web.js` (including JS IEEE-754 multiply).
pub fn perplexity_session_key(history: &[PplxTurn]) -> String {
    let joined = history
        .iter()
        .map(|h| format!("{}:{}", h.role, h.content))
        .collect::<Vec<_>>()
        .join("\n");
    let mut hash: u32 = 0x811c_9dc5;
    for unit in joined.encode_utf16() {
        let signed = (hash ^ u32::from(unit)) as i32;
        let prod = (signed as f64) * 16_777_619.0;
        hash = (prod as i64) as u32;
    }
    format!("{hash:08x}")
}

fn pplx_session_lookup(history: &[PplxTurn]) -> Option<String> {
    if history.is_empty() {
        return None;
    }
    let key = perplexity_session_key(history);
    let now = now_epoch_ms();
    let mut guard = PPLX_SESSION_CACHE.lock().ok()?;
    let expired = guard
        .get(&key)
        .is_some_and(|e| now.saturating_sub(e.ts_ms) > PPLX_SESSION_MAX_AGE_MS);
    if expired {
        guard.remove(&key);
        return None;
    }
    guard.get(&key).map(|e| e.backend_uuid.clone())
}

fn pplx_session_store(
    history: &[PplxTurn],
    current_msg: &str,
    response_text: &str,
    backend_uuid: Option<&str>,
) {
    let Some(uuid) = backend_uuid.filter(|s| !s.is_empty()) else {
        return;
    };
    let mut full = history.to_vec();
    full.push(PplxTurn {
        role: "user".to_string(),
        content: current_msg.to_string(),
    });
    full.push(PplxTurn {
        role: "assistant".to_string(),
        content: response_text.to_string(),
    });
    let key = perplexity_session_key(&full);
    if let Ok(mut guard) = PPLX_SESSION_CACHE.lock() {
        guard.insert(
            key,
            PplxSessionEntry {
                backend_uuid: uuid.to_string(),
                ts_ms: now_epoch_ms(),
            },
        );
        if guard.len() > PPLX_SESSION_MAX_ENTRIES {
            let oldest = guard
                .iter()
                .min_by_key(|(_, v)| v.ts_ms)
                .map(|(k, _)| k.clone());
            if let Some(old_k) = oldest {
                guard.remove(&old_k);
            }
        }
    }
}

pub fn clean_perplexity_response(text: &str, strip: bool) -> String {
    static XML_DECL_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"<\?xml[^?]*\?>").ok());
    static CITATION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\[\d+\]").ok());
    static GROK_TAG_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?s)<grok:[^>]*>.*?</grok:[^>]*>").ok());
    static GROK_SELF_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"<grok:[^>]*/>").ok());
    static RESP_TAG_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)</?response\b[^>]*>").ok());
    static MULTI_SPACE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r" {2,}").ok());
    static MULTI_NL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\n{3,}").ok());

    let mut t = text.to_string();
    for re in [
        XML_DECL_RE.as_ref(),
        CITATION_RE.as_ref(),
        GROK_TAG_RE.as_ref(),
        GROK_SELF_RE.as_ref(),
        RESP_TAG_RE.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        t = re.replace_all(&t, "").into_owned();
    }
    if strip {
        if let Some(re) = MULTI_SPACE_RE.as_ref() {
            t = re.replace_all(&t, " ").into_owned();
        }
        if let Some(re) = MULTI_NL_RE.as_ref() {
            t = re.replace_all(&t, "\n\n").into_owned();
        }
        t = t.trim().to_string();
    }
    t
}

pub fn parse_perplexity_openai_messages(messages: &[Value]) -> PplxParsedMessages {
    let mut system_msg = String::new();
    let mut history: Vec<PplxTurn> = Vec::new();
    for msg in messages {
        let mut role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "developer" {
            role = "system";
        }
        let content = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                .map(|c| c.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join(" "),
            _ => String::new(),
        };
        if content.trim().is_empty() {
            continue;
        }
        if role == "system" {
            system_msg.push_str(&content);
            system_msg.push('\n');
        } else if role == "user" || role == "assistant" {
            history.push(PplxTurn {
                role: role.to_string(),
                content,
            });
        }
    }
    let current_msg = if history.last().is_some_and(|h| h.role == "user") {
        history.pop().map(|h| h.content).unwrap_or_default()
    } else {
        String::new()
    };
    PplxParsedMessages {
        system_msg,
        history,
        current_msg,
    }
}

fn format_pplx_tools_hint(tools: Option<&[Value]>) -> String {
    let Some(list) = tools.filter(|t| !t.is_empty()) else {
        return String::new();
    };
    let lines: Vec<String> = list
        .iter()
        .map(|t| {
            let fn_obj = t.get("function").unwrap_or(t);
            let name = fn_obj
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("unnamed");
            let first_line = fn_obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .lines()
                .next()
                .unwrap_or("");
            let desc = truncate_chars(first_line, 200);
            format!("- {name}: {desc}")
        })
        .collect();
    format!(
        "Available tools (reference only, cannot invoke):\n{}",
        lines.join("\n")
    )
}

pub fn build_perplexity_query(
    parsed: &PplxParsedMessages,
    follow_up_uuid: Option<&str>,
    tools: Option<&[Value]>,
) -> String {
    if follow_up_uuid.is_some() {
        return parsed.current_msg.clone();
    }
    let mut obj = Map::new();
    let mut instr: Vec<Value> = Vec::new();
    if !parsed.system_msg.trim().is_empty() {
        instr.push(Value::String(parsed.system_msg.trim().to_string()));
    }
    let hint = format_pplx_tools_hint(tools);
    if !hint.is_empty() {
        instr.push(Value::String(hint));
    }
    instr.push(Value::String(
        "You have built-in web search. Answer questions directly using search results.".to_string(),
    ));
    obj.insert("instructions".into(), Value::Array(instr));
    if !parsed.history.is_empty() {
        let hist: Vec<Value> = parsed
            .history
            .iter()
            .map(|h| json!({ "role": h.role, "content": h.content }))
            .collect();
        obj.insert("history".into(), Value::Array(hist));
    }
    if !parsed.current_msg.is_empty() {
        obj.insert("query".into(), Value::String(parsed.current_msg.clone()));
    } else if parsed.history.is_empty() {
        obj.insert("query".into(), Value::String(String::new()));
    }
    let raw = Value::Object(obj).to_string();
    tail_chars(&raw, 96_000)
}

pub fn build_perplexity_request_body(
    query: &str,
    mode: &str,
    model_pref: &str,
    follow_up_uuid: Option<&str>,
) -> Value {
    json!({
        "query_str": query,
        "params": {
            "query_str": query,
            "search_focus": "internet",
            "mode": mode,
            "model_preference": model_pref,
            "sources": ["web"],
            "attachments": [],
            "frontend_uuid": Uuid::new_v4().to_string(),
            "frontend_context_uuid": Uuid::new_v4().to_string(),
            "version": PPLX_API_VERSION,
            "language": "en-US",
            "timezone": "UTC",
            "search_recency_filter": null,
            "is_incognito": true,
            "use_schematized_api": true,
            "last_backend_uuid": follow_up_uuid,
        }
    })
}

fn resolve_pplx_model(model: &str, thinking: bool) -> (&'static str, String) {
    if thinking {
        let thinking_pref = match model {
            "pplx-gpt" => Some("gpt54_thinking"),
            "pplx-sonnet" => Some("claude46sonnetthinking"),
            "pplx-opus" => Some("claude46opusthinking"),
            _ => None,
        };
        if let Some(pref) = thinking_pref {
            return ("copilot", pref.to_string());
        }
    }
    match model {
        "pplx-auto" => ("concise", "pplx_pro".to_string()),
        "pplx-sonar" => ("copilot", "experimental".to_string()),
        "pplx-gpt" => ("copilot", "gpt54".to_string()),
        "pplx-gemini" => ("copilot", "gemini31pro_high".to_string()),
        "pplx-sonnet" => ("copilot", "claude46sonnet".to_string()),
        "pplx-opus" => ("copilot", "claude46opus".to_string()),
        "pplx-nemotron" => ("copilot", "nv_nemotron_3_super".to_string()),
        other => ("copilot", other.to_string()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerplexityChunk {
    Thinking(String),
    Delta(String),
    Error(String),
    Done,
}

/// Stateful Perplexity SSE JSON event extractor (`extractContent` in `perplexity-web.js`).
#[derive(Debug, Default)]
pub struct PerplexitySseParser {
    pub full_answer: String,
    pub backend_uuid: Option<String>,
    pub web_results: Vec<Value>,
    seen_len: usize,
    seen_thinking: HashSet<String>,
}

impl PerplexitySseParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Process one parsed JSON event from Perplexity's SSE stream.
    pub fn process_event(&mut self, event: &Value) -> Vec<PerplexityChunk> {
        let mut out = Vec::new();
        let err_code = event.get("error_code").filter(|v| !v.is_null());
        let err_msg = event.get("error_message").and_then(Value::as_str);
        if err_code.is_some() || err_msg.is_some_and(|s| !s.is_empty()) {
            let msg = err_msg
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "Perplexity error: {}",
                        err_code.map(ToString::to_string).unwrap_or_default()
                    )
                });
            out.push(PerplexityChunk::Error(msg));
            out.push(PerplexityChunk::Done);
            return out;
        }

        if let Some(buuid) = event
            .get("backend_uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.backend_uuid = Some(buuid.to_string());
        }

        if let Some(wr) = event.get("web_results").and_then(Value::as_array) {
            if !wr.is_empty() {
                self.web_results = wr.clone();
            }
        }

        let blocks = event
            .get("blocks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        for block in blocks {
            let usage = block
                .get("intended_usage")
                .and_then(Value::as_str)
                .unwrap_or("");

            if let Some(wr) = block
                .pointer("/web_result_block/web_results")
                .and_then(Value::as_array)
            {
                if !wr.is_empty() {
                    self.web_results = wr.clone();
                }
            }

            if usage == "pro_search_steps" {
                if let Some(steps) = block.pointer("/plan_block/steps").and_then(Value::as_array) {
                    for step in steps {
                        let st = step.get("step_type").and_then(Value::as_str).unwrap_or("");
                        if st == "SEARCH_WEB" {
                            if let Some(queries) = step
                                .pointer("/search_web_content/queries")
                                .and_then(Value::as_array)
                            {
                                for q in queries {
                                    let qr = q.get("query").and_then(Value::as_str).unwrap_or("");
                                    if !qr.is_empty() && self.seen_thinking.insert(qr.to_string()) {
                                        out.push(PerplexityChunk::Thinking(format!(
                                            "Searching: {qr}"
                                        )));
                                    }
                                }
                            }
                        } else if st == "READ_RESULTS" {
                            if let Some(urls) = step
                                .pointer("/read_results_content/urls")
                                .and_then(Value::as_array)
                            {
                                for u in urls.iter().take(3).filter_map(Value::as_str) {
                                    if !u.is_empty() && self.seen_thinking.insert(u.to_string()) {
                                        out.push(PerplexityChunk::Thinking(format!(
                                            "Reading: {u}"
                                        )));
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if usage == "plan" {
                if let Some(goals) = block.pointer("/plan_block/goals").and_then(Value::as_array) {
                    for goal in goals {
                        let desc = goal
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !desc.is_empty() && self.seen_thinking.insert(desc.to_string()) {
                            out.push(PerplexityChunk::Thinking(desc.to_string()));
                        }
                    }
                }
            }

            if !usage.contains("markdown") {
                continue;
            }
            let Some(mb) = block.get("markdown_block") else {
                continue;
            };
            let Some(chunks) = mb.get("chunks").and_then(Value::as_array) else {
                continue;
            };
            if chunks.is_empty() {
                continue;
            }
            let joined: String = chunks.iter().filter_map(Value::as_str).collect();
            if mb.get("progress").and_then(Value::as_str) == Some("DONE") {
                self.full_answer = joined;
            } else {
                let cumulative = format!("{}{}", self.full_answer, joined);
                if cumulative.len() > self.seen_len {
                    if let Some(delta) = cumulative.get(self.seen_len..) {
                        let delta_str = delta.to_string();
                        self.seen_len = cumulative.len();
                        self.full_answer = cumulative;
                        out.push(PerplexityChunk::Delta(delta_str));
                    }
                }
            }
        }

        if blocks.is_empty() {
            if let Some(text) = event.get("text").and_then(Value::as_str) {
                let t = text.trim();
                if t.len() > self.seen_len {
                    if let Some(delta) = t.get(self.seen_len..) {
                        let delta_str = delta.to_string();
                        self.seen_len = t.len();
                        self.full_answer = t.to_string();
                        out.push(PerplexityChunk::Delta(delta_str));
                    }
                }
            }
        }

        if event.get("final").and_then(Value::as_bool) == Some(true)
            || event.get("status").and_then(Value::as_str) == Some("COMPLETED")
        {
            out.push(PerplexityChunk::Done);
        }

        out
    }
}

/// Incremental SSE event framer for Perplexity (`readPplxSseEvents`).
#[derive(Debug, Default)]
struct PplxSseFramer {
    line_buf: String,
    data_lines: Vec<String>,
    ended: bool,
}

impl PplxSseFramer {
    fn feed(&mut self, chunk: &str) -> Vec<Value> {
        let mut events = Vec::new();
        if self.ended {
            return events;
        }
        self.line_buf.push_str(chunk);
        while let Some(idx) = self.line_buf.find('\n') {
            let raw_line = self.line_buf.get(..idx).unwrap_or("").to_string();
            self.line_buf = self.line_buf.get(idx + 1..).unwrap_or("").to_string();
            let line = raw_line.strip_suffix('\r').unwrap_or(&raw_line);
            if line.is_empty() {
                if let Some(ev) = self.flush_event() {
                    events.push(ev);
                }
                if self.ended {
                    break;
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix("data:") {
                self.data_lines.push(rest.trim_start().to_string());
            }
            if line == "event: end_of_stream" {
                self.ended = true;
                break;
            }
        }
        events
    }

    fn finish(&mut self) -> Option<Value> {
        if self.ended {
            return None;
        }
        let rem = self.line_buf.trim().to_string();
        self.line_buf.clear();
        if let Some(rest) = rem.strip_prefix("data:") {
            self.data_lines.push(rest.trim_start().to_string());
        }
        self.flush_event()
    }

    fn flush_event(&mut self) -> Option<Value> {
        if self.data_lines.is_empty() {
            return None;
        }
        let payload = self.data_lines.join("\n");
        self.data_lines.clear();
        let trimmed = payload.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            self.ended = true;
            return None;
        }
        serde_json::from_str::<Value>(trimmed).ok()
    }
}

async fn execute_perplexity_web(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let endpoint = registry::transport("perplexity-web")
        .and_then(|t| t.base_url.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or(PPLX_DEFAULT_ENDPOINT)
        .to_string();

    let messages = req
        .body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                400,
                "Missing or empty messages array",
                "invalid_request",
                None,
            ),
            url: endpoint,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let thinking = req.body.get("thinking").and_then(Value::as_bool) == Some(true)
        || req
            .body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .is_some_and(|e| e != "none");
    let (pplx_mode, model_pref) = resolve_pplx_model(req.model, thinking);

    let parsed = parse_perplexity_openai_messages(&messages);
    let follow_up_uuid = pplx_session_lookup(&parsed.history);
    let tools = req
        .body
        .get("tools")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    let query = build_perplexity_query(&parsed, follow_up_uuid.as_deref(), tools);
    if query.trim().is_empty() {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                400,
                "Empty query after processing",
                "invalid_request",
                None,
            ),
            url: endpoint,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let pplx_body =
        build_perplexity_request_body(&query, pplx_mode, &model_pref, follow_up_uuid.as_deref());

    let mut headers = IndexMap::new();
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("Accept".into(), "text/event-stream".into());
    headers.insert("Origin".into(), "https://www.perplexity.ai".into());
    headers.insert("Referer".into(), "https://www.perplexity.ai/".into());
    headers.insert("User-Agent".into(), PPLX_USER_AGENT.into());
    headers.insert("X-App-ApiClient".into(), "default".into());
    headers.insert("X-App-ApiVersion".into(), PPLX_API_VERSION.into());

    if let Some(tok) = req.credentials.access_token_str() {
        headers.insert("Authorization".into(), format!("Bearer {tok}"));
    } else if let Some(key) = req.credentials.api_key_str() {
        let cookie_val =
            if key.contains("; ") || key.starts_with("__Secure-next-auth.session-token=") {
                key.to_string()
            } else {
                format!("__Secure-next-auth.session-token={key}")
            };
        headers.insert("Cookie".into(), cookie_val);
    }

    let client = clients
        .client_for(&endpoint, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;

    let response = match tokio::time::timeout(
        cfg.fetch_connect_timeout,
        client
            .post(&endpoint)
            .headers(build_header_map(&headers))
            .body(pplx_body.to_string())
            .send(),
    )
    .await
    {
        Ok(Ok(resp)) => resp,
        Ok(Err(err)) => {
            return Ok(ExecuteResponse {
                response: build_upstream_error_json(
                    502,
                    &format!("Perplexity connection failed: {err}"),
                    "upstream_error",
                    None,
                ),
                url: endpoint,
                headers,
                transformed_body: pplx_body,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
        Err(_) => {
            return Ok(ExecuteResponse {
                response: build_upstream_error_json(
                    504,
                    "Perplexity connection timed out",
                    "upstream_error",
                    None,
                ),
                url: endpoint,
                headers,
                transformed_body: pplx_body,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
    };

    if !response.status().is_success() {
        let status = response.status().as_u16();
        let err_msg = if status == 401 || status == 403 {
            "Perplexity auth failed — session cookie may be expired. Re-paste your __Secure-next-auth.session-token.".to_string()
        } else if status == 429 {
            "Perplexity rate limited. Wait a moment and retry.".to_string()
        } else {
            format!("Perplexity returned HTTP {status}")
        };
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                status,
                &err_msg,
                "upstream_error",
                Some(Value::String(format!("HTTP_{status}"))),
            ),
            url: endpoint,
            headers,
            transformed_body: pplx_body,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let uuid_str = Uuid::new_v4().to_string();
    let cid = format!("chatcmpl-pplx-{}", truncate_chars(&uuid_str, 12));
    let created = now_epoch_secs();
    let model = req.model.to_string();

    if req.stream {
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(64);
        let history = parsed.history;
        let current_msg = parsed.current_msg;
        tokio::spawn(async move {
            let make_chunk = |delta: Value, finish: Option<&str>| -> Bytes {
                Bytes::from(sse_chunk_line(&json!({
                    "id": cid,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "system_fingerprint": null,
                    "choices": [{
                        "index": 0,
                        "delta": delta,
                        "finish_reason": finish,
                        "logprobs": null,
                    }]
                })))
            };

            let _ = tx
                .send(Ok(make_chunk(json!({ "role": "assistant" }), None)))
                .await;

            let mut framer = PplxSseFramer::default();
            let mut parser = PerplexitySseParser::new();
            let mut stream = response.bytes_stream();
            let mut stopped = false;

            while let Some(item) = stream.next().await {
                match item {
                    Ok(bytes) => {
                        let text = String::from_utf8_lossy(&bytes);
                        for ev in framer.feed(&text) {
                            for chunk in parser.process_event(&ev) {
                                match chunk {
                                    PerplexityChunk::Error(msg) => {
                                        let _ = tx
                                            .send(Ok(make_chunk(
                                                json!({ "content": format!("[Error: {msg}]") }),
                                                None,
                                            )))
                                            .await;
                                        stopped = true;
                                        break;
                                    }
                                    PerplexityChunk::Thinking(t) => {
                                        if tx
                                            .send(Ok(make_chunk(
                                                json!({ "reasoning_content": format!("{t}\n") }),
                                                None,
                                            )))
                                            .await
                                            .is_err()
                                        {
                                            stopped = true;
                                            break;
                                        }
                                    }
                                    PerplexityChunk::Delta(dt) => {
                                        let cleaned = clean_perplexity_response(&dt, false);
                                        if !cleaned.is_empty()
                                            && tx
                                                .send(Ok(make_chunk(
                                                    json!({ "content": cleaned }),
                                                    None,
                                                )))
                                                .await
                                                .is_err()
                                        {
                                            stopped = true;
                                            break;
                                        }
                                    }
                                    PerplexityChunk::Done => {
                                        stopped = true;
                                        break;
                                    }
                                }
                            }
                            if stopped {
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        let _ = tx
                            .send(Ok(make_chunk(
                                json!({ "content": format!("[Stream error: {err}]") }),
                                Some("stop"),
                            )))
                            .await;
                        let _ = tx.send(Ok(Bytes::from_static(SSE_DONE.as_bytes()))).await;
                        return;
                    }
                }
                if stopped {
                    break;
                }
            }

            if !stopped {
                if let Some(tail) = framer.finish() {
                    for chunk in parser.process_event(&tail) {
                        if let PerplexityChunk::Delta(dt) = chunk {
                            let cleaned = clean_perplexity_response(&dt, false);
                            if !cleaned.is_empty() {
                                let _ = tx
                                    .send(Ok(make_chunk(json!({ "content": cleaned }), None)))
                                    .await;
                            }
                        }
                    }
                }
            }

            let _ = tx.send(Ok(make_chunk(json!({}), Some("stop")))).await;
            let _ = tx.send(Ok(Bytes::from_static(SSE_DONE.as_bytes()))).await;

            pplx_session_store(
                &history,
                &current_msg,
                &clean_perplexity_response(&parser.full_answer, true),
                parser.backend_uuid.as_deref(),
            );
        });

        return Ok(ExecuteResponse {
            response: build_sse_response_from_rx(rx),
            url: endpoint,
            headers,
            transformed_body: pplx_body,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Non-streaming collection
    let mut framer = PplxSseFramer::default();
    let mut parser = PerplexitySseParser::new();
    let mut thinking_parts: Vec<String> = Vec::new();
    let mut stream = response.bytes_stream();
    let mut done = false;

    while let Some(item) = stream.next().await {
        let bytes = item.map_err(|e| ExecutorError::Transport(e.to_string()))?;
        let text = String::from_utf8_lossy(&bytes);
        for ev in framer.feed(&text) {
            for chunk in parser.process_event(&ev) {
                match chunk {
                    PerplexityChunk::Error(msg) => {
                        return Ok(ExecuteResponse {
                            response: build_upstream_error_json(
                                502,
                                &msg,
                                "upstream_error",
                                Some(Value::String("PPLX_ERROR".into())),
                            ),
                            url: endpoint,
                            headers,
                            transformed_body: pplx_body,
                            response_format: Some(Format::OpenAi),
                            renamed_tool_names: None,
                        });
                    }
                    PerplexityChunk::Thinking(t) => thinking_parts.push(t),
                    PerplexityChunk::Done => {
                        done = true;
                        break;
                    }
                    PerplexityChunk::Delta(_) => {}
                }
            }
            if done {
                break;
            }
        }
        if done {
            break;
        }
    }
    if !done {
        if let Some(tail) = framer.finish() {
            for chunk in parser.process_event(&tail) {
                if let PerplexityChunk::Thinking(t) = chunk {
                    thinking_parts.push(t);
                }
            }
        }
    }

    let full_answer = clean_perplexity_response(&parser.full_answer, true);
    pplx_session_store(
        &parsed.history,
        &parsed.current_msg,
        &full_answer,
        parser.backend_uuid.as_deref(),
    );

    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".into()));
    msg.insert("content".into(), Value::String(full_answer.clone()));
    if !thinking_parts.is_empty() {
        msg.insert(
            "reasoning_content".into(),
            Value::String(thinking_parts.join("\n")),
        );
    }

    let prompt_tokens = parsed.current_msg.len().div_ceil(4) as u64;
    let completion_tokens = full_answer.len().div_ceil(4) as u64;
    let openai_resp = json!({
        "id": cid,
        "object": "chat.completion",
        "created": created,
        "model": model,
        "system_fingerprint": null,
        "choices": [{
            "index": 0,
            "message": Value::Object(msg),
            "finish_reason": "stop",
            "logprobs": null,
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
        }
    });

    Ok(ExecuteResponse {
        response: build_synthetic_json_response(200, &openai_resp),
        url: endpoint,
        headers,
        transformed_body: pplx_body,
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Section 3: UC Web (`uc-web.js`)
// ─────────────────────────────────────────────────────────────────────────────

const UC_ORIGIN: &str = "https://uncensored.com";
const UC_CLERK_FAPI: &str = "https://clerk.uncensored.com";
const UC_CLERK_JS_VERSION: &str = "5.127.1";
const UC_IMAGE_URL: &str = "https://internal.chatuncensored.ai/v2/image-gen";
const UC_VIDEO_URL: &str = "https://internal.chatuncensored.ai/image_to_video";
const UC_SIGNED_URL: &str = "https://internal-6.pubyar.com/generate-signed-url";
const UC_POLL_INTERVAL_MS: u64 = 5_000;
const UC_POLL_TIMEOUT_MS: u64 = 300_000;
const UC_IMAGE_MODE: &str = "dev";
const UC_MODERATION_MODE: &str = "SUPER_LIGHT";
const UC_COUNTRY: &str = "US";
const UC_DEFAULT_IMAGE_MODEL: &str = "seedream-v4.5";
const UC_DEFAULT_VIDEO_MODEL: &str = "default";

static UC_ROTATED_COOKIE_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

const UC_ASPECT_SIZES: &[(&str, &str, &str)] = &[
    ("1:1", "1024", "1024"),
    ("16:9", "1024", "576"),
    ("9:16", "576", "1024"),
    ("4:3", "1024", "768"),
    ("3:4", "768", "1024"),
    ("3:2", "1152", "768"),
    ("2:3", "768", "1152"),
    ("4:5", "896", "1120"),
    ("5:4", "1120", "896"),
    ("21:9", "1344", "576"),
];

struct UcImageModelSpec {
    upstream: Option<&'static str>,
    aspects: &'static [&'static str],
    resolutions: &'static [&'static str],
}

fn uc_image_model_spec(model: &str) -> Option<UcImageModelSpec> {
    const ALL_10: &[&str] = &[
        "1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3", "4:5", "5:4", "21:9",
    ];
    const NB_10: &[&str] = &[
        "1:1", "3:2", "2:3", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9",
    ];
    const GPT25: &[&str] = &[
        "1:1", "3:2", "2:3", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9", "2:1", "1:2",
        "3:1", "1:3", "9:21",
    ];
    const SEVEN: &[&str] = &["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3"];
    const FIVE: &[&str] = &["1:1", "16:9", "9:16", "4:3", "3:4"];
    const WAN26: &[&str] = &["1:1", "4:3", "3:4", "3:2", "2:3"];

    let spec = match model {
        "seedream-v4.5" => UcImageModelSpec {
            upstream: None,
            aspects: FIVE,
            resolutions: &[],
        },
        "seedream-v5" => UcImageModelSpec {
            upstream: None,
            aspects: SEVEN,
            resolutions: &[],
        },
        "seedream-v5-flash" => UcImageModelSpec {
            upstream: None,
            aspects: ALL_10,
            resolutions: &["1k", "1.5k", "2k"],
        },
        "nano-banana-pro-ultra" => UcImageModelSpec {
            upstream: None,
            aspects: NB_10,
            resolutions: &["4k", "8k"],
        },
        "nano-banana-pro" => UcImageModelSpec {
            upstream: None,
            aspects: NB_10,
            resolutions: &["1k", "2k", "4k"],
        },
        "nano-banana" => UcImageModelSpec {
            upstream: None,
            aspects: ALL_10,
            resolutions: &[],
        },
        "nano-banana-2" => UcImageModelSpec {
            upstream: None,
            aspects: NB_10,
            resolutions: &["1k", "2k", "4k"],
        },
        "gpt-image" => UcImageModelSpec {
            upstream: None,
            aspects: &["1:1", "2:3", "3:2"],
            resolutions: &[],
        },
        "gpt-image-2" => UcImageModelSpec {
            upstream: None,
            aspects: NB_10,
            resolutions: &[],
        },
        "gpt-image-2.5-flare" | "gpt-image-2.5-sunburst" => UcImageModelSpec {
            upstream: None,
            aspects: GPT25,
            resolutions: &[],
        },
        "wan-2.6" => UcImageModelSpec {
            upstream: None,
            aspects: WAN26,
            resolutions: &[],
        },
        "wan-2.6-image" => UcImageModelSpec {
            upstream: Some("wan-2.6"),
            aspects: WAN26,
            resolutions: &[],
        },
        "wan-2.7-text-to-image" | "wan-2.7-text-to-image-pro" | "prefect-pony-xl" => {
            UcImageModelSpec {
                upstream: None,
                aspects: SEVEN,
                resolutions: &[],
            }
        }
        "1.0" | "1.1" | "1.2" | "2.0" | "flux-2-max" | "SDXL" | "realism" | "realism-2"
        | "z-image-turbo" => UcImageModelSpec {
            upstream: None,
            aspects: &[],
            resolutions: &[],
        },
        _ => return None,
    };
    Some(spec)
}

struct UcVideoModelSpec {
    aspects: &'static [&'static str],
    resolutions: &'static [&'static str],
    seconds: &'static [u64],
}

fn uc_video_model_spec(model: &str) -> Option<UcVideoModelSpec> {
    const AUTO4: &[&str] = &["auto", "16:9", "9:16", "1:1"];
    let spec = match model {
        "default" | "turbo" | "wan-2.2-uncensored-v2" | "wan-2.2-uncensored" => UcVideoModelSpec {
            aspects: AUTO4,
            resolutions: &["480p", "720p"],
            seconds: &[5, 8],
        },
        "wan-2.6" => UcVideoModelSpec {
            aspects: AUTO4,
            resolutions: &[],
            seconds: &[5, 8],
        },
        "sora-2" | "sora-2-pro" => UcVideoModelSpec {
            aspects: &[],
            resolutions: &[],
            seconds: &[4, 8, 12],
        },
        "wan-2.6-ultra"
        | "wan-2.7"
        | "wan-2.7-pro"
        | "wan-2.7-uncensored"
        | "wan-2.7-uncensored-v2"
        | "wan-3.0"
        | "wan-3.0-uncensored"
        | "wan-3.0-uncensored-pro"
        | "grok-imagine-video"
        | "bytedance-seedance-2.0"
        | "seedance-2.0-fast"
        | "seedance-2.0-uncensored"
        | "seedance-2.0-fast-uncensored"
        | "seedance-2.0-mini-uncensored"
        | "seedance-2.0-mini-turbo"
        | "seedance-v1.5-pro-uncensored"
        | "seedance-2.5-uncensored"
        | "seedance-2.5"
        | "vidu-q3-uncensored"
        | "av-gen-v2"
        | "cosmos-predict"
        | "minimax-h3"
        | "happyhorse-1.0"
        | "wan/v2.2-a14b" => UcVideoModelSpec {
            aspects: &[],
            resolutions: &[],
            seconds: &[],
        },
        _ => return None,
    };
    Some(spec)
}

fn uc_aspect_for(
    size: Option<&str>,
    allowed: &[&str],
) -> (&'static str, &'static str, &'static str) {
    let raw = size.unwrap_or("").trim();
    let has_allowed = !allowed.is_empty();
    let lookup = |cand: &str| -> Option<(&'static str, &'static str, &'static str)> {
        if has_allowed && !allowed.contains(&cand) {
            return None;
        }
        UC_ASPECT_SIZES.iter().copied().find(|(a, _, _)| *a == cand)
    };

    if let Some(found) = lookup(raw) {
        return found;
    }
    if let Some((ws, hs)) = raw.split_once('x') {
        if let (Ok(w), Ok(h)) = (ws.parse::<f64>(), hs.parse::<f64>()) {
            if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
                let target_ratio = w / h;
                let mut best: Option<(&'static str, &'static str, &'static str)> = None;
                let mut best_delta = f64::INFINITY;
                for &(aspect, iw, ih) in UC_ASPECT_SIZES {
                    if has_allowed && !allowed.contains(&aspect) {
                        continue;
                    }
                    let fw = iw.parse::<f64>().unwrap_or(1024.0);
                    let fh = ih.parse::<f64>().unwrap_or(1024.0);
                    let delta = (fw / fh - target_ratio).abs();
                    if delta < best_delta {
                        best_delta = delta;
                        best = Some((aspect, iw, ih));
                    }
                }
                if let Some(found) = best {
                    return found;
                }
            }
        }
    }
    let fallback = allowed.first().copied().unwrap_or("1:1");
    UC_ASPECT_SIZES
        .iter()
        .copied()
        .find(|(a, _, _)| *a == fallback)
        .unwrap_or(("1:1", "1024", "1024"))
}

pub fn build_uc_image_payload(
    model: &str,
    prompt: &str,
    size: Option<&str>,
    resolution: Option<&str>,
) -> Result<Value, ExecutorError> {
    let image_model = if model.trim().is_empty() {
        UC_DEFAULT_IMAGE_MODEL
    } else {
        model.trim()
    };
    let spec = uc_image_model_spec(image_model).ok_or_else(|| ExecutorError::UpstreamStatus {
        status: 400,
        message: format!(
            "Unknown UC image model \"{image_model}\" — see the provider's model list"
        ),
    })?;
    let (aspect_ratio, width, height) = uc_aspect_for(size, spec.aspects);
    let mut obj = Map::new();
    obj.insert("prompt".into(), Value::String(prompt.to_string()));
    obj.insert("mode".into(), Value::String(UC_IMAGE_MODE.into()));
    obj.insert(
        "model_version".into(),
        Value::String(spec.upstream.unwrap_or(image_model).to_string()),
    );
    obj.insert("m_n_user".into(), Value::Bool(true));
    obj.insert(
        "moderationMode".into(),
        Value::String(UC_MODERATION_MODE.into()),
    );
    obj.insert("country".into(), Value::String(UC_COUNTRY.into()));
    obj.insert("vdiscount".into(), Value::Bool(false));
    obj.insert("aspect_ratio".into(), Value::String(aspect_ratio.into()));
    obj.insert("imageWidth".into(), Value::String(width.into()));
    obj.insert("imageHeight".into(), Value::String(height.into()));
    if !spec.resolutions.is_empty() {
        let want = resolution.unwrap_or("").to_ascii_lowercase();
        let chosen = if spec.resolutions.iter().any(|r| *r == want) {
            want
        } else {
            spec.resolutions
                .first()
                .copied()
                .unwrap_or("1k")
                .to_string()
        };
        obj.insert("resolution".into(), Value::String(chosen));
    }
    Ok(Value::Object(obj))
}

pub fn build_uc_video_payload(
    model: &str,
    prompt: &str,
    duration: Option<u64>,
    resolution: Option<&str>,
    media_blob_name: Option<&str>,
) -> Result<Value, ExecutorError> {
    let video_model = if model.trim().is_empty() {
        UC_DEFAULT_VIDEO_MODEL
    } else {
        model.trim()
    };
    let spec = uc_video_model_spec(video_model).ok_or_else(|| ExecutorError::UpstreamStatus {
        status: 400,
        message: format!(
            "Unknown UC video model \"{video_model}\" — see the provider's model list"
        ),
    })?;
    let seconds = duration
        .filter(|&d| d > 0)
        .unwrap_or_else(|| spec.seconds.first().copied().unwrap_or(5));
    let video_resolution = if !spec.resolutions.is_empty() {
        let want = resolution.unwrap_or("");
        if spec.resolutions.contains(&want) {
            want
        } else {
            spec.resolutions.first().copied().unwrap_or("480p")
        }
    } else {
        "480p"
    };
    let aspect = if spec.aspects.contains(&"auto") {
        "auto"
    } else {
        "9:16"
    };
    let num_frames = seconds.saturating_mul(16).saturating_add(1);
    Ok(json!({
        "prompt": prompt,
        "media_blob_name": media_blob_name,
        "num_frames": num_frames,
        "frames_per_second": 16,
        "num_inference_steps": 30,
        "guide_scale": 5,
        "shift": 5,
        "aspect_ratio": aspect,
        "pro_mode": video_model == "wan-3.0-uncensored-pro",
        "turbo": video_model == "turbo",
        "resolution": video_resolution,
        "sora_resolution": video_resolution,
        "end_frame_blob_name": null,
        "model": video_model,
        "seconds": seconds,
        "video_to_video_duration": seconds,
        "vdiscount": false,
    }))
}

async fn resolve_clerk_session_id(
    client: &Client,
    client_jwt: &str,
    cookie_header: &str,
) -> Result<(String, Option<String>), ExecutorError> {
    if let Some(sid) = decode_jwt_payload(client_jwt)
        .and_then(|v| v.get("sid").and_then(Value::as_str).map(str::to_string))
        .filter(|s| !s.is_empty())
    {
        return Ok((sid, None));
    }

    let url = format!("{UC_CLERK_FAPI}/v1/client?_clerk_js_version={UC_CLERK_JS_VERSION}");
    let mut headers = IndexMap::new();
    headers.insert("Cookie".into(), cookie_header.to_string());
    headers.insert("Origin".into(), UC_ORIGIN.into());
    headers.insert("Referer".into(), format!("{UC_ORIGIN}/"));
    headers.insert("Accept".into(), "application/json".into());

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        client.get(&url).headers(build_header_map(&headers)).send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("UC Clerk /v1/client timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("UC Clerk /v1/client failed: {e}")))?;

    if !res.status().is_success() {
        return Ok((String::new(), None));
    }
    let rotated = read_set_cookie(res.headers(), "__client");
    let body: Value = res.json().await.unwrap_or(Value::Null);
    let payload = body
        .get("response")
        .or_else(|| body.get("client"))
        .unwrap_or(&body);
    let sessions = payload
        .get("sessions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let active = sessions
        .iter()
        .find(|s| s.get("status").and_then(Value::as_str) == Some("active"))
        .or_else(|| sessions.first());
    let sid = active
        .and_then(|s| s.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok((sid, rotated))
}

async fn mint_uc_session(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Result<(String, String), ExecutorError> {
    let raw_cookie = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str())
        .unwrap_or("");
    let effective_cookie = if let Some(cid) = credentials.connection_id.as_deref() {
        UC_ROTATED_COOKIE_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(cid).cloned())
            .unwrap_or_else(|| raw_cookie.to_string())
    } else {
        raw_cookie.to_string()
    };

    let mut jar = parse_cookie_jar(&effective_cookie);
    let Some(client_jwt) = jar.get("__client").cloned().filter(|s| !s.is_empty()) else {
        return Err(ExecutorError::UpstreamStatus {
            status: 401,
            message: "UC credential missing the __client cookie — paste the full uncensored.com Cookie header from a logged-in session".to_string(),
        });
    };

    let client = clients
        .client_for(UC_CLERK_FAPI, Some(credentials))
        .map_err(ExecutorError::Proxy)?;
    let cookie_str = build_cookie_header(&jar);
    let (sid, rotated_from_client) =
        resolve_clerk_session_id(&client, &client_jwt, &cookie_str).await?;
    if sid.is_empty() {
        return Err(ExecutorError::UpstreamStatus {
            status: 401,
            message: "UC Clerk session not found — the __client cookie has no active session. Log in again via Login via Browser".to_string(),
        });
    }
    if let Some(ref rot) = rotated_from_client {
        jar.insert("__client".into(), rot.clone());
    }

    let token_url = format!(
        "{UC_CLERK_FAPI}/v1/client/sessions/{}/tokens?_clerk_js_version={UC_CLERK_JS_VERSION}",
        urlencoding_segment(&sid)
    );
    let mut headers = IndexMap::new();
    headers.insert(
        "Content-Type".into(),
        "application/x-www-form-urlencoded".into(),
    );
    headers.insert("Origin".into(), UC_ORIGIN.into());
    headers.insert("Referer".into(), format!("{UC_ORIGIN}/"));
    headers.insert("Cookie".into(), build_cookie_header(&jar));

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(&token_url)
            .headers(build_header_map(&headers))
            .body("")
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("UC Clerk token mint timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("UC Clerk token mint failed: {e}")))?;

    let status = res.status().as_u16();
    let rotated = read_set_cookie(res.headers(), "__client").or(rotated_from_client);
    if !res.status().is_success() {
        let detail = truncate_chars(&res.text().await.unwrap_or_default(), 200);
        return Err(ExecutorError::UpstreamStatus {
            status,
            message: format!("UC Clerk token mint failed (HTTP {status}) {detail}"),
        });
    }

    if let Some(rot) = rotated {
        if jar.get("__client").map(String::as_str) != Some(rot.as_str()) {
            jar.insert("__client".into(), rot);
            if let Some(cid) = credentials.connection_id.as_deref() {
                let updated = build_cookie_header(&jar);
                if let Ok(mut guard) = UC_ROTATED_COOKIE_CACHE.lock() {
                    guard.insert(cid.to_string(), updated);
                }
            }
        }
    }

    let body: Value = res.json().await.unwrap_or(Value::Null);
    let jwt = body
        .get("jwt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExecutorError::UpstreamStatus {
            status: 502,
            message: "UC Clerk token mint returned no jwt".to_string(),
        })?
        .to_string();
    let uid = decode_jwt_payload(&jwt)
        .and_then(|v| v.get("uid").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    Ok((jwt, uid))
}

fn urlencoding_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn poll_uc_result_url(
    client: &Client,
    url: &str,
    timeout_ms: u64,
) -> Result<(), ExecutorError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut headers = IndexMap::new();
    headers.insert("Referer".into(), format!("{UC_ORIGIN}/"));
    let hmap = build_header_map(&headers);

    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(UC_POLL_INTERVAL_MS)).await;
        let status = match tokio::time::timeout(
            Duration::from_secs(20),
            client.head(url).headers(hmap.clone()).send(),
        )
        .await
        {
            Ok(Ok(r)) => r.status().as_u16(),
            _ => 0,
        };
        if status == 200 {
            return Ok(());
        }
    }
    Err(ExecutorError::Timeout(
        "UC result did not become available in time".to_string(),
    ))
}

async fn download_uc_binary(client: &Client, url: &str) -> Result<(String, String), ExecutorError> {
    let mut headers = IndexMap::new();
    headers.insert("Referer".into(), format!("{UC_ORIGIN}/"));
    let res = tokio::time::timeout(
        Duration::from_secs(60),
        client.get(url).headers(build_header_map(&headers)).send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("UC result download timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("UC result download failed: {e}")))?;

    if !res.status().is_success() {
        return Err(ExecutorError::UpstreamStatus {
            status: res.status().as_u16(),
            message: format!("UC result download failed (HTTP {})", res.status().as_u16()),
        });
    }
    let mime = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_string();
    let bytes = res
        .bytes()
        .await
        .map_err(|e| ExecutorError::Transport(format!("UC result read failed: {e}")))?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok((b64, mime))
}

async fn resolve_uc_input_image_bytes(
    client: &Client,
    img_ref: &str,
) -> Result<Vec<u8>, ExecutorError> {
    if let Some(rest) = img_ref.strip_prefix("data:") {
        if let Some((_, b64)) = rest.split_once(";base64,") {
            return base64::engine::general_purpose::STANDARD
                .decode(b64.trim().as_bytes())
                .map_err(|e| ExecutorError::Config(format!("UC input image base64 error: {e}")));
        }
    }
    if img_ref.starts_with("http://") || img_ref.starts_with("https://") {
        let mut headers = IndexMap::new();
        headers.insert("Accept".into(), "image/*".into());
        headers.insert(
            "User-Agent".into(),
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/155.0.0.0 Safari/537.36".into(),
        );
        let res = tokio::time::timeout(
            Duration::from_secs(30),
            client
                .get(img_ref)
                .headers(build_header_map(&headers))
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("UC input image download timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("input image download failed: {e}")))?;
        if !res.status().is_success() {
            return Err(ExecutorError::UpstreamStatus {
                status: res.status().as_u16(),
                message: format!(
                    "input image download failed (HTTP {})",
                    res.status().as_u16()
                ),
            });
        }
        let bytes = res
            .bytes()
            .await
            .map_err(|e| ExecutorError::Transport(format!("input image read failed: {e}")))?;
        return Ok(bytes.to_vec());
    }
    base64::engine::general_purpose::STANDARD
        .decode(img_ref.trim().as_bytes())
        .map_err(|_| {
            ExecutorError::Config("UC image-to-video could not decode the input image".into())
        })
}

/// Optional parameters for UC Web image/video generation.
#[derive(Debug, Default, Clone, Copy)]
pub struct UcMediaOpts<'a> {
    pub size: Option<&'a str>,
    pub duration: Option<u64>,
    pub resolution: Option<&'a str>,
    pub input_image: Option<&'a str>,
}

/// Extended UC Web media execution supporting optional size, duration, resolution, and input image.
pub async fn execute_uc_web_media_with_opts(
    clients: &HttpClients,
    credentials: &Credentials,
    model: &str,
    prompt: &str,
    kind: &str,
    opts: UcMediaOpts<'_>,
) -> Result<Value, ExecutorError> {
    let UcMediaOpts {
        size,
        duration,
        resolution,
        input_image,
    } = opts;
    if kind != "image" && kind != "video" {
        return Err(ExecutorError::Config(
            "uc-web supports image and video generation only".to_string(),
        ));
    }
    if prompt.trim().is_empty() {
        return Err(ExecutorError::Config("prompt is required".to_string()));
    }

    let (jwt, uid) = mint_uc_session(clients, credentials).await?;
    let mut auth = IndexMap::new();
    auth.insert("Authorization".into(), format!("Bearer {jwt}"));
    auth.insert("Origin".into(), UC_ORIGIN.into());
    auth.insert("Referer".into(), format!("{UC_ORIGIN}/"));
    auth.insert("Content-Type".into(), "application/json".into());
    let auth_map = build_header_map(&auth);

    if kind == "image" {
        let payload = build_uc_image_payload(model, prompt, size, resolution)?;
        let client = clients
            .client_for(UC_IMAGE_URL, Some(credentials))
            .map_err(ExecutorError::Proxy)?;
        let res = tokio::time::timeout(
            Duration::from_secs(60),
            client
                .post(UC_IMAGE_URL)
                .headers(auth_map)
                .body(payload.to_string())
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("UC image request timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("UC image request failed: {e}")))?;
        if !res.status().is_success() {
            let st = res.status().as_u16();
            let detail = truncate_chars(&res.text().await.unwrap_or_default(), 200);
            return Err(ExecutorError::UpstreamStatus {
                status: st,
                message: format!("UC image request failed (HTTP {st}) {detail}"),
            });
        }
        let body: Value = res.json().await.unwrap_or(Value::Null);
        let result_url = body
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecutorError::Transport("UC image response carried no result url".into())
            })?;
        poll_uc_result_url(&client, result_url, UC_POLL_TIMEOUT_MS).await?;
        let (b64, mime) = download_uc_binary(&client, result_url).await?;
        return Ok(json!({
            "created": now_epoch_secs(),
            "data": [{ "b64_json": b64, "mime_type": mime }],
        }));
    }

    let client = clients
        .client_for(UC_VIDEO_URL, Some(credentials))
        .map_err(ExecutorError::Proxy)?;
    let blob_name = if let Some(img) = input_image.filter(|s| !s.trim().is_empty()) {
        if uid.is_empty() {
            return Err(ExecutorError::UpstreamStatus {
                status: 401,
                message: "Could not derive the account uid — re-paste the full Cookie header"
                    .to_string(),
            });
        }
        let img_bytes = resolve_uc_input_image_bytes(&client, img).await?;
        let signed_res = tokio::time::timeout(
            Duration::from_secs(30),
            client
                .post(UC_SIGNED_URL)
                .headers(auth_map.clone())
                .body(json!({ "content_type": "image/png", "user_identifier": uid }).to_string())
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("UC signed-url request timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("UC signed-url request failed: {e}")))?;
        if !signed_res.status().is_success() {
            let st = signed_res.status().as_u16();
            let detail = truncate_chars(&signed_res.text().await.unwrap_or_default(), 200);
            return Err(ExecutorError::UpstreamStatus {
                status: st,
                message: format!("UC signed-url request failed (HTTP {st}) {detail}"),
            });
        }
        let signed: Value = signed_res.json().await.unwrap_or(Value::Null);
        let signed_url = signed
            .get("signed_url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecutorError::Transport(
                    "UC signed-url response missing signed_url or blob_name".into(),
                )
            })?;
        let blob = signed
            .get("blob_name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ExecutorError::Transport(
                    "UC signed-url response missing signed_url or blob_name".into(),
                )
            })?
            .to_string();
        let put_res = tokio::time::timeout(
            Duration::from_secs(60),
            client
                .put(signed_url)
                .header(reqwest::header::CONTENT_TYPE, "image/png")
                .body(img_bytes)
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("UC input-image upload timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("UC input-image upload failed: {e}")))?;
        if !put_res.status().is_success() {
            let st = put_res.status().as_u16();
            return Err(ExecutorError::UpstreamStatus {
                status: st,
                message: format!("UC input-image upload failed (HTTP {st})"),
            });
        }
        Some(blob)
    } else {
        None
    };

    let video_body =
        build_uc_video_payload(model, prompt, duration, resolution, blob_name.as_deref())?;
    let gen_res = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(UC_VIDEO_URL)
            .headers(auth_map)
            .body(video_body.to_string())
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("UC video request timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("UC video request failed: {e}")))?;
    if !gen_res.status().is_success() {
        let st = gen_res.status().as_u16();
        let detail = truncate_chars(&gen_res.text().await.unwrap_or_default(), 200);
        return Err(ExecutorError::UpstreamStatus {
            status: st,
            message: format!("UC video request failed (HTTP {st}) {detail}"),
        });
    }
    let gen_json: Value = gen_res.json().await.unwrap_or(Value::Null);
    let result_url = gen_json
        .get("url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ExecutorError::Transport("UC video response carried no result url".into())
        })?;
    let timeout_ms = gen_json
        .get("timeout_seconds")
        .and_then(Value::as_f64)
        .filter(|&s| s.is_finite() && s > 0.0)
        .map(|s| (s * 1000.0) as u64)
        .unwrap_or(UC_POLL_TIMEOUT_MS);

    poll_uc_result_url(&client, result_url, timeout_ms).await?;
    let (b64, mime) = download_uc_binary(&client, result_url).await?;
    let effective_mime = if mime == "application/octet-stream" {
        "video/mp4".to_string()
    } else {
        mime
    };
    let data_url = format!("data:{effective_mime};base64,{b64}");
    let video_model = if model.trim().is_empty() {
        UC_DEFAULT_VIDEO_MODEL
    } else {
        model.trim()
    };
    Ok(json!({
        "id": format!("video-uc-web-{}", now_epoch_ms()),
        "object": "video.generation",
        "created": now_epoch_secs(),
        "model": video_model,
        "status": "completed",
        "video": { "url": data_url },
        "data": [{ "b64_json": b64, "mime_type": effective_mime }],
    }))
}

/// Reusable UC Web media generation entry point for Wave 4 media adapters.
pub async fn execute_uc_web_media(
    clients: &HttpClients,
    credentials: &Credentials,
    model: &str,
    prompt: &str,
    kind: &str,
) -> Result<Value, ExecutorError> {
    execute_uc_web_media_with_opts(
        clients,
        credentials,
        model,
        prompt,
        kind,
        UcMediaOpts::default(),
    )
    .await
}

async fn execute_uc_web(
    clients: &HttpClients,
    _cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    // Media-only prompt execution if caller invokes `execute_provider` with `prompt` (no `messages`).
    let has_messages = req.body.get("messages").and_then(Value::as_array).is_some();
    if !has_messages {
        if let Some(prompt) = req
            .body
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let kind = req
                .body
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_else(|| {
                    if uc_video_model_spec(req.model).is_some()
                        && uc_image_model_spec(req.model).is_none()
                    {
                        "video"
                    } else {
                        "image"
                    }
                });
            let size = req.body.get("size").and_then(Value::as_str);
            let duration = req
                .body
                .get("seconds")
                .or_else(|| req.body.get("duration"))
                .and_then(Value::as_u64);
            let resolution = req.body.get("resolution").and_then(Value::as_str);
            let input_image = req
                .body
                .get("image")
                .or_else(|| req.body.get("image_url"))
                .and_then(Value::as_str)
                .or_else(|| {
                    req.body
                        .get("images")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                });
            let result = execute_uc_web_media_with_opts(
                clients,
                req.credentials,
                req.model,
                prompt,
                kind,
                UcMediaOpts {
                    size,
                    duration,
                    resolution,
                    input_image,
                },
            )
            .await?;
            return Ok(ExecuteResponse {
                response: build_synthetic_json_response(200, &result),
                url: if kind == "video" {
                    UC_VIDEO_URL.to_string()
                } else {
                    UC_IMAGE_URL.to_string()
                },
                headers: IndexMap::new(),
                transformed_body: req.body.clone(),
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
    }

    // Reference `uc-web.js` `execute()` returns 400 on chat endpoints.
    Ok(ExecuteResponse {
        response: build_upstream_error_json(
            400,
            "uc-web is a media provider — use /v1/images/generations or /v1/videos/generations",
            "invalid_request",
            None,
        ),
        url: UC_IMAGE_URL.to_string(),
        headers: IndexMap::new(),
        transformed_body: json!({}),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Section 4: VeoAiFree Web (`veoaifree-web.js`)
// ─────────────────────────────────────────────────────────────────────────────

const VEO_BASE_URL: &str = "https://veoaifree.com";
const VEO_AJAX_URL: &str = "https://veoaifree.com/wp-admin/admin-ajax.php";
const VEO_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";
const VEO_POLL_INTERVAL_MS: u64 = 20_000;
const VEO_MAX_POLLS: usize = 30;
const VEO_FETCH_TIMEOUT_MS: u64 = 30_000;
const VEO_ARTIFACT_MAX_BYTES: usize = 100 * 1024 * 1024;
const VEO_ARTIFACT_MAX_REDIRECTS: usize = 3;
const VEO_ARTIFACT_READY_MAX_ATTEMPTS: usize = 12;
const VEO_ARTIFACT_READY_RETRY_MS: u64 = 5_000;

fn is_private_ip(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => {
            let [o1, o2, _, _] = v4.octets();
            o1 == 0
                || o1 == 10
                || o1 == 127
                || o1 >= 224
                || (o1 == 172 && (16..=31).contains(&o2))
                || (o1 == 192 && o2 == 168)
                || (o1 == 169 && o2 == 254)
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_private_ip(IpAddr::V4(mapped));
            }
            let [seg0, ..] = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xfe00) == 0xfc00 // fc00::/7
                || (seg0 & 0xffc0) == 0xfe80 // fe80::/10
        }
    }
}

async fn assert_public_artifact_host(host: &str) -> Result<(), ExecutorError> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(ip) = bare.parse::<IpAddr>() {
        if is_private_ip(ip) {
            return Err(ExecutorError::Config(
                "artifact host is a blocked address".to_string(),
            ));
        }
        return Ok(());
    }
    let resolved = tokio::net::lookup_host((bare, 443))
        .await
        .map_err(|_| ExecutorError::Transport("artifact host could not be resolved".to_string()))?;
    let mut count = 0usize;
    for sock in resolved {
        count += 1;
        if is_private_ip(sock.ip()) {
            return Err(ExecutorError::Config(
                "artifact host resolves to a blocked address".to_string(),
            ));
        }
    }
    if count == 0 {
        return Err(ExecutorError::Transport(
            "artifact host could not be resolved".to_string(),
        ));
    }
    Ok(())
}

pub fn map_veo_aspect_ratio(size: Option<&str>, prefix: &str) -> String {
    let val = size.unwrap_or("").to_ascii_lowercase();
    if val.contains("9:16") || val.contains("portrait") {
        format!("{prefix}_PORTRAIT")
    } else if val.contains("1:1") || val.contains("square") {
        format!("{prefix}_SQUARE")
    } else {
        format!("{prefix}_LANDSCAPE")
    }
}

pub fn build_veo_ajax_form_params(nonce: &str, extra: &[(&str, String)]) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair("action", "veo_video_generator");
    serializer.append_pair("nonce", nonce);
    for (k, v) in extra {
        serializer.append_pair(k, v);
    }
    serializer.finish()
}

pub fn extract_veo_csrf_nonce(html: &str) -> Option<String> {
    static NONCE_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#"nonce":"([a-f0-9]+)""#).ok());
    NONCE_RE
        .as_ref()?
        .captures(html)?
        .get(1)
        .map(|m| m.as_str().to_string())
}

struct VeoSession {
    cookie_jar: IndexMap<String, String>,
}

impl VeoSession {
    fn new() -> Self {
        Self {
            cookie_jar: IndexMap::new(),
        }
    }

    fn merge_set_cookies(&mut self, headers: &HeaderMap) {
        for val in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(raw) = val.to_str() else { continue };
            let pair = raw.split(';').next().unwrap_or("").trim();
            if let Some((name, value)) = pair.split_once('=') {
                let n = name.trim();
                if !n.is_empty() && !value.is_empty() {
                    self.cookie_jar.insert(n.to_string(), value.to_string());
                }
            }
        }
    }

    fn base_headers(&self) -> IndexMap<String, String> {
        let mut h = IndexMap::new();
        h.insert("User-Agent".into(), VEO_USER_AGENT.into());
        h.insert("Referer".into(), format!("{VEO_BASE_URL}/"));
        if !self.cookie_jar.is_empty() {
            h.insert("Cookie".into(), build_cookie_header(&self.cookie_jar));
        }
        h
    }

    async fn fetch_nonce(&mut self, client: &Client) -> Result<String, ExecutorError> {
        let headers = self.base_headers();
        let res = tokio::time::timeout(
            Duration::from_millis(VEO_FETCH_TIMEOUT_MS),
            client
                .get(VEO_BASE_URL)
                .headers(build_header_map(&headers))
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("veoaifree request timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("veoaifree fetch failed: {e}")))?;
        self.merge_set_cookies(res.headers());
        let html = res
            .text()
            .await
            .map_err(|e| ExecutorError::Transport(format!("veoaifree html read failed: {e}")))?;
        extract_veo_csrf_nonce(&html).ok_or_else(|| {
            ExecutorError::Transport(
                "failed to extract CSRF nonce from veoaifree.com (site layout changed or rate limited)".to_string(),
            )
        })
    }

    async fn post_ajax(
        &mut self,
        client: &Client,
        nonce: &str,
        params: &[(&str, String)],
    ) -> Result<String, ExecutorError> {
        let mut headers = self.base_headers();
        headers.insert(
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        );
        headers.insert("Origin".into(), VEO_BASE_URL.into());
        let body = build_veo_ajax_form_params(nonce, params);
        let res = tokio::time::timeout(
            Duration::from_millis(VEO_FETCH_TIMEOUT_MS),
            client
                .post(VEO_AJAX_URL)
                .headers(build_header_map(&headers))
                .body(body)
                .send(),
        )
        .await
        .map_err(|_| ExecutorError::Timeout("veoaifree AJAX request timed out".into()))?
        .map_err(|e| ExecutorError::Transport(format!("veoaifree AJAX failed: {e}")))?;
        self.merge_set_cookies(res.headers());
        res.text()
            .await
            .map_err(|e| ExecutorError::Transport(format!("veoaifree AJAX read failed: {e}")))
    }

    async fn download_artifact_once(
        &mut self,
        no_redirect_client: &Client,
        artifact_url: &str,
    ) -> Result<Result<Vec<u8>, ()>, ExecutorError> {
        let mut current = artifact_url.to_string();
        for _ in 0..=VEO_ARTIFACT_MAX_REDIRECTS {
            let parsed = Url::parse(&current)
                .map_err(|_| ExecutorError::Config("invalid artifact URL".into()))?;
            if parsed.scheme() != "https" {
                return Err(ExecutorError::Config(
                    "artifact URL must use HTTPS".to_string(),
                ));
            }
            let host = parsed
                .host_str()
                .ok_or_else(|| ExecutorError::Config("artifact URL missing host".into()))?;
            assert_public_artifact_host(host).await?;

            let headers = self.base_headers();
            let res = tokio::time::timeout(
                Duration::from_millis(VEO_FETCH_TIMEOUT_MS),
                no_redirect_client
                    .get(parsed.as_str())
                    .headers(build_header_map(&headers))
                    .send(),
            )
            .await
            .map_err(|_| ExecutorError::Timeout("veoaifree artifact download timed out".into()))?
            .map_err(|e| ExecutorError::Transport(format!("artifact download failed: {e}")))?;
            self.merge_set_cookies(res.headers());

            let status = res.status().as_u16();
            if (300..400).contains(&status) {
                let loc = res
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        ExecutorError::Transport(
                            "artifact redirect is missing a destination".into(),
                        )
                    })?;
                current = parsed
                    .join(loc)
                    .map_err(|_| ExecutorError::Config("invalid redirect location".into()))?
                    .to_string();
                continue;
            }
            if matches!(status, 202 | 404 | 409 | 425) {
                return Ok(Err(()));
            }
            if !res.status().is_success() {
                return Err(ExecutorError::UpstreamStatus {
                    status,
                    message: format!("artifact download failed (HTTP {status})"),
                });
            }
            let ct = res
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.split(';').next())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if ct != "video/mp4" && ct != "application/octet-stream" {
                return Err(ExecutorError::Transport(format!(
                    "artifact returned unsupported content type ({ct})"
                )));
            }
            let bytes = res
                .bytes()
                .await
                .map_err(|e| ExecutorError::Transport(format!("artifact read failed: {e}")))?;
            if bytes.len() > VEO_ARTIFACT_MAX_BYTES {
                return Err(ExecutorError::Transport(
                    "artifact exceeds 100MB limit".to_string(),
                ));
            }
            if bytes.len() < 12 || bytes.get(4..8) != Some(b"ftyp") {
                return Err(ExecutorError::Transport(
                    "artifact is not a valid MP4 file".to_string(),
                ));
            }
            return Ok(Ok(bytes.to_vec()));
        }
        Err(ExecutorError::Transport(
            "artifact exceeded the redirect limit".to_string(),
        ))
    }

    async fn download_artifact_with_retry(
        &mut self,
        no_redirect_client: &Client,
        artifact_url: &str,
    ) -> Result<Vec<u8>, ExecutorError> {
        for _ in 0..VEO_ARTIFACT_READY_MAX_ATTEMPTS {
            match self
                .download_artifact_once(no_redirect_client, artifact_url)
                .await?
            {
                Ok(bytes) => return Ok(bytes),
                Err(()) => {
                    tokio::time::sleep(Duration::from_millis(VEO_ARTIFACT_READY_RETRY_MS)).await;
                }
            }
        }
        Err(ExecutorError::Timeout(
            "artifact did not become available in time".to_string(),
        ))
    }
}

pub async fn execute_veoaifree_web_media_with_size(
    clients: &HttpClients,
    credentials: &Credentials,
    model: &str,
    prompt: &str,
    kind: &str,
    size: Option<&str>,
) -> Result<Value, ExecutorError> {
    if kind != "video" && kind != "image" {
        return Err(ExecutorError::Config(
            "veoaifree-web supports image and video generation only".to_string(),
        ));
    }
    if prompt.trim().is_empty() {
        return Err(ExecutorError::Config("prompt is required".to_string()));
    }

    let client = clients
        .client_for(VEO_BASE_URL, Some(credentials))
        .map_err(ExecutorError::Proxy)?;
    let no_redirect_client = clients
        .no_redirect_client_for(VEO_BASE_URL, Some(credentials))
        .map_err(ExecutorError::Proxy)?;

    let mut session = VeoSession::new();
    let nonce = session.fetch_nonce(&client).await?;

    if kind == "image" {
        let result = session
            .post_ajax(
                &client,
                &nonce,
                &[
                    ("promptIMG", prompt.to_string()),
                    ("totalVariationsIMG", "1".to_string()),
                    (
                        "aspectRatioIMG",
                        map_veo_aspect_ratio(size, "IMAGE_ASPECT_RATIO"),
                    ),
                    ("actionType", "banan-image-generator".to_string()),
                ],
            )
            .await?;
        let trimmed = result.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.to_ascii_lowercase().contains("error") {
            return Err(ExecutorError::Transport(format!(
                "veoaifree image generation failed: {}",
                truncate_chars(trimmed, 120)
            )));
        }
        let items: Vec<Value> = trimmed
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|part| {
                let lower = part.to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    json!({ "url": part })
                } else {
                    json!({ "b64_json": part, "mime_type": "image/png" })
                }
            })
            .collect();
        return Ok(json!({
            "created": now_epoch_secs(),
            "data": items,
        }));
    }

    let gen_result = session
        .post_ajax(
            &client,
            &nonce,
            &[
                ("prompt", prompt.to_string()),
                ("totalVariations", "1".to_string()),
                (
                    "aspectRatio",
                    map_veo_aspect_ratio(size, "VIDEO_ASPECT_RATIO"),
                ),
                ("actionType", "full-video-generate".to_string()),
            ],
        )
        .await?;
    let scene_data = gen_result.trim().to_string();
    if scene_data.is_empty()
        || scene_data == "0"
        || scene_data.to_ascii_lowercase().contains("error")
    {
        return Err(ExecutorError::Transport(format!(
            "veoaifree video submit failed: {}",
            truncate_chars(&scene_data, 120)
        )));
    }

    for _poll in 0..VEO_MAX_POLLS {
        tokio::time::sleep(Duration::from_millis(VEO_POLL_INTERVAL_MS)).await;
        let poll_res = session
            .post_ajax(
                &client,
                &nonce,
                &[
                    ("sceneData", scene_data.clone()),
                    ("actionType", "final-video-results".to_string()),
                ],
            )
            .await?;
        let trimmed = poll_res.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.to_ascii_lowercase().contains("error") {
            continue;
        }
        let found_url = trimmed.split([',', '\n']).map(str::trim).find(|part| {
            let lower = part.to_ascii_lowercase();
            lower.starts_with("http://") || lower.starts_with("https://")
        });
        let Some(url) = found_url else {
            continue;
        };
        let bytes = session
            .download_artifact_with_retry(&no_redirect_client, url)
            .await?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let data_url = format!("data:video/mp4;base64,{b64}");
        let video_model = if model.trim().is_empty() {
            "veo"
        } else {
            model.trim()
        };
        return Ok(json!({
            "id": format!("video-veoaifree-web-{}", now_epoch_ms()),
            "object": "video.generation",
            "created": now_epoch_secs(),
            "model": video_model,
            "status": "completed",
            "video": { "url": data_url },
            "data": [{ "b64_json": b64, "mime_type": "video/mp4" }],
        }));
    }

    Err(ExecutorError::Timeout(
        "veoaifree video generation timed out after 10 minutes".to_string(),
    ))
}

/// Reusable VeoAiFree Web media generation entry point for Wave 4 media adapters.
pub async fn execute_veoaifree_web_media(
    clients: &HttpClients,
    credentials: &Credentials,
    model: &str,
    prompt: &str,
    kind: &str,
) -> Result<Value, ExecutorError> {
    execute_veoaifree_web_media_with_size(clients, credentials, model, prompt, kind, None).await
}

async fn execute_veoaifree_web(
    clients: &HttpClients,
    _cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let has_messages = req.body.get("messages").and_then(Value::as_array).is_some();
    if !has_messages {
        if let Some(prompt) = req
            .body
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let kind = req
                .body
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or_else(|| {
                    if req.model.eq_ignore_ascii_case("nano-banana") {
                        "image"
                    } else {
                        "video"
                    }
                });
            let size = req.body.get("size").and_then(Value::as_str);
            let result = execute_veoaifree_web_media_with_size(
                clients,
                req.credentials,
                req.model,
                prompt,
                kind,
                size,
            )
            .await?;
            return Ok(ExecuteResponse {
                response: build_synthetic_json_response(200, &result),
                url: VEO_AJAX_URL.to_string(),
                headers: IndexMap::new(),
                transformed_body: req.body.clone(),
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
    }

    // Reference `veoaifree-web.js` `execute()` returns 400 on chat endpoints.
    Ok(ExecuteResponse {
        response: build_upstream_error_json(
            400,
            "veoaifree-web is a media provider — use /v1/images/generations or /v1/videos/generations",
            "invalid_request",
            None,
        ),
        url: VEO_AJAX_URL.to_string(),
        headers: IndexMap::new(),
        transformed_body: json!({}),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Section 5: ChatGPT Web Pure-HTTP Subset
// (`sentinel.js`, `deltaV1.js`, `imageSniff.js`, `attachments.js`,
//  `chatHttp.js`, `imageGenHttp.js`, `chatgptWebTools.js`, `chatgpt-web.js`)
// ─────────────────────────────────────────────────────────────────────────────

const CHATGPT_WEB_URL: &str = "https://chatgpt.com";
const CHATGPT_DEFAULT_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";

// ── Sentinel FNV-1a PoW (`sentinel.js`) ──────────────────────────────────────

const SENTINEL_PREPARE_PREFIX: &str = "gAAAAAC";
const SENTINEL_PROOF_PREFIX: &str = "gAAAAAB";
const SENTINEL_PROOF_SUFFIX: &str = "~S";
const SENTINEL_MAX_POW_ITERATIONS: u64 = 500_000;

pub const SENTINEL_HEADER_PREPARE: &str = "OpenAI-Sentinel-Chat-Requirements-Prepare-Token";
pub const SENTINEL_HEADER_REQUIREMENTS: &str = "OpenAI-Sentinel-Chat-Requirements-Token";
pub const SENTINEL_HEADER_PROOF: &str = "OpenAI-Sentinel-Proof-Token";
pub const SENTINEL_HEADER_TURNSTILE: &str = "OpenAI-Sentinel-Turnstile-Token";

const SENTINEL_SCRIPT_CANDIDATES: &[&str] = &[
    "https://chatgpt.com/cdn/assets/685809.dec86dcdc1.js",
    "https://chatgpt.com/cdn/assets/399565.a1117ca8b4.js",
];
const SENTINEL_DOCUMENT_KEYS: &[&str] = &[
    "cookie",
    "domain",
    "readyState",
    "title",
    "URL",
    "charset",
    "location",
];
const SENTINEL_WINDOW_KEYS: &[&str] = &[
    "caches",
    "crypto",
    "fetch",
    "indexedDB",
    "localStorage",
    "origin",
];
const SENTINEL_NAV_PROTOTYPE: &[&str] = &["userAgent", "language", "hardwareConcurrency"];

/// Sentinel's 32-bit FNV-1a hash with three Murmur3-style avalanche rounds (`sentinelHash`).
pub fn sentinel_hash(input: &str) -> String {
    let mut h: u32 = 0x811c_9dc5;
    for unit in input.encode_utf16() {
        h ^= u32::from(unit);
        h = h.wrapping_mul(0x0100_0193);
    }
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    format!("{h:08x}")
}

fn build_sentinel_fingerprint(user_agent: &str) -> Vec<Value> {
    let mut rng = rand::rng();
    let pick = |list: &[&str], rng: &mut rand::rngs::ThreadRng| -> String {
        let idx = rng.random_range(0..list.len());
        list.get(idx).copied().unwrap_or("").to_string()
    };
    let nav_key = pick(SENTINEL_NAV_PROTOTYPE, &mut rng);
    let script = pick(SENTINEL_SCRIPT_CANDIDATES, &mut rng);
    let doc_key = pick(SENTINEL_DOCUMENT_KEYS, &mut rng);
    let win_key = pick(SENTINEL_WINDOW_KEYS, &mut rng);
    let date_str = Utc::now()
        .format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)")
        .to_string();

    vec![
        json!(1280 + 800),
        Value::String(date_str),
        Value::Null,
        json!(0),
        Value::String(user_agent.to_string()),
        Value::String(script),
        Value::Null,
        Value::String("en-US".into()),
        Value::String("en-US,en".into()),
        json!(0),
        Value::String(format!("{nav_key}\u{2212}{user_agent}")),
        Value::String(doc_key),
        Value::String(win_key),
        json!(0),
        Value::String(Uuid::new_v4().to_string()),
        Value::String(String::new()),
        json!(8),
        json!(0),
        json!(0),
        json!(0),
        json!(0),
        json!(0),
        json!(0),
        json!(0),
        json!(0),
    ]
}

fn encode_sentinel_fingerprint(slots: &[Value]) -> String {
    let serialized = Value::Array(slots.to_vec()).to_string();
    base64::engine::general_purpose::STANDARD.encode(serialized.as_bytes())
}

/// Build `OpenAI-Sentinel-Chat-Requirements-Prepare-Token` (`gAAAAAC<base64>`).
pub fn build_sentinel_prepare_token(user_agent: &str) -> String {
    let mut slots = build_sentinel_fingerprint(user_agent);
    if let Some(s) = slots.get_mut(3) {
        *s = json!(1);
    }
    if let Some(s) = slots.get_mut(9) {
        *s = json!(0);
    }
    format!(
        "{SENTINEL_PREPARE_PREFIX}{}",
        encode_sentinel_fingerprint(&slots)
    )
}

/// Solve a ChatGPT Sentinel FNV-1a proof-of-work challenge (`solveProofOfWork` in `sentinel.js`).
/// Returns `gAAAAAB<base64>~S`.
pub fn solve_sentinel_pow(
    seed: &str,
    difficulty: &str,
    user_agent: &str,
) -> Result<String, ExecutorError> {
    if seed.is_empty() || difficulty.is_empty() {
        return Err(ExecutorError::Config(
            "ChatGPT sentinel asked for proof of work without seed/difficulty".to_string(),
        ));
    }
    let started = Instant::now();
    let mut slots = build_sentinel_fingerprint(user_agent);
    let diff_len = difficulty.len().min(8);
    let diff_prefix = difficulty.get(..diff_len).unwrap_or(difficulty);

    for counter in 0..SENTINEL_MAX_POW_ITERATIONS {
        if let Some(s) = slots.get_mut(3) {
            *s = json!(counter);
        }
        if let Some(s) = slots.get_mut(9) {
            *s = json!(started.elapsed().as_millis() as u64);
        }
        let encoded = encode_sentinel_fingerprint(&slots);
        let digest = sentinel_hash(&format!("{seed}{encoded}"));
        if digest.get(..diff_len).unwrap_or(&digest) <= diff_prefix {
            return Ok(format!(
                "{SENTINEL_PROOF_PREFIX}{encoded}{SENTINEL_PROOF_SUFFIX}"
            ));
        }
    }
    Err(ExecutorError::Timeout(
        "ChatGPT sentinel proof of work exhausted its iteration budget".to_string(),
    ))
}

async fn post_chatgpt_sentinel_json(
    client: &Client,
    url: &str,
    headers: &IndexMap<String, String>,
) -> Result<Value, ExecutorError> {
    let mut full = headers.clone();
    full.insert("Content-Type".into(), "application/json".into());
    full.insert("Accept".into(), "application/json".into());
    let res = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(url)
            .headers(build_header_map(&full))
            .body("{}")
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout(format!("ChatGPT {url} timed out")))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT {url} failed: {e}")))?;

    let status = res.status().as_u16();
    let text = res.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let path = Url::parse(url)
            .map(|u| u.path().to_string())
            .unwrap_or_else(|_| url.to_string());
        return Err(ExecutorError::UpstreamStatus {
            status,
            message: format!(
                "ChatGPT {path} failed (HTTP {status}) {}",
                truncate_chars(&text, 200)
            ),
        });
    }
    serde_json::from_str::<Value>(&text).map_err(|_| ExecutorError::UpstreamStatus {
        status: 502,
        message: format!("ChatGPT {url} returned invalid JSON"),
    })
}

async fn fetch_chatgpt_sentinel_headers(
    client: &Client,
    base_url: &str,
    access_token: &str,
    user_agent: &str,
    cookie: Option<&str>,
    device_id: &str,
) -> Result<IndexMap<String, String>, ExecutorError> {
    let mut base = IndexMap::new();
    base.insert("Authorization".into(), format!("Bearer {access_token}"));
    base.insert("User-Agent".into(), user_agent.to_string());
    base.insert("oai-device-id".into(), device_id.to_string());
    if let Some(c) = cookie.filter(|s| !s.is_empty()) {
        base.insert("Cookie".into(), c.to_string());
    }

    let mut prep_headers = base.clone();
    prep_headers.insert(
        SENTINEL_HEADER_PREPARE.into(),
        build_sentinel_prepare_token(user_agent),
    );
    let prepared = post_chatgpt_sentinel_json(
        client,
        &format!("{base_url}/backend-api/sentinel/chat-requirements/prepare"),
        &prep_headers,
    )
    .await?;
    let prepare_token = prepared
        .get("prepare_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExecutorError::UpstreamStatus {
            status: 502,
            message: "ChatGPT sentinel prepare returned no prepare_token".to_string(),
        })?
        .to_string();

    let mut req_headers = base;
    req_headers.insert(SENTINEL_HEADER_PREPARE.into(), prepare_token);
    let requirements = post_chatgpt_sentinel_json(
        client,
        &format!("{base_url}/backend-api/sentinel/chat-requirements"),
        &req_headers,
    )
    .await?;

    let mut tokens = IndexMap::new();
    if let Some(tok) = requirements
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        tokens.insert(SENTINEL_HEADER_REQUIREMENTS.into(), tok.to_string());
    }
    if requirements
        .pointer("/proofofwork/required")
        .and_then(Value::as_bool)
        == Some(true)
    {
        let seed = requirements
            .pointer("/proofofwork/seed")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let difficulty = requirements
            .pointer("/proofofwork/difficulty")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ua = user_agent.to_string();
        let proof =
            tokio::task::spawn_blocking(move || solve_sentinel_pow(&seed, &difficulty, &ua))
                .await
                .map_err(|e| {
                    ExecutorError::Transport(format!("Sentinel PoW task failed: {e}"))
                })??;
        tokens.insert(SENTINEL_HEADER_PROOF.into(), proof);
    }
    Ok(tokens)
}

// ── ChatGPT `delta_encoding: v1` Stateful JSON Patch Decoder (`deltaV1.js`) ──

const UNSAFE_JSON_POINTER_KEYS: &[&str] = &["__proto__", "constructor", "prototype"];

#[derive(Debug, Clone)]
pub struct ChatGptWebSseEvent {
    pub event: String,
    pub data: String,
    pub json: Option<Value>,
    pub done: bool,
}

fn assert_safe_delta_value(val: &Value) -> Result<(), String> {
    match val {
        Value::Array(arr) => {
            for item in arr {
                assert_safe_delta_value(item)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            for (k, v) in map {
                if UNSAFE_JSON_POINTER_KEYS.contains(&k.as_str()) {
                    return Err(format!("Unsafe object key in ChatGPT Web delta: {k}"));
                }
                assert_safe_delta_value(v)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Parse one plain-text SSE `encoded_item` into structured SSE frames (`parseChatGptWebEncodedItem`).
pub fn parse_chatgpt_web_encoded_item(encoded_item: &str) -> Vec<ChatGptWebSseEvent> {
    let normalized = encoded_item.replace("\r\n", "\n").replace('\r', "\n");
    let mut events = Vec::new();
    let mut event_name = "message".to_string();
    let mut data_lines: Vec<String> = Vec::new();
    let mut has_data = false;

    let dispatch = |event_name: &mut String,
                    data_lines: &mut Vec<String>,
                    has_data: &mut bool,
                    events: &mut Vec<ChatGptWebSseEvent>| {
        if !*has_data {
            *event_name = "message".to_string();
            data_lines.clear();
            return;
        }
        let data = data_lines.join("\n");
        let done = data == "[DONE]";
        let json = if done {
            None
        } else {
            serde_json::from_str::<Value>(&data).ok()
        };
        events.push(ChatGptWebSseEvent {
            event: event_name.clone(),
            data,
            json,
            done,
        });
        *event_name = "message".to_string();
        data_lines.clear();
        *has_data = false;
    };

    for line in normalized.split('\n') {
        if line.is_empty() {
            dispatch(&mut event_name, &mut data_lines, &mut has_data, &mut events);
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, mut value) = match line.split_once(':') {
            Some((f, v)) => (f, v),
            None => (line, ""),
        };
        if let Some(stripped) = value.strip_prefix(' ') {
            value = stripped;
        }
        if field == "event" {
            event_name = if value.is_empty() {
                "message".to_string()
            } else {
                value.to_string()
            };
        } else if field == "data" {
            data_lines.push(value.to_string());
            has_data = true;
        }
    }
    dispatch(&mut event_name, &mut data_lines, &mut has_data, &mut events);
    events
}

fn decode_json_pointer_segments(pointer: &str) -> Result<Vec<String>, String> {
    if pointer.is_empty() {
        return Ok(Vec::new());
    }
    let Some(rest) = pointer.strip_prefix('/') else {
        return Err(format!("Invalid ChatGPT Web JSON Pointer: {pointer}"));
    };
    let mut out = Vec::new();
    for seg in rest.split('/') {
        let decoded = seg.replace("~1", "/").replace("~0", "~");
        if UNSAFE_JSON_POINTER_KEYS.contains(&decoded.as_str()) {
            return Err(format!("Unsafe JSON Pointer segment: {decoded}"));
        }
        out.push(decoded);
    }
    Ok(out)
}

fn parse_delta_array_index(segment: &str, len: usize, allow_end: bool) -> Result<usize, String> {
    if allow_end && segment == "-" {
        return Ok(len);
    }
    let valid_digits = segment == "0"
        || (!segment.is_empty()
            && segment.bytes().all(|b| b.is_ascii_digit())
            && !segment.starts_with('0'));
    if !valid_digits {
        return Err(format!("Invalid ChatGPT Web array index: {segment}"));
    }
    let idx: usize = segment
        .parse()
        .map_err(|_| format!("Invalid ChatGPT Web array index: {segment}"))?;
    let max = if allow_end {
        len
    } else {
        if len == 0 {
            return Err(format!(
                "ChatGPT Web array index is out of bounds: {segment}"
            ));
        }
        len - 1
    };
    if idx > max {
        return Err(format!(
            "ChatGPT Web array index is out of bounds: {segment}"
        ));
    }
    Ok(idx)
}

fn append_delta_value(current: &Value, incoming: &Value) -> Result<Value, String> {
    assert_safe_delta_value(incoming)?;
    match (current, incoming) {
        (Value::Null, _) => Ok(incoming.clone()),
        (Value::String(a), Value::String(b)) => Ok(Value::String(format!("{a}{b}"))),
        (Value::Array(curr_arr), Value::Array(inc_arr)) => {
            let mut next = curr_arr.clone();
            next.extend(inc_arr.iter().cloned());
            Ok(Value::Array(next))
        }
        (Value::Array(curr_arr), other) => {
            let mut next = curr_arr.clone();
            next.push(other.clone());
            Ok(Value::Array(next))
        }
        (Value::Object(curr_obj), Value::Object(inc_obj)) => {
            let mut next = curr_obj.clone();
            for (k, v) in inc_obj {
                next.insert(k.clone(), v.clone());
            }
            Ok(Value::Object(next))
        }
        _ => Err(format!(
            "Cannot append ChatGPT Web delta values ({current:?}, {incoming:?})"
        )),
    }
}

fn validate_delta_op(op: &str) -> Result<&str, String> {
    match op {
        "add" | "append" | "patch" | "replace" => Ok(op),
        other => Err(format!("Unsupported delta operation: {other}")),
    }
}

/// Stateful decoder for ChatGPT's compact `delta_encoding: v1` document stream
/// (`ChatGptWebDeltaV1Decoder` in `deltaV1.js`).
#[derive(Debug, Default)]
pub struct ChatGptWebDeltaV1Decoder {
    document: Value,
    last_path: Option<String>,
    last_operation: Option<String>,
    pub stream_done: bool,
}

impl ChatGptWebDeltaV1Decoder {
    pub fn new() -> Self {
        Self {
            document: Value::Null,
            last_path: None,
            last_operation: None,
            stream_done: false,
        }
    }

    pub fn snapshot(&self) -> Value {
        self.document.clone()
    }

    pub fn ingest(
        &mut self,
        encoded_item: &str,
    ) -> Result<(Vec<ChatGptWebSseEvent>, bool, bool), String> {
        let events = parse_chatgpt_web_encoded_item(encoded_item);
        let mut changed = false;
        for ev in &events {
            if ev.event == "delta_encoding" {
                if ev.json.as_ref().and_then(Value::as_str) != Some("v1") {
                    return Err(format!(
                        "Unsupported ChatGPT Web delta encoding: {:?}",
                        ev.json
                    ));
                }
                self.document = Value::Null;
                self.last_path = None;
                self.last_operation = None;
                self.stream_done = false;
                continue;
            }
            if ev.event == "delta" {
                let payload = ev
                    .json
                    .as_ref()
                    .ok_or_else(|| "ChatGPT Web delta payload must be JSON".to_string())?;
                self.apply_delta(payload)?;
                changed = true;
            }
            if ev.done {
                self.stream_done = true;
            }
        }
        Ok((events, changed, self.stream_done))
    }

    pub fn apply_delta(&mut self, value: &Value) -> Result<(), String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "ChatGPT Web delta payload must be an object".to_string())?;
        let path = match obj.get("p") {
            Some(Value::String(s)) => s.clone(),
            None => self.last_path.clone().ok_or_else(|| {
                "ChatGPT Web delta requires a current or inherited path and operation".to_string()
            })?,
            _ => {
                return Err(
                    "ChatGPT Web delta requires a current or inherited path and operation"
                        .to_string(),
                );
            }
        };
        let operation = match obj.get("o") {
            Some(Value::String(s)) => validate_delta_op(s)?.to_string(),
            None => self.last_operation.clone().ok_or_else(|| {
                "ChatGPT Web delta requires a current or inherited path and operation".to_string()
            })?,
            Some(other) => return Err(format!("Unsupported delta operation: {other}")),
        };
        self.last_path = Some(path.clone());
        self.last_operation = Some(operation.clone());
        let val = obj.get("v").unwrap_or(&Value::Null);
        self.apply_at(&path, &operation, val)
    }

    fn apply_at(&mut self, path: &str, operation: &str, value: &Value) -> Result<(), String> {
        assert_safe_delta_value(value)?;
        let segments = decode_json_pointer_segments(path)?;
        if segments.is_empty() {
            return self.apply_at_root(operation, value);
        }

        let Some((last_key, parent_segs)) = segments.split_last() else {
            return Ok(());
        };
        let mut cursor = &mut self.document;
        for seg in parent_segs {
            match cursor {
                Value::Array(arr) => {
                    let idx = parse_delta_array_index(seg, arr.len(), false)?;
                    cursor = arr
                        .get_mut(idx)
                        .ok_or_else(|| format!("ChatGPT Web delta path does not exist: {path}"))?;
                }
                Value::Object(map) => {
                    cursor = map
                        .get_mut(seg)
                        .ok_or_else(|| format!("ChatGPT Web delta path does not exist: {path}"))?;
                }
                _ => {
                    return Err(format!("ChatGPT Web delta path does not exist: {path}"));
                }
            }
        }

        match cursor {
            Value::Array(arr) => Self::apply_to_array(arr, last_key, operation, value),
            Value::Object(map) => Self::apply_to_object(map, last_key, operation, value),
            _ => Err(format!("ChatGPT Web delta path is not mutable: {path}")),
        }
    }

    fn apply_at_root(&mut self, operation: &str, value: &Value) -> Result<(), String> {
        match operation {
            "add" | "replace" => {
                self.document = value.clone();
                Ok(())
            }
            "append" => {
                self.document = append_delta_value(&self.document, value)?;
                Ok(())
            }
            "patch" => {
                let entries = value
                    .as_array()
                    .ok_or_else(|| "ChatGPT Web patch value must be an array".to_string())?;
                for entry in entries {
                    let obj = entry.as_object().ok_or_else(|| {
                        "ChatGPT Web patch entry requires an explicit path and operation"
                            .to_string()
                    })?;
                    let p = obj.get("p").and_then(Value::as_str).ok_or_else(|| {
                        "ChatGPT Web patch entry requires an explicit path and operation"
                            .to_string()
                    })?;
                    let o = obj.get("o").and_then(Value::as_str).ok_or_else(|| {
                        format!("Unsupported delta operation: {:?}", obj.get("o"))
                    })?;
                    let op = validate_delta_op(o)?.to_string();
                    let v = obj.get("v").cloned().unwrap_or(Value::Null);
                    self.apply_at(p, &op, &v)?;
                }
                Ok(())
            }
            other => Err(format!("Unsupported delta operation: {other}")),
        }
    }

    fn apply_to_array(
        target: &mut Vec<Value>,
        key: &str,
        operation: &str,
        value: &Value,
    ) -> Result<(), String> {
        if operation == "patch" {
            return Err("Nested ChatGPT Web patch is unsupported".to_string());
        }
        if operation == "add" {
            let idx = parse_delta_array_index(key, target.len(), true)?;
            target.insert(idx, value.clone());
            return Ok(());
        }
        let idx = parse_delta_array_index(key, target.len(), false)?;
        let next = if operation == "append" {
            let current = target.get(idx).unwrap_or(&Value::Null);
            append_delta_value(current, value)?
        } else {
            value.clone()
        };
        if let Some(slot) = target.get_mut(idx) {
            *slot = next;
        }
        Ok(())
    }

    fn apply_to_object(
        target: &mut Map<String, Value>,
        key: &str,
        operation: &str,
        value: &Value,
    ) -> Result<(), String> {
        if operation == "patch" {
            return Err("Nested ChatGPT Web patch is unsupported".to_string());
        }
        if operation != "add" && !target.contains_key(key) {
            return Err(format!("ChatGPT Web delta target does not exist: {key}"));
        }
        let next = if operation == "append" {
            let current = target.get(key).unwrap_or(&Value::Null);
            append_delta_value(current, value)?
        } else {
            value.clone()
        };
        target.insert(key.to_string(), next);
        Ok(())
    }

    /// Extract assistant text & reasoning text from the decoded v1 snapshot if available.
    pub fn extract_assistant_text(&self) -> (String, String, bool) {
        let Some(msg) = self.document.get("message") else {
            return (String::new(), String::new(), false);
        };
        let role = msg
            .pointer("/author/role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if role != "assistant" {
            return (String::new(), String::new(), false);
        }
        let content_type = msg
            .pointer("/content/content_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut text = String::new();
        let mut reasoning = String::new();
        if content_type == "text" {
            if let Some(parts) = msg.pointer("/content/parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(s) = p.as_str() {
                        text.push_str(s);
                    }
                }
            }
        } else if content_type == "thoughts" {
            if let Some(thoughts) = msg.pointer("/content/thoughts").and_then(Value::as_array) {
                for th in thoughts {
                    if let Some(c) = th.get("content").and_then(Value::as_str) {
                        if !reasoning.is_empty() {
                            reasoning.push('\n');
                        }
                        reasoning.push_str(c);
                    }
                }
            }
        }
        let is_complete = msg
            .pointer("/metadata/is_complete")
            .and_then(Value::as_bool)
            == Some(true)
            || msg.get("status").and_then(Value::as_str) == Some("finished_successfully");
        (text, reasoning, is_complete)
    }
}

// ── Image Sniffing & Attachments (`imageSniff.js`, `attachments.js`) ─────────

pub const MAX_IMAGE_DECODE_EDGE: u32 = 11_264;
pub const MAX_IMAGE_PIXELS: u64 = 40_000_000;
pub const MAX_CHATGPT_WEB_ATTACHMENTS: usize = 10;
pub const MAX_CHATGPT_WEB_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_CHATGPT_WEB_FILE_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_CHATGPT_WEB_TOTAL_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;

fn read_u16_be(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    <[u8; 2]>::try_from(slice).ok().map(u16::from_be_bytes)
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let slice = bytes.get(off..off + 2)?;
    <[u8; 2]>::try_from(slice).ok().map(u16::from_le_bytes)
}

fn read_u32_be(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    <[u8; 4]>::try_from(slice).ok().map(u32::from_be_bytes)
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let slice = bytes.get(off..off + 4)?;
    <[u8; 4]>::try_from(slice).ok().map(u32::from_le_bytes)
}

/// Sniff image format by magic bytes (`"png" | "jpeg" | "gif" | "webp"`).
pub fn sniff_image_format(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && read_u32_be(bytes, 0) == Some(0x8950_4e47) {
        return Some("png");
    }
    if bytes.len() >= 3 && bytes.first() == Some(&0xff) && bytes.get(1) == Some(&0xd8) {
        return Some("jpeg");
    }
    if bytes.len() >= 3 && bytes.get(0..3) == Some(b"GIF") {
        return Some("gif");
    }
    if bytes.len() >= 12 && bytes.get(0..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return Some("webp");
    }
    None
}

/// Sniff image `(width, height)` for PNG, JPEG, GIF, and WebP (`sniffImageDimensions`).
pub fn sniff_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG
    if bytes.len() >= 24 && read_u32_be(bytes, 0) == Some(0x8950_4e47) {
        let w = read_u32_be(bytes, 16)?;
        let h = read_u32_be(bytes, 20)?;
        return Some((w, h));
    }
    // JPEG
    if bytes.len() >= 4 && bytes.first() == Some(&0xff) && bytes.get(1) == Some(&0xd8) {
        let mut offset = 2usize;
        while offset + 9 < bytes.len() {
            if bytes.get(offset) != Some(&0xff) {
                offset += 1;
                continue;
            }
            let marker = *bytes.get(offset + 1)?;
            let is_sof = (0xc0..=0xc3).contains(&marker)
                || (0xc5..=0xc7).contains(&marker)
                || (0xc9..=0xcb).contains(&marker)
                || (0xcd..=0xcf).contains(&marker);
            if is_sof {
                let h = u32::from(read_u16_be(bytes, offset + 5)?);
                let w = u32::from(read_u16_be(bytes, offset + 7)?);
                return Some((w, h));
            }
            if marker == 0xd8 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                offset += 2;
                continue;
            }
            let seg_len = usize::from(read_u16_be(bytes, offset + 2)?);
            if seg_len < 2 {
                return None;
            }
            offset = offset.saturating_add(2 + seg_len);
        }
        return None;
    }
    // GIF
    if bytes.len() >= 10 && bytes.get(0..3) == Some(b"GIF") {
        let w = u32::from(read_u16_le(bytes, 6)?);
        let h = u32::from(read_u16_le(bytes, 8)?);
        return Some((w, h));
    }
    // WebP
    if bytes.len() >= 25 && bytes.get(0..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        let chunk = bytes.get(12..16)?;
        if chunk == b"VP8X" && bytes.len() >= 30 {
            let w = 1
                + (u32::from(*bytes.get(24)?)
                    | (u32::from(*bytes.get(25)?) << 8)
                    | (u32::from(*bytes.get(26)?) << 16));
            let h = 1
                + (u32::from(*bytes.get(27)?)
                    | (u32::from(*bytes.get(28)?) << 8)
                    | (u32::from(*bytes.get(29)?) << 16));
            return Some((w, h));
        }
        if chunk == b"VP8 " && bytes.len() >= 30 {
            let w = u32::from(read_u16_le(bytes, 26)? & 0x3fff);
            let h = u32::from(read_u16_le(bytes, 28)? & 0x3fff);
            return Some((w, h));
        }
        if chunk == b"VP8L" && bytes.len() >= 25 {
            let b = read_u32_le(bytes, 21)?;
            let w = (b & 0x3fff) + 1;
            let h = ((b >> 14) & 0x3fff) + 1;
            return Some((w, h));
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct ResolvedChatGptAttachment {
    pub kind: String,
    pub name: String,
    pub mime_type: String,
    pub size: usize,
    pub data: Vec<u8>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

fn decode_attachment_data_url(data_url: &str) -> Result<(Vec<u8>, String), ExecutorError> {
    let Some((prefix, raw)) = data_url.split_once(',') else {
        return Err(ExecutorError::UpstreamStatus {
            status: 400,
            message: "Attachment data URL is malformed".to_string(),
        });
    };
    let header = prefix.strip_prefix("data:").unwrap_or("");
    let is_b64 = header
        .split(';')
        .any(|part| part.eq_ignore_ascii_case("base64"));
    if !is_b64 {
        return Err(ExecutorError::UpstreamStatus {
            status: 400,
            message: "Attachment data URL must be base64 encoded".to_string(),
        });
    }
    let mime = header
        .split(';')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream")
        .to_ascii_lowercase();
    if raw.len() > MAX_CHATGPT_WEB_FILE_BYTES * 2 {
        return Err(ExecutorError::UpstreamStatus {
            status: 400,
            message: "Attachment is too large".to_string(),
        });
    }
    let cleaned: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(cleaned.as_bytes())
        .map_err(|_| ExecutorError::UpstreamStatus {
            status: 400,
            message: "Attachment contains invalid base64 data".to_string(),
        })?;
    if bytes.is_empty() {
        return Err(ExecutorError::UpstreamStatus {
            status: 400,
            message: "Attachment is empty".to_string(),
        });
    }
    Ok((bytes, mime))
}

/// Extract & validate data-URL image/file attachments from OpenAI `messages[]` (`attachments.js`).
pub fn resolve_chatgpt_web_attachments(
    messages: &[Value],
) -> Result<Vec<ResolvedChatGptAttachment>, ExecutorError> {
    let mut sources: Vec<(String, String, String, Option<String>)> = Vec::new();
    for msg in messages {
        let Some(parts) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in parts {
            let Some(obj) = part.as_object() else {
                continue;
            };
            let ty = obj
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(ty.as_str(), "image_url" | "input_image" | "image") {
                let ref_str = if ty == "image_url" {
                    part.pointer("/image_url/url").and_then(Value::as_str)
                } else if ty == "input_image" {
                    obj.get("image_url")
                        .or_else(|| obj.get("url"))
                        .and_then(Value::as_str)
                } else {
                    obj.get("source").and_then(Value::as_str)
                };
                if let Some(r) = ref_str.map(str::trim).filter(|s| !s.is_empty()) {
                    let name = obj
                        .get("filename")
                        .or_else(|| obj.get("name"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("image-{}.png", sources.len() + 1));
                    sources.push(("image".into(), r.to_string(), name, None));
                }
            } else if ty == "file" || ty == "input_file" {
                let file_obj = obj.get("file").and_then(Value::as_object).unwrap_or(obj);
                let data = file_obj
                    .get("file_data")
                    .or_else(|| obj.get("file_data"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| ExecutorError::UpstreamStatus {
                        status: 400,
                        message: "ChatGPT Web file input requires base64 file_data".to_string(),
                    })?;
                let mime = file_obj
                    .get("mime_type")
                    .or_else(|| obj.get("mime_type"))
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_ascii_lowercase());
                let ref_str = if data.to_ascii_lowercase().starts_with("data:") {
                    data.to_string()
                } else {
                    format!(
                        "data:{};base64,{data}",
                        mime.as_deref().unwrap_or("application/octet-stream")
                    )
                };
                let name = file_obj
                    .get("filename")
                    .or_else(|| obj.get("filename"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("attachment.bin")
                    .to_string();
                sources.push(("file".into(), ref_str, name, mime));
            }
        }
    }

    if sources.len() > MAX_CHATGPT_WEB_ATTACHMENTS {
        return Err(ExecutorError::UpstreamStatus {
            status: 400,
            message: format!(
                "ChatGPT Web accepts at most {MAX_CHATGPT_WEB_ATTACHMENTS} attachments per request"
            ),
        });
    }

    let mut resolved = Vec::with_capacity(sources.len());
    let mut total_bytes = 0usize;
    for (kind, data_url, name, explicit_mime) in sources {
        if !data_url.to_ascii_lowercase().starts_with("data:") {
            return Err(ExecutorError::UpstreamStatus {
                status: 400,
                message: "ChatGPT Web attachments must be data URLs".to_string(),
            });
        }
        let (bytes, decoded_mime) = decode_attachment_data_url(&data_url)?;
        let cap = if kind == "image" {
            MAX_CHATGPT_WEB_IMAGE_BYTES
        } else {
            MAX_CHATGPT_WEB_FILE_BYTES
        };
        if bytes.len() > cap {
            return Err(ExecutorError::UpstreamStatus {
                status: 400,
                message: "Attachment is too large".to_string(),
            });
        }
        total_bytes = total_bytes.saturating_add(bytes.len());
        if total_bytes > MAX_CHATGPT_WEB_TOTAL_ATTACHMENT_BYTES {
            return Err(ExecutorError::UpstreamStatus {
                status: 400,
                message: "Combined ChatGPT Web attachments are too large".to_string(),
            });
        }

        if kind == "image" {
            let fmt = sniff_image_format(&bytes);
            let dims = sniff_image_dimensions(&bytes);
            let detected = fmt.map(|f| format!("image/{f}"));
            let (Some(detected_mime), Some((w, h))) = (detected, dims) else {
                return Err(ExecutorError::UpstreamStatus {
                    status: 400,
                    message: "Image attachment is undecodable or unsupported".to_string(),
                });
            };
            let declared = explicit_mime.as_deref().unwrap_or(&decoded_mime);
            if declared.starts_with("image/") && declared != detected_mime {
                let jpeg_alias = declared == "image/jpg" && detected_mime == "image/jpeg";
                if !jpeg_alias {
                    return Err(ExecutorError::UpstreamStatus {
                        status: 400,
                        message: "Image attachment type does not match its data".to_string(),
                    });
                }
            }
            if w.max(h) > MAX_IMAGE_DECODE_EDGE
                || u64::from(w).saturating_mul(u64::from(h)) > MAX_IMAGE_PIXELS
            {
                return Err(ExecutorError::UpstreamStatus {
                    status: 400,
                    message: "Image attachment dimensions are too large".to_string(),
                });
            }
            resolved.push(ResolvedChatGptAttachment {
                kind,
                name,
                mime_type: detected_mime,
                size: bytes.len(),
                data: bytes,
                width: Some(w),
                height: Some(h),
            });
        } else {
            let size = bytes.len();
            resolved.push(ResolvedChatGptAttachment {
                kind,
                name,
                mime_type: explicit_mime.unwrap_or(decoded_mime),
                size,
                data: bytes,
                width: None,
                height: None,
            });
        }
    }

    Ok(resolved)
}

// ── ChatGPT Storage State, Access Token & Chat/Image HTTP Flows ──────────────

#[derive(Debug, Clone)]
struct ChatGptStorageCookie {
    name: String,
    value: String,
}

fn is_chatgpt_first_party_host(domain: &str) -> bool {
    let host = domain.trim().trim_start_matches('.').to_ascii_lowercase();
    host == "chatgpt.com"
        || host.ends_with(".chatgpt.com")
        || host == "openai.com"
        || host.ends_with(".openai.com")
}

fn read_chatgpt_storage_cookies(
    credentials: &Credentials,
) -> Result<Vec<ChatGptStorageCookie>, ExecutorError> {
    let raw_val = credentials
        .provider_specific_data
        .get("storageState")
        .or_else(|| credentials.provider_specific_data.get("cookie"));
    let raw_str = raw_val
        .and_then(Value::as_str)
        .or_else(|| credentials.api_key_str());

    if let Some(raw) = raw_str {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(ExecutorError::UpstreamStatus {
                status: 401,
                message: "ChatGPT Web Cookie header is empty".to_string(),
            });
        }
        if trimmed.starts_with('{') {
            let parsed: Value =
                serde_json::from_str(trimmed).map_err(|_| ExecutorError::UpstreamStatus {
                    status: 401,
                    message: "ChatGPT Web browser storage state JSON is invalid".to_string(),
                })?;
            return parse_chatgpt_storage_json(&parsed);
        }
        let header = trimmed
            .strip_prefix("Cookie:")
            .or_else(|| trimmed.strip_prefix("cookie:"))
            .unwrap_or(trimmed)
            .trim();
        if !header.contains('=') {
            return Ok(vec![ChatGptStorageCookie {
                name: "__Secure-next-auth.session-token".to_string(),
                value: header.to_string(),
            }]);
        }
        let mut cookies = Vec::new();
        for part in header.split(';') {
            let p = part.trim();
            if p.is_empty() {
                continue;
            }
            let Some((k, v)) = p.split_once('=') else {
                return Err(ExecutorError::UpstreamStatus {
                    status: 401,
                    message: "ChatGPT Web Cookie header contains an invalid cookie".to_string(),
                });
            };
            cookies.push(ChatGptStorageCookie {
                name: k.trim().to_string(),
                value: v.to_string(),
            });
        }
        let has_session = cookies.iter().any(|c| {
            c.name == "__Secure-next-auth.session-token"
                || c.name.starts_with("__Secure-next-auth.session-token.")
        });
        if !has_session {
            return Err(ExecutorError::UpstreamStatus {
                status: 401,
                message: "ChatGPT Web Cookie header is missing __Secure-next-auth.session-token"
                    .to_string(),
            });
        }
        return Ok(cookies);
    }

    if let Some(obj_val) = raw_val.filter(|v| v.is_object()) {
        return parse_chatgpt_storage_json(obj_val);
    }

    Err(ExecutorError::UpstreamStatus {
        status: 401,
        message: "ChatGPT Web storage state or credentials missing".to_string(),
    })
}

fn parse_chatgpt_storage_json(value: &Value) -> Result<Vec<ChatGptStorageCookie>, ExecutorError> {
    let cookies_arr = value
        .get("cookies")
        .and_then(Value::as_array)
        .ok_or_else(|| ExecutorError::UpstreamStatus {
            status: 401,
            message: "ChatGPT Web browser storage state is invalid".to_string(),
        })?;
    let mut out = Vec::with_capacity(cookies_arr.len());
    for c in cookies_arr {
        let name = c
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ExecutorError::UpstreamStatus {
                status: 401,
                message: "ChatGPT Web browser storage state contains an invalid cookie".to_string(),
            })?;
        let val = c.get("value").and_then(Value::as_str).ok_or_else(|| {
            ExecutorError::UpstreamStatus {
                status: 401,
                message: "ChatGPT Web browser storage state contains an invalid cookie".to_string(),
            }
        })?;
        if let Some(domain) = c.get("domain").and_then(Value::as_str) {
            if !is_chatgpt_first_party_host(domain) {
                return Err(ExecutorError::UpstreamStatus {
                    status: 401,
                    message: "ChatGPT Web browser storage state contains a foreign cookie domain"
                        .to_string(),
                });
            }
        }
        out.push(ChatGptStorageCookie {
            name: name.to_string(),
            value: val.to_string(),
        });
    }
    Ok(out)
}

fn format_chatgpt_cookie_header(cookies: &[ChatGptStorageCookie]) -> String {
    cookies
        .iter()
        .map(|c| format!("{}={}", c.name, c.value))
        .collect::<Vec<_>>()
        .join("; ")
}

fn extract_chatgpt_device_id(cookies: &[ChatGptStorageCookie]) -> String {
    cookies
        .iter()
        .find(|c| c.name == "oai-did" && !c.value.trim().is_empty())
        .map(|c| c.value.trim().to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string())
}

fn resolve_chatgpt_user_agent(credentials: &Credentials) -> String {
    credentials
        .psd_str("customUserAgent")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(CHATGPT_DEFAULT_UA)
        .to_string()
}

async fn fetch_chatgpt_access_token(
    client: &Client,
    credentials: &Credentials,
    cookie_header: &str,
    user_agent: &str,
) -> Result<String, ExecutorError> {
    if cookie_header.is_empty() {
        if let Some(tok) = credentials.access_token_str() {
            return Ok(tok.to_string());
        }
    }
    let url = format!("{CHATGPT_WEB_URL}/api/auth/session");
    let mut headers = IndexMap::new();
    headers.insert("User-Agent".into(), user_agent.to_string());
    headers.insert("Accept".into(), "application/json".into());
    if !cookie_header.is_empty() {
        headers.insert("Cookie".into(), cookie_header.to_string());
    }

    let res = tokio::time::timeout(
        Duration::from_secs(30),
        client.get(&url).headers(build_header_map(&headers)).send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("ChatGPT /api/auth/session timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT session fetch failed: {e}")))?;

    if !res.status().is_success() {
        let st = res.status().as_u16();
        let mapped = if st == 403 { 401 } else { st };
        return Err(ExecutorError::UpstreamStatus {
            status: mapped,
            message: format!("ChatGPT session unavailable (HTTP {st})"),
        });
    }
    let body: Value = res.json().await.unwrap_or(Value::Null);
    body.get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .ok_or_else(|| ExecutorError::UpstreamStatus {
            status: 401,
            message: "ChatGPT session is not signed in".to_string(),
        })
}

const CHATGPT_TOOL_LEAD: &str =
    "Use the client tools provided below. Do not answer with prose when a tool is needed.";
const CHATGPT_TOOL_ORDER: &str =
    "Respond with ONLY <tool> blocks, one per line. No prose, no code fences, no explanation before or after the blocks.";

fn with_chatgpt_tool_order(prompt: &str, has_tools: bool, messages: &[Value]) -> String {
    if !has_tools {
        return prompt.to_string();
    }
    let has_tool_results = messages.iter().any(|m| {
        m.get("role")
            .and_then(Value::as_str)
            .is_some_and(|r| r.eq_ignore_ascii_case("tool"))
    });
    if has_tool_results {
        prompt.to_string()
    } else {
        format!("{CHATGPT_TOOL_LEAD}\n\n{prompt}\n\n{CHATGPT_TOOL_ORDER}")
    }
}

fn flatten_chatgpt_messages(messages: &[Value]) -> String {
    let mut system_lines: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();

    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let mut parts: Vec<String> = Vec::new();
        match message.get("content") {
            Some(Value::String(s)) => parts.push(s.clone()),
            Some(Value::Array(arr)) => {
                for p in arr {
                    if let Some(s) = p.as_str() {
                        parts.push(s.to_string());
                    } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
            }
            _ => {}
        }

        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let Some(name) = call.pointer("/function/name").and_then(Value::as_str) else {
                    continue;
                };
                let args_val = match call.pointer("/function/arguments") {
                    Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                        .unwrap_or_else(|_| Value::String(s.clone())),
                    Some(other) => other.clone(),
                    None => json!({}),
                };
                let obj = json!({ "name": name, "arguments": args_val });
                parts.push(format!("<tool>{obj}</tool>"));
            }
        }

        let text = parts.join("\n").trim().to_string();
        if text.is_empty() {
            continue;
        }
        match role {
            "system" | "developer" => system_lines.push(text),
            "tool" => {
                let id_suffix = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|id| format!(" ({id})"))
                    .unwrap_or_default();
                lines.push(format!("Tool result{id_suffix}: {text}"));
            }
            "assistant" => lines.push(format!("Assistant: {text}")),
            _ => lines.push(text),
        }
    }

    system_lines.extend(lines);
    system_lines.join("\n\n")
}

async fn read_bounded_sse(
    response: reqwest::Response,
    max_bytes: usize,
    deadline_ms: u64,
) -> String {
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
    loop {
        let next = tokio::select! {
            item = stream.next() => item,
            _ = tokio::time::sleep_until(deadline) => None,
        };
        let Some(Ok(bytes)) = next else {
            break;
        };
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = bytes.len().min(remaining);
        if let Some(slice) = bytes.get(..take) {
            out.extend_from_slice(slice);
        }
        if out.len() >= max_bytes {
            break;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn extract_chatgpt_conversation_id(sse_text: &str) -> Option<String> {
    static CID_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#""conversation_id"\s*:\s*"([0-9a-f-]{36})""#).ok());
    CID_RE
        .as_ref()?
        .captures(sse_text)?
        .get(1)
        .map(|m| m.as_str().to_string())
}

fn finished_chatgpt_assistant_text(document: &Value) -> Option<(String, String)> {
    let mapping = document.get("mapping").and_then(Value::as_object)?;
    let mut text = String::new();
    let mut complete = false;
    let mut error_text = String::new();

    for node in mapping.values() {
        let Some(message) = node.get("message") else {
            continue;
        };
        let role = message
            .pointer("/author/role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        if role != "assistant" {
            continue;
        }
        if message
            .pointer("/metadata/is_complete")
            .and_then(Value::as_bool)
            == Some(true)
        {
            complete = true;
        }
        if message
            .pointer("/content/content_type")
            .and_then(Value::as_str)
            == Some("text")
        {
            if let Some(parts) = message.pointer("/content/parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(s) = p.as_str() {
                        text.push_str(s);
                    }
                }
            }
        }
        if message
            .pointer("/metadata/is_error")
            .and_then(Value::as_bool)
            == Some(true)
        {
            if let Some(parts) = message.pointer("/content/parts").and_then(Value::as_array) {
                let joined: String = parts.iter().filter_map(Value::as_str).collect();
                if !joined.is_empty() {
                    error_text = joined;
                }
            }
        }
    }

    if !complete {
        return None;
    }
    Some((text, error_text))
}

fn build_chatgpt_openai_response(
    model: &str,
    text: &str,
    reasoning: Option<&str>,
    stream: bool,
) -> reqwest::Response {
    let id = format!("chatcmpl-{}", Uuid::new_v4());
    let created = now_epoch_secs();
    if !stream {
        let mut msg = Map::new();
        msg.insert("role".into(), Value::String("assistant".into()));
        msg.insert("content".into(), Value::String(text.to_string()));
        if let Some(r) = reasoning.filter(|s| !s.is_empty()) {
            msg.insert("reasoning_content".into(), Value::String(r.to_string()));
        }
        return build_synthetic_json_response(
            200,
            &json!({
                "id": id,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": Value::Object(msg),
                    "finish_reason": "stop",
                }],
            }),
        );
    }

    let mut sse = String::new();
    let emit = |sse: &mut String, delta: Value, finish: Option<&str>| {
        sse.push_str(&sse_chunk_line(&json!({
            "id": id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }],
        })));
    };
    emit(&mut sse, json!({ "role": "assistant" }), None);
    if let Some(r) = reasoning.filter(|s| !s.is_empty()) {
        emit(&mut sse, json!({ "reasoning_content": r }), None);
    }
    emit(&mut sse, json!({ "content": text }), None);
    emit(&mut sse, json!({}), Some("stop"));
    sse.push_str(SSE_DONE);
    build_sse_response_from_string(sse)
}

/// Port of `buildToolModeResponse` in `chatgptWebTools.js`.
fn build_chatgpt_tool_mode_response(
    raw_text: &str,
    requested_tools: &[Value],
    nonce: &str,
    stream: bool,
    model: &str,
    id_seed: &str,
) -> reqwest::Response {
    let full_seed = format!("{id_seed}-{}", now_epoch_ms());
    let (clean_content, tool_calls) = parse_tool_calls_from_text_full(
        raw_text,
        &full_seed,
        Some(requested_tools),
        if nonce.is_empty() { None } else { Some(nonce) },
    );
    let has_calls = !tool_calls.is_empty();
    let finish_reason = if has_calls { "tool_calls" } else { "stop" };
    let cid = format!("chatcmpl-{}", Uuid::new_v4());
    let created = now_epoch_secs();

    if !stream {
        let message = if has_calls {
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": tool_calls,
            })
        } else {
            json!({
                "role": "assistant",
                "content": clean_content,
            })
        };
        return build_synthetic_json_response(
            200,
            &json!({
                "id": cid,
                "object": "chat.completion",
                "created": created,
                "model": model,
                "choices": [{
                    "index": 0,
                    "message": message,
                    "finish_reason": finish_reason,
                }],
            }),
        );
    }

    let mut sse = String::new();
    let emit = |sse: &mut String, delta: Value, fr: Option<&str>| {
        sse.push_str(&sse_chunk_line(&json!({
            "id": cid,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "system_fingerprint": null,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": fr,
                "logprobs": null,
            }],
        })));
    };
    emit(&mut sse, json!({ "role": "assistant" }), None);
    if has_calls {
        for (index, call) in tool_calls.into_iter().enumerate() {
            let mut tc_obj = call.as_object().cloned().unwrap_or_default();
            tc_obj.insert("index".into(), json!(index));
            emit(
                &mut sse,
                json!({ "tool_calls": [Value::Object(tc_obj)] }),
                None,
            );
        }
        emit(&mut sse, json!({}), Some(finish_reason));
    } else {
        emit(
            &mut sse,
            json!({ "content": clean_content }),
            Some(finish_reason),
        );
    }
    sse.push_str(SSE_DONE);
    build_sse_response_from_string(sse)
}

async fn execute_chatgpt_web(
    clients: &HttpClients,
    _cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let messages = req
        .body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if messages.is_empty() {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                400,
                "ChatGPT Web requires messages",
                "invalid_request",
                None,
            ),
            url: CHATGPT_WEB_URL.to_string(),
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Validate any inline data-URL attachments up front (`attachments.js` + `imageSniff.js`)
    if let Err(err) = resolve_chatgpt_web_attachments(&messages) {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(400, &err.to_string(), "invalid_request", None),
            url: CHATGPT_WEB_URL.to_string(),
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let (has_tools, requested_tools, effective_messages, tool_nonce) =
        prepare_web_tool_messages(&req.body, &messages);
    let prompt = with_chatgpt_tool_order(
        &flatten_chatgpt_messages(&effective_messages),
        has_tools,
        &messages,
    );
    if prompt.trim().is_empty() {
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                400,
                "ChatGPT Web requires non-empty text",
                "invalid_request",
                None,
            ),
            url: CHATGPT_WEB_URL.to_string(),
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let cookies = match read_chatgpt_storage_cookies(req.credentials) {
        Ok(c) => c,
        Err(_) if req.credentials.access_token_str().is_some() => Vec::new(),
        Err(err) => {
            return Ok(ExecuteResponse {
                response: build_upstream_error_json(
                    401,
                    &err.to_string(),
                    "authentication_error",
                    None,
                ),
                url: CHATGPT_WEB_URL.to_string(),
                headers: IndexMap::new(),
                transformed_body: req.body.clone(),
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }
    };
    let cookie_header = format_chatgpt_cookie_header(&cookies);
    let device_id = extract_chatgpt_device_id(&cookies);
    let user_agent = resolve_chatgpt_user_agent(req.credentials);
    let client = clients
        .client_for(CHATGPT_WEB_URL, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;

    let access_token =
        match fetch_chatgpt_access_token(&client, req.credentials, &cookie_header, &user_agent)
            .await
        {
            Ok(tok) => tok,
            Err(err) => {
                let status = match &err {
                    ExecutorError::UpstreamStatus { status, .. } => *status,
                    _ => 502,
                };
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        status,
                        &err.to_string(),
                        "upstream_error",
                        None,
                    ),
                    url: CHATGPT_WEB_URL.to_string(),
                    headers: IndexMap::new(),
                    transformed_body: req.body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        };

    let sentinel = fetch_chatgpt_sentinel_headers(
        &client,
        CHATGPT_WEB_URL,
        &access_token,
        &user_agent,
        if cookie_header.is_empty() {
            None
        } else {
            Some(cookie_header.as_str())
        },
        &device_id,
    )
    .await?;

    let mut headers = sentinel;
    headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    headers.insert("User-Agent".into(), user_agent.clone());
    headers.insert("oai-device-id".into(), device_id.clone());
    if !cookie_header.is_empty() {
        headers.insert("Cookie".into(), cookie_header.clone());
    }
    headers.insert("Content-Type".into(), "application/json".into());

    // Step 1: /backend-api/f/conversation/prepare
    let mut prep_headers = headers.clone();
    prep_headers.insert("Accept".into(), "application/json".into());
    let prep_body = json!({
        "action": "next",
        "parent_message_id": Uuid::new_v4().to_string(),
        "model": "auto",
        "client_prepare_state": "success",
        "timezone_offset_min": 0,
        "timezone": "UTC",
        "conversation_mode": { "kind": "primary_assistant" },
        "partial_query": {
            "id": Uuid::new_v4().to_string(),
            "author": { "role": "user" },
            "content": { "content_type": "text", "parts": [prompt] },
        },
        "supports_buffering": true,
        "supported_encodings": ["v1"],
        "client_contextual_info": { "app_name": "chatgpt.com" },
    });
    let prep_url = format!("{CHATGPT_WEB_URL}/backend-api/f/conversation/prepare");
    let prep_res = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(&prep_url)
            .headers(build_header_map(&prep_headers))
            .body(prep_body.to_string())
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("ChatGPT prepare timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT prepare failed: {e}")))?;

    if !prep_res.status().is_success() {
        let st = prep_res.status().as_u16();
        let detail = truncate_chars(&prep_res.text().await.unwrap_or_default(), 200);
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                st,
                &format!("ChatGPT prepare failed (HTTP {st}) {detail}"),
                "upstream_error",
                None,
            ),
            url: prep_url,
            headers: prep_headers,
            transformed_body: prep_body,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }
    let prep_json: Value = prep_res.json().await.unwrap_or(Value::Null);
    let conduit_token = prep_json
        .get("conduit_token")
        .and_then(Value::as_str)
        .unwrap_or("");

    // Step 2: /backend-api/f/conversation
    let conv_url = format!("{CHATGPT_WEB_URL}/backend-api/f/conversation");
    let mut conv_headers = headers;
    conv_headers.insert("Accept".into(), "text/event-stream".into());
    conv_headers.insert("X-Conduit-Token".into(), conduit_token.to_string());
    conv_headers.insert("X-Oai-Turn-Trace-Id".into(), Uuid::new_v4().to_string());
    let conv_body = json!({
        "action": "next",
        "messages": [{
            "id": Uuid::new_v4().to_string(),
            "author": { "role": "user" },
            "create_time": (now_epoch_ms() as f64) / 1000.0,
            "content": { "content_type": "text", "parts": [prompt] },
            "metadata": { "serialization_metadata": { "custom_symbol_offsets": [] } },
        }],
        "parent_message_id": Uuid::new_v4().to_string(),
        "model": "auto",
        "client_prepare_state": "sent",
        "timezone_offset_min": 0,
        "timezone": "UTC",
        "conversation_mode": { "kind": "primary_assistant" },
        "enable_message_followups": true,
        "supports_buffering": true,
        "supported_encodings": ["v1"],
        "client_contextual_info": { "app_name": "chatgpt.com" },
        "force_parallel_switch": "auto",
    });

    let conv_res = tokio::time::timeout(
        Duration::from_secs(135),
        client
            .post(&conv_url)
            .headers(build_header_map(&conv_headers))
            .body(conv_body.to_string())
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("ChatGPT conversation timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT conversation failed: {e}")))?;

    if !conv_res.status().is_success() {
        let st = conv_res.status().as_u16();
        return Ok(ExecuteResponse {
            response: build_upstream_error_json(
                st,
                &format!("ChatGPT conversation failed (HTTP {st})"),
                "upstream_error",
                None,
            ),
            url: conv_url,
            headers: conv_headers,
            transformed_body: conv_body,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let sse_text = read_bounded_sse(conv_res, 16 * 1024 * 1024, 120_000).await;

    // Try deltaV1 decoding first; if complete we already have the full text + reasoning!
    let mut decoder = ChatGptWebDeltaV1Decoder::new();
    let _ = decoder.ingest(&sse_text);
    let (v1_text, v1_reasoning, v1_complete) = decoder.extract_assistant_text();

    let (final_text, final_reasoning) = if v1_complete && !v1_text.is_empty() {
        (v1_text, v1_reasoning)
    } else {
        let conversation_id = extract_chatgpt_conversation_id(&sse_text).ok_or_else(|| {
            ExecutorError::UpstreamStatus {
                status: 502,
                message: "ChatGPT conversation produced no conversation id".to_string(),
            }
        })?;

        // Step 3: Poll /backend-api/conversation/{id} until is_complete (1500ms interval, 180s cap)
        let mut poll_headers = IndexMap::new();
        poll_headers.insert("Authorization".into(), format!("Bearer {access_token}"));
        poll_headers.insert("User-Agent".into(), user_agent);
        poll_headers.insert("oai-device-id".into(), device_id);
        poll_headers.insert("Accept".into(), "application/json".into());
        if !cookie_header.is_empty() {
            poll_headers.insert("Cookie".into(), cookie_header);
        }
        let poll_hmap = build_header_map(&poll_headers);
        let poll_url = format!("{CHATGPT_WEB_URL}/backend-api/conversation/{conversation_id}");

        let started = Instant::now();
        let mut polled_text: Option<String> = None;
        while started.elapsed() <= Duration::from_secs(180) {
            if let Ok(Ok(res)) = tokio::time::timeout(
                Duration::from_secs(30),
                client.get(&poll_url).headers(poll_hmap.clone()).send(),
            )
            .await
            {
                if res.status().is_success() {
                    if let Ok(doc) = res.json::<Value>().await {
                        if let Some((text, err_text)) = finished_chatgpt_assistant_text(&doc) {
                            if text.trim().is_empty() && !err_text.is_empty() {
                                return Ok(ExecuteResponse {
                                    response: build_upstream_error_json(
                                        400,
                                        &format!(
                                            "ChatGPT refused the turn: {}",
                                            truncate_chars(&err_text, 200)
                                        ),
                                        "invalid_request",
                                        None,
                                    ),
                                    url: conv_url,
                                    headers: conv_headers,
                                    transformed_body: conv_body,
                                    response_format: Some(Format::OpenAi),
                                    renamed_tool_names: None,
                                });
                            }
                            polled_text = Some(text);
                            break;
                        }
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(1_500)).await;
        }
        match polled_text {
            Some(t) => (t, v1_reasoning),
            None if !v1_text.is_empty() => (v1_text, v1_reasoning),
            None => {
                return Ok(ExecuteResponse {
                    response: build_upstream_error_json(
                        504,
                        "ChatGPT chat turn timed out",
                        "upstream_error",
                        None,
                    ),
                    url: conv_url,
                    headers: conv_headers,
                    transformed_body: conv_body,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        }
    };

    let response = if has_tools {
        build_chatgpt_tool_mode_response(
            &final_text,
            &requested_tools,
            &tool_nonce,
            req.stream,
            req.model,
            "call",
        )
    } else {
        build_chatgpt_openai_response(
            req.model,
            &final_text,
            if final_reasoning.is_empty() {
                None
            } else {
                Some(final_reasoning.as_str())
            },
            req.stream,
        )
    };

    Ok(ExecuteResponse {
        response,
        url: conv_url,
        headers: conv_headers,
        transformed_body: conv_body,
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ── ChatGPT `picture_v2` Pure-HTTP Image Generation (`imageGenHttp.js`) ──────

fn collect_chatgpt_image_ids(
    text: &str,
    file_ids: &mut Vec<String>,
    sediment_ids: &mut Vec<String>,
) {
    static FILE_SVC_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"file-service://([A-Za-z0-9_-]+)").ok());
    static FILE_HEX_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"\bfile_00000000[a-f0-9]{24}\b").ok());
    static SEDIMENT_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"sediment://([A-Za-z0-9_-]+)").ok());

    let push_unique = |list: &mut Vec<String>, val: &str| {
        if !val.is_empty() && !list.iter().any(|existing| existing == val) {
            list.push(val.to_string());
        }
    };
    if let Some(re) = FILE_SVC_RE.as_ref() {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                push_unique(file_ids, m.as_str());
            }
        }
    }
    if let Some(re) = FILE_HEX_RE.as_ref() {
        for m in re.find_iter(text) {
            push_unique(file_ids, m.as_str());
        }
    }
    if let Some(re) = SEDIMENT_RE.as_ref() {
        for caps in re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                push_unique(sediment_ids, m.as_str());
            }
        }
    }
}

async fn download_chatgpt_image_url(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
) -> Option<(String, String)> {
    let res = tokio::time::timeout(
        Duration::from_secs(90),
        client.get(url).headers(headers.clone()).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let mime = res
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("image/png")
        .to_string();
    let bytes = res.bytes().await.ok()?;
    if bytes.is_empty() {
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some((b64, mime))
}

/// Reusable ChatGPT Web `picture_v2` pure-HTTP image generation helper for Wave 4 media adapters.
///
/// Returns OpenAI image `data[]` elements: `vec![json!({ "b64_json": ..., "mime_type": ... })]`.
pub async fn execute_chatgpt_web_image(
    clients: &HttpClients,
    credentials: &Credentials,
    prompt: &str,
    size: Option<&str>,
) -> Result<Vec<Value>, ExecutorError> {
    static CONTENT_POLICY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)(content policy|violat(?:es|ed|ion)|can't create|cannot create|i can't generate|i cannot generate|not able to create|unable to create|safety)").ok()
    });
    static QUOTA_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)ChatGPTAgentToolRateLimitException|Free plan limit for image generation")
            .ok()
    });
    static IS_ERROR_TRUE_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r#""is_error"\s*:\s*true"#).ok());

    if prompt.trim().is_empty() {
        return Err(ExecutorError::Config(
            "prompt is required for image generation".to_string(),
        ));
    }

    let cookies = match read_chatgpt_storage_cookies(credentials) {
        Ok(c) => c,
        Err(_) if credentials.access_token_str().is_some() => Vec::new(),
        Err(err) => return Err(err),
    };
    let cookie_header = format_chatgpt_cookie_header(&cookies);
    let device_id = extract_chatgpt_device_id(&cookies);
    let user_agent = resolve_chatgpt_user_agent(credentials);
    let client = clients
        .client_for(CHATGPT_WEB_URL, Some(credentials))
        .map_err(ExecutorError::Proxy)?;

    let access_token =
        fetch_chatgpt_access_token(&client, credentials, &cookie_header, &user_agent).await?;
    let sentinel = fetch_chatgpt_sentinel_headers(
        &client,
        CHATGPT_WEB_URL,
        &access_token,
        &user_agent,
        if cookie_header.is_empty() {
            None
        } else {
            Some(cookie_header.as_str())
        },
        &device_id,
    )
    .await?;

    let mut base_headers = sentinel;
    base_headers.insert("Authorization".into(), format!("Bearer {access_token}"));
    base_headers.insert("User-Agent".into(), user_agent);
    base_headers.insert("oai-device-id".into(), device_id);
    if !cookie_header.is_empty() {
        base_headers.insert("Cookie".into(), cookie_header);
    }

    // 1. prepare
    let mut prep_headers = base_headers.clone();
    prep_headers.insert("Content-Type".into(), "application/json".into());
    prep_headers.insert("Accept".into(), "application/json".into());
    let prep_body = json!({
        "action": "next",
        "fork_from_shared_post": false,
        "parent_message_id": Uuid::new_v4().to_string(),
        "model": "auto",
        "client_prepare_state": "success",
        "timezone_offset_min": 0,
        "timezone": "UTC",
        "conversation_mode": { "kind": "primary_assistant" },
        "system_hints": ["picture_v2"],
        "partial_query": {
            "id": Uuid::new_v4().to_string(),
            "author": { "role": "user" },
            "content": { "content_type": "text", "parts": [prompt] },
        },
        "supports_buffering": true,
        "supported_encodings": ["v1"],
        "client_contextual_info": { "app_name": "chatgpt.com" },
    });
    let prep_res = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(format!(
                "{CHATGPT_WEB_URL}/backend-api/f/conversation/prepare"
            ))
            .headers(build_header_map(&prep_headers))
            .body(prep_body.to_string())
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("ChatGPT image prepare timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT prepare failed: {e}")))?;
    if !prep_res.status().is_success() {
        let st = prep_res.status().as_u16();
        return Err(ExecutorError::UpstreamStatus {
            status: st,
            message: format!("ChatGPT prepare failed (HTTP {st})"),
        });
    }
    let prep_json: Value = prep_res.json().await.unwrap_or(Value::Null);
    let conduit_token = prep_json
        .get("conduit_token")
        .and_then(Value::as_str)
        .unwrap_or("");

    // 2. conversation SSE
    let prompt_text = match size.filter(|s| !s.trim().is_empty()) {
        Some(sz) => format!("{prompt} (aspect ratio {sz})"),
        None => prompt.to_string(),
    };
    let mut conv_headers = base_headers.clone();
    conv_headers.insert("Content-Type".into(), "application/json".into());
    conv_headers.insert("Accept".into(), "text/event-stream".into());
    conv_headers.insert("X-Conduit-Token".into(), conduit_token.to_string());
    conv_headers.insert("X-Oai-Turn-Trace-Id".into(), Uuid::new_v4().to_string());
    let conv_body = json!({
        "action": "next",
        "messages": [{
            "id": Uuid::new_v4().to_string(),
            "author": { "role": "user" },
            "create_time": (now_epoch_ms() as f64) / 1000.0,
            "content": { "content_type": "text", "parts": [prompt_text] },
            "metadata": {
                "developer_mode_connector_ids": [],
                "selected_github_repos": [],
                "selected_all_github_repos": false,
                "system_hints": ["picture_v2"],
                "serialization_metadata": { "custom_symbol_offsets": [] },
            },
        }],
        "parent_message_id": Uuid::new_v4().to_string(),
        "model": "auto",
        "client_prepare_state": "sent",
        "timezone_offset_min": 0,
        "timezone": "UTC",
        "conversation_mode": { "kind": "primary_assistant" },
        "enable_message_followups": true,
        "system_hints": ["picture_v2"],
        "supports_buffering": true,
        "supported_encodings": ["v1"],
        "client_contextual_info": {
            "is_dark_mode": false,
            "time_since_loaded": 1200,
            "page_height": 1072,
            "page_width": 1724,
            "pixel_ratio": 1.2,
            "screen_height": 1440,
            "screen_width": 2560,
            "app_name": "chatgpt.com",
        },
        "paragen_cot_summary_display_override": "allow",
        "force_parallel_switch": "auto",
    });
    let conv_res = tokio::time::timeout(
        Duration::from_secs(105),
        client
            .post(format!("{CHATGPT_WEB_URL}/backend-api/f/conversation"))
            .headers(build_header_map(&conv_headers))
            .body(conv_body.to_string())
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("ChatGPT image conversation timed out".into()))?
    .map_err(|e| ExecutorError::Transport(format!("ChatGPT conversation failed: {e}")))?;
    if !conv_res.status().is_success() {
        let st = conv_res.status().as_u16();
        return Err(ExecutorError::UpstreamStatus {
            status: st,
            message: format!("ChatGPT conversation failed (HTTP {st})"),
        });
    }

    let sse_text = read_bounded_sse(conv_res, 16 * 1024 * 1024, 90_000).await;
    let conversation_id = extract_chatgpt_conversation_id(&sse_text).unwrap_or_default();
    let mut file_ids = Vec::new();
    let mut sediment_ids = Vec::new();
    collect_chatgpt_image_ids(&sse_text, &mut file_ids, &mut sediment_ids);

    if conversation_id.is_empty() && file_ids.is_empty() && sediment_ids.is_empty() {
        return Err(ExecutorError::UpstreamStatus {
            status: 502,
            message: "ChatGPT image conversation produced no conversation id".to_string(),
        });
    }

    let mut json_headers = base_headers;
    json_headers.insert("Accept".into(), "application/json".into());
    let json_hmap = build_header_map(&json_headers);

    // 3. Poll conversation document if no IDs appeared in initial SSE
    if file_ids.is_empty() && sediment_ids.is_empty() {
        let started = Instant::now();
        tokio::time::sleep(Duration::from_secs(5)).await;
        let poll_url = format!("{CHATGPT_WEB_URL}/backend-api/conversation/{conversation_id}");
        while started.elapsed() <= Duration::from_secs(240) {
            if let Ok(Ok(res)) = tokio::time::timeout(
                Duration::from_secs(30),
                client.get(&poll_url).headers(json_hmap.clone()).send(),
            )
            .await
            {
                if res.status().is_success() {
                    let declared = res
                        .headers()
                        .get(reqwest::header::CONTENT_LENGTH)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    if declared > 32 * 1024 * 1024 {
                        return Err(ExecutorError::UpstreamStatus {
                            status: 502,
                            message: "ChatGPT conversation document is unexpectedly large"
                                .to_string(),
                        });
                    }
                    let text = res.text().await.unwrap_or_default();
                    if text.len() > 32 * 1024 * 1024 {
                        return Err(ExecutorError::UpstreamStatus {
                            status: 502,
                            message: "ChatGPT conversation document is unexpectedly large"
                                .to_string(),
                        });
                    }
                    collect_chatgpt_image_ids(&text, &mut file_ids, &mut sediment_ids);
                    file_ids.retain(|id| id != "file_upload");
                    if !file_ids.is_empty() || !sediment_ids.is_empty() {
                        break;
                    }
                    if CONTENT_POLICY_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(&text))
                        && IS_ERROR_TRUE_RE
                            .as_ref()
                            .is_some_and(|re| re.is_match(&text))
                    {
                        return Err(ExecutorError::UpstreamStatus {
                            status: 400,
                            message: "ChatGPT refused the image request (content policy)"
                                .to_string(),
                        });
                    }
                    if QUOTA_RE.as_ref().is_some_and(|re| re.is_match(&text)) {
                        return Err(ExecutorError::UpstreamStatus {
                            status: 429,
                            message: "ChatGPT account has hit its image generation quota — add another account or wait for the reset".to_string(),
                        });
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        if file_ids.is_empty() && sediment_ids.is_empty() {
            return Err(ExecutorError::UpstreamStatus {
                status: 504,
                message: "ChatGPT image generation timed out".to_string(),
            });
        }
    }

    // 4. Download generated image bytes
    for file_id in &file_ids {
        let dl_meta_url = format!("{CHATGPT_WEB_URL}/backend-api/files/{file_id}/download");
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_secs(60),
            client.get(&dl_meta_url).headers(json_hmap.clone()).send(),
        )
        .await
        {
            if res.status().is_success() {
                if let Ok(body) = res.json::<Value>().await {
                    if let Some(url) = body
                        .get("download_url")
                        .or_else(|| body.get("url"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Some((b64, mime)) =
                            download_chatgpt_image_url(&client, url, &json_hmap).await
                        {
                            return Ok(vec![json!({
                                "b64_json": b64,
                                "mime_type": mime,
                            })]);
                        }
                    }
                }
            }
        }
    }

    for sediment_id in &sediment_ids {
        let dl_meta_url = format!(
            "{CHATGPT_WEB_URL}/backend-api/conversation/{conversation_id}/attachment/{sediment_id}/download"
        );
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_secs(60),
            client.get(&dl_meta_url).headers(json_hmap.clone()).send(),
        )
        .await
        {
            if res.status().is_success() {
                if let Ok(body) = res.json::<Value>().await {
                    if let Some(url) = body
                        .get("download_url")
                        .or_else(|| body.get("url"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if let Some((b64, mime)) =
                            download_chatgpt_image_url(&client, url, &json_hmap).await
                        {
                            return Ok(vec![json!({
                                "b64_json": b64,
                                "mime_type": mime,
                            })]);
                        }
                    }
                }
            }
        }
    }

    Err(ExecutorError::UpstreamStatus {
        status: 502,
        message: "ChatGPT image generation produced no downloadable file".to_string(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_provider_exact_set() {
        for p in [
            "deepseek-web",
            "perplexity-web",
            "uc-web",
            "veoaifree-web",
            "chatgpt-web",
        ] {
            assert!(handles_provider(p), "expected {p} to be handled");
        }
        assert!(!handles_provider("openai"));
        assert!(!handles_provider("deepseek"));
        assert!(!handles_provider("chatgpt"));
    }

    #[test]
    fn deepseek_hash_v1_matches_reference_js_vectors() {
        // Captured directly from `_reference_9router/open-sse/lib/deepseek-pow-hash.js` via Node.
        assert_eq!(
            hex::encode(deepseek_hash_v1_digest(b"")),
            "e594808bc5b7151ac160c6d39a02e0a8e261ed588578403099e3561dc40c26b3"
        );

        let v1_hex = "8b75493af18a0ece542541e2e9f30ca73b5411d8610d448acee6144768c92a08";
        assert_eq!(
            hex::encode(deepseek_hash_v1_digest(b"salt123_1700000000_42")),
            v1_hex
        );
        assert_eq!(
            solve_deepseek_hash_v1(v1_hex, "salt123", 100, 1_700_000_000),
            Some(42)
        );
        assert_eq!(
            solve_deepseek_hash_v1(v1_hex, "salt123", 42, 1_700_000_000),
            None
        );

        // Multi-block (> 136 bytes) prefix
        let long_salt = "a".repeat(140);
        let v2_hex = "a7921f182d4208890459cf047f54a9c26a8ddc739a5c7a839749cb1a48e282e9";
        assert_eq!(
            hex::encode(deepseek_hash_v1_digest(
                format!("{long_salt}_1700000000_7").as_bytes()
            )),
            v2_hex
        );
        assert_eq!(
            solve_deepseek_hash_v1(v2_hex, &long_salt, 100, 1_700_000_000),
            Some(7)
        );

        // Exact 136-byte block boundary (`"x"*135 + "9"`)
        let boundary_input = format!("{}9", "x".repeat(135));
        assert_eq!(
            hex::encode(deepseek_hash_v1_digest(boundary_input.as_bytes())),
            "b48b9ab29c70e4cd28c954c5d9f8f7abc90b26f2e50e265758a3e5d60f6eff98"
        );

        // Base64 X-Ds-Pow-Response key order parity
        let challenge = DeepSeekPowChallenge {
            algorithm: "DeepSeekHashV1".into(),
            challenge: v1_hex.into(),
            salt: "salt123".into(),
            signature: "sig-xyz".into(),
            difficulty: 100,
            expire_at: 1_700_000_000,
            target_path: "/api/v0/chat/completion".into(),
        };
        let encoded = encode_deepseek_pow_response(&challenge, 42);
        let decoded = String::from_utf8(
            base64::engine::general_purpose::STANDARD
                .decode(encoded.as_bytes())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            decoded,
            r#"{"algorithm":"DeepSeekHashV1","challenge":"8b75493af18a0ece542541e2e9f30ca73b5411d8610d448acee6144768c92a08","salt":"salt123","answer":42,"signature":"sig-xyz","target_path":"/api/v0/chat/completion"}"#
        );
    }

    #[test]
    fn deepseek_sse_parser_handles_thinking_answer_citations_and_finished() {
        let mut parser = DeepSeekSseParser::new("deepseek-v4-pro-think-search");

        let e1 = parser.process_line(
            r#"data: {"v":{"response":{"message_id":99,"thinking_enabled":true,"fragments":[{"type":"THINK","content":"Step 1"}]}}}"#,
        );
        assert_eq!(e1, vec![DeepSeekStreamEvent::Reasoning("Step 1".into())]);
        assert_eq!(parser.last_message_id, Some(json!(99)));

        let e2 = parser.process_line(r#"data: {"p":"response/fragments","v":[{"type":"ANSWER","content":"Hello [citation:1]"}]}"#);
        assert_eq!(e2, vec![DeepSeekStreamEvent::Content("Hello [1]".into())]);

        let _ = parser.process_line(
            r#"data: {"p":"response/search_results","v":[{"title":"Rust","url":"https://rust-lang.org"}]}"#,
        );
        let _ = parser.process_line(
            r#"data: {"p":"response/search_results","o":"BATCH","v":[{"p":"0/cite_index","v":1}]}"#,
        );
        assert_eq!(
            parser.citations_markdown(),
            "[1]: [Rust](https://rust-lang.org)"
        );

        let e3 = parser.process_line(r#"data: {"p":"response/status","v":"FINISHED"}"#);
        assert_eq!(e3, vec![DeepSeekStreamEvent::Finished]);
        assert!(parser.saw_finished);
    }

    #[test]
    fn deepseek_tool_parser_handles_canonical_nonce_dsml_and_tag_suffix() {
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "run_bash",
                "description": "Execute command",
                "parameters": {
                    "type": "object",
                    "properties": { "command": { "type": "string" } },
                    "required": ["command"]
                }
            }
        })];
        let prompt = serialize_deepseek_tool_prompt(&tools, "n1234567");
        assert!(prompt.contains(r#""_nonce": "n1234567""#));
        assert!(prompt.contains("<｜｜DSML｜｜ parameter name=\"_nonce\""));

        // 1. Canonical <tool> with valid nonce
        let reply = r#"Checking now.
<tool>{"name":"run_bash","arguments":{"command":"ls -la"},"_nonce":"n1234567"}</tool>"#;
        let (clean, calls) = parse_deepseek_tool_calls(reply, "call", &tools, "n1234567");
        assert_eq!(clean, "Checking now.");
        let calls = calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "run_bash");
        assert_eq!(
            serde_json::from_str::<Value>(calls[0]["function"]["arguments"].as_str().unwrap())
                .unwrap(),
            json!({ "command": "ls -la" })
        );

        // 2. Wrong nonce is rejected
        let bad =
            r#"<tool>{"name":"run_bash","arguments":{"command":"rm -rf"},"_nonce":"wrong"}</tool>"#;
        let (_, bad_calls) = parse_deepseek_tool_calls(bad, "call", &tools, "n1234567");
        assert!(bad_calls.is_none());

        // 3. Tag-suffix shape <tool:run_bash>{...}</tool>
        let suffix_reply = r#"<tool:run_bash>{"command":"pwd"}</tool>"#;
        let (_, suffix_calls) = parse_deepseek_tool_calls(suffix_reply, "call", &tools, "n1234567");
        let suffix_calls = suffix_calls.unwrap();
        assert_eq!(suffix_calls[0]["function"]["name"], "run_bash");
        assert_eq!(
            serde_json::from_str::<Value>(
                suffix_calls[0]["function"]["arguments"].as_str().unwrap()
            )
            .unwrap(),
            json!({ "command": "pwd" })
        );

        // 4. Native sloppy double-pipe DSML
        let dsml_reply = "<｜｜DSML｜｜ calls>\n<｜｜DSML｜｜ invoke name=\"run_bash\">\n<｜｜DSML｜｜ parameter name=\"command\" string=\"true\">uname -a</｜｜DSML｜｜ parameter>\n<｜｜DSML｜｜ invoke>\n</｜｜DSML｜｜ calls>";
        let (_, dsml_calls) = parse_deepseek_tool_calls(dsml_reply, "call", &tools, "n1234567");
        let dsml_calls = dsml_calls.unwrap();
        assert_eq!(dsml_calls.len(), 1);
        assert_eq!(dsml_calls[0]["function"]["name"], "run_bash");
        assert_eq!(
            serde_json::from_str::<Value>(dsml_calls[0]["function"]["arguments"].as_str().unwrap())
                .unwrap(),
            json!({ "command": "uname -a" })
        );
    }

    #[test]
    fn chatgpt_sentinel_hash_and_pow_match_reference() {
        // Captured directly from `_reference_9router/open-sse/executors/chatgpt-web/sentinel.js` via Node.
        assert_eq!(sentinel_hash("seed123abc"), "02fea6bd");
        assert_eq!(sentinel_hash(""), "ab3e7c0b");
        assert_eq!(sentinel_hash("0.12345W10="), "66a6b17e");

        let prep = build_sentinel_prepare_token(CHATGPT_DEFAULT_UA);
        assert!(prep.starts_with("gAAAAAC"));

        // Easy difficulty ("ffff") solves almost immediately and satisfies the target prefix check.
        let proof = solve_sentinel_pow("test-seed", "ffff", CHATGPT_DEFAULT_UA).unwrap();
        assert!(proof.starts_with("gAAAAAB"));
        assert!(proof.ends_with("~S"));
        let encoded = &proof["gAAAAAB".len()..proof.len() - "~S".len()];
        let digest = sentinel_hash(&format!("test-seed{encoded}"));
        assert!(&digest[..4] <= "ffff");
    }

    #[test]
    fn chatgpt_delta_v1_decoder_handles_add_append_patch_and_replace() {
        let mut dec = ChatGptWebDeltaV1Decoder::new();
        let stream = concat!(
            "event: delta_encoding\n",
            "data: \"v1\"\n\n",
            "event: delta\n",
            "data: {\"p\":\"\",\"o\":\"add\",\"v\":{\"message\":{\"author\":{\"role\":\"assistant\"},\"content\":{\"content_type\":\"text\",\"parts\":[\"Hello\"]},\"metadata\":{\"is_complete\":false}}}}\n\n",
            "event: delta\n",
            "data: {\"p\":\"/message/content/parts/0\",\"o\":\"append\",\"v\":\", world\"}\n\n",
            "event: delta\n",
            "data: {\"v\":\"!\"}\n\n",
            "event: delta\n",
            "data: {\"p\":\"\",\"o\":\"patch\",\"v\":[{\"p\":\"/message/metadata/is_complete\",\"o\":\"replace\",\"v\":true}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (_, changed, done) = dec.ingest(stream).unwrap();
        assert!(changed);
        assert!(done);
        let (text, reasoning, complete) = dec.extract_assistant_text();
        assert_eq!(text, "Hello, world!");
        assert!(reasoning.is_empty());
        assert!(complete);

        // Prototype-pollution segment rejected
        assert!(dec
            .apply_delta(&json!({"p": "/__proto__/polluted", "o": "add", "v": true}))
            .is_err());
    }

    #[test]
    fn chatgpt_image_sniff_detects_png_and_gif_dimensions() {
        // Minimal 24-byte PNG header (16x32)
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&16u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        assert_eq!(sniff_image_format(&png), Some("png"));
        assert_eq!(sniff_image_dimensions(&png), Some((16, 32)));

        // Minimal 10-byte GIF89a header (640x480)
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&640u16.to_le_bytes());
        gif.extend_from_slice(&480u16.to_le_bytes());
        assert_eq!(sniff_image_format(&gif), Some("gif"));
        assert_eq!(sniff_image_dimensions(&gif), Some((640, 480)));
    }

    #[test]
    fn perplexity_session_key_and_sse_parser_match_reference() {
        let hist = vec![
            PplxTurn {
                role: "user".into(),
                content: "hello".into(),
            },
            PplxTurn {
                role: "assistant".into(),
                content: "world".into(),
            },
        ];
        // Verified directly against `_reference_9router/open-sse/executors/perplexity-web.js` via Node.
        assert_eq!(perplexity_session_key(&hist), "86b94d8c");

        let mut parser = PerplexitySseParser::new();
        let ev1 = json!({
            "backend_uuid": "be-uuid-1",
            "blocks": [
                {
                    "intended_usage": "pro_search_steps",
                    "plan_block": {
                        "steps": [{
                            "step_type": "SEARCH_WEB",
                            "search_web_content": { "queries": [{ "query": "rust 2026" }] }
                        }]
                    }
                },
                {
                    "intended_usage": "ask_text_0_markdown",
                    "markdown_block": {
                        "progress": "IN_PROGRESS",
                        "chunks": ["Rust is [1] fast"]
                    }
                }
            ]
        });
        let c1 = parser.process_event(&ev1);
        assert_eq!(
            c1,
            vec![
                PerplexityChunk::Thinking("Searching: rust 2026".into()),
                PerplexityChunk::Delta("Rust is [1] fast".into()),
            ]
        );
        assert_eq!(parser.backend_uuid.as_deref(), Some("be-uuid-1"));
        assert_eq!(
            clean_perplexity_response(&parser.full_answer, true),
            "Rust is fast"
        );

        let ev2 = json!({ "final": true, "status": "COMPLETED" });
        assert_eq!(parser.process_event(&ev2), vec![PerplexityChunk::Done]);
    }

    #[test]
    fn uc_and_veoaifree_payload_builders_match_reference() {
        let uc_img =
            build_uc_image_payload("wan-2.6-image", "a sunset", Some("1200x800"), None).unwrap();
        assert_eq!(uc_img["model_version"], "wan-2.6");
        assert_eq!(uc_img["aspect_ratio"], "3:2");
        assert_eq!(uc_img["imageWidth"], "1152");
        assert_eq!(uc_img["imageHeight"], "768");

        let uc_vid = build_uc_video_payload("sora-2", "ocean waves", Some(8), None, None).unwrap();
        assert_eq!(uc_vid["model"], "sora-2");
        assert_eq!(uc_vid["seconds"], 8);
        assert_eq!(uc_vid["num_frames"], 129);
        assert_eq!(uc_vid["aspect_ratio"], "9:16");

        assert_eq!(
            map_veo_aspect_ratio(Some("9:16"), "VIDEO_ASPECT_RATIO"),
            "VIDEO_ASPECT_RATIO_PORTRAIT"
        );
        assert_eq!(
            map_veo_aspect_ratio(Some("1:1"), "IMAGE_ASPECT_RATIO"),
            "IMAGE_ASPECT_RATIO_SQUARE"
        );
        assert_eq!(
            map_veo_aspect_ratio(None, "VIDEO_ASPECT_RATIO"),
            "VIDEO_ASPECT_RATIO_LANDSCAPE"
        );
        assert_eq!(
            extract_veo_csrf_nonce(r#"<script>var cfg = {"nonce":"deadbeef01"};</script>"#),
            Some("deadbeef01".to_string())
        );
        let form = build_veo_ajax_form_params(
            "deadbeef01",
            &[
                ("promptIMG", "cat".into()),
                ("actionType", "banan-image-generator".into()),
            ],
        );
        assert!(form.contains("action=veo_video_generator"));
        assert!(form.contains("nonce=deadbeef01"));
        assert!(form.contains("actionType=banan-image-generator"));
    }

    #[test]
    fn deepseek_prompt_and_token_helpers() {
        let creds = Credentials {
            api_key: Some(crate::secret::Secret::new(r#"{"value":"tok-wrapped-123"}"#)),
            ..Default::default()
        };
        assert_eq!(
            extract_deepseek_user_token(&creds).as_deref(),
            Some("tok-wrapped-123")
        );

        let msgs = vec![
            json!({"role": "system", "content": "Be terse."}),
            json!({"role": "user", "content": "First turn"}),
            json!({"role": "assistant", "content": "First reply", "tool_calls": [{"id": "c1", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "fn main() {}"}),
        ];
        let prompt = messages_to_deepseek_prompt(&msgs, 0);
        assert!(prompt.contains("Be terse."));
        assert!(prompt.contains("User: First turn"));
        assert!(prompt.contains("Assistant: First reply"));
        assert!(prompt.contains("Tool result (read_file) fn main() {}"));

        let tool_prompt = build_deepseek_tool_conversation_prompt(&msgs, "TOOL_CONTRACT");
        assert!(tool_prompt.contains("TOOL_CONTRACT"));
        assert!(tool_prompt.contains(
            "<tool>{\"name\": \"read_file\", \"arguments\": {\"path\":\"a.rs\"}}</tool>"
        ));
        assert!(tool_prompt.contains("Continue the task using the tool results above."));

        let tools = vec![json!({"type": "function", "function": {"name": "read_file"}})];
        assert!(has_malformed_deepseek_tool_intent(
            r#"{"name":"read_file","arguments":{"path":"a.rs"}}"#,
            &tools
        ));
        assert!(has_malformed_deepseek_tool_markup("<tool_call>bad"));
        assert!(!has_malformed_deepseek_tool_intent(
            "Just a plain answer.",
            &tools
        ));
    }

    #[test]
    fn chatgpt_storage_attachments_image_ids_and_tool_mode() {
        // Bare token -> __Secure-next-auth.session-token
        let c1 = Credentials {
            api_key: Some(crate::secret::Secret::new("eyJhbGciOiJkaXIifQ.abc.def")),
            ..Default::default()
        };
        let cookies = read_chatgpt_storage_cookies(&c1).unwrap();
        assert_eq!(cookies.len(), 1);
        assert_eq!(cookies[0].name, "__Secure-next-auth.session-token");

        // Foreign domain rejected
        let c_bad = Credentials {
            api_key: Some(crate::secret::Secret::new(
                r#"{"cookies":[{"name":"a","value":"b","domain":".evil.example"}],"origins":[]}"#,
            )),
            ..Default::default()
        };
        assert!(read_chatgpt_storage_cookies(&c_bad).is_err());

        // PNG data URL attachment passes sniffing; mismatched declared MIME fails
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        png.extend_from_slice(&[0, 0, 0, 13, b'I', b'H', b'D', b'R']);
        png.extend_from_slice(&100u32.to_be_bytes());
        png.extend_from_slice(&200u32.to_be_bytes());
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let ok_msgs = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{png_b64}")}}]
        })];
        let resolved = resolve_chatgpt_web_attachments(&ok_msgs).unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].mime_type, "image/png");
        assert_eq!(resolved[0].width, Some(100));
        assert_eq!(resolved[0].height, Some(200));

        let bad_mime_msgs = vec![json!({
            "role": "user",
            "content": [{"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{png_b64}")}}]
        })];
        assert!(resolve_chatgpt_web_attachments(&bad_mime_msgs).is_err());

        // picture_v2 image ID extraction
        let mut file_ids = Vec::new();
        let mut sed_ids = Vec::new();
        collect_chatgpt_image_ids(
            r#"{"asset_pointer":"file-service://file-abc123","alt":"file_00000000112233445566778899aabbcc","s":"sediment://sed_99"}"#,
            &mut file_ids,
            &mut sed_ids,
        );
        assert_eq!(
            file_ids,
            vec!["file-abc123", "file_00000000112233445566778899aabbcc"]
        );
        assert_eq!(sed_ids, vec!["sed_99"]);
    }

    #[test]
    fn perplexity_framer_query_and_model_resolution() {
        assert_eq!(
            resolve_pplx_model("pplx-sonnet", true),
            ("copilot", "claude46sonnetthinking".to_string())
        );
        assert_eq!(
            resolve_pplx_model("pplx-auto", false),
            ("concise", "pplx_pro".to_string())
        );

        let msgs = vec![
            json!({"role": "system", "content": "You are helpful."}),
            json!({"role": "user", "content": "What is Rust?"}),
        ];
        let parsed = parse_perplexity_openai_messages(&msgs);
        let q = build_perplexity_query(&parsed, None, None);
        assert!(q.contains("You are helpful."));
        assert!(q.contains("What is Rust?"));

        let req_body = build_perplexity_request_body(&q, "concise", "pplx_pro", None);
        assert_eq!(req_body["params"]["version"], "2.18");
        assert_eq!(req_body["params"]["mode"], "concise");

        let mut framer = PplxSseFramer::default();
        let evs1 = framer.feed("data: {\"text\":\"hi\"}\n\ndata: {\"fin");
        assert_eq!(evs1.len(), 1);
        assert_eq!(evs1[0]["text"], "hi");
        let evs2 = framer.feed("al\":true}\n\nevent: end_of_stream\n");
        assert_eq!(evs2.len(), 1);
        assert_eq!(evs2[0]["final"], true);
    }

    #[test]
    fn veoaifree_ssrf_blocks_private_and_allows_public_ips() {
        for blocked in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.10",
            "169.254.169.254",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_private_ip(ip), "expected {blocked} to be blocked");
        }
        for allowed in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_private_ip(ip), "expected {allowed} to be allowed");
        }
    }
}

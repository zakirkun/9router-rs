//! Pure-HTTP executors for `qoder` / `qoder-cn`, `zed`, and `xiaomi-mimo`
//! (reference:
//! - `open-sse/executors/qoder.js`
//! - `open-sse/shared/qoder/{attachments,constants,contextTier,cosy,encoding,queue,sse}.js`
//! - `open-sse/services/qoderModels.js`
//! - `open-sse/executors/zed.js` + `open-sse/shared/zedAuth.js`
//! - `open-sse/executors/xiaomi-mimo.js` + `open-sse/shared/mimoAccount.js`).

use crate::config::RuntimeConfig;
use crate::executor::default::{DefaultExecutor, ExecuteRequest, RefreshedCredentials};
use crate::executor::providers::{build_synthetic_json_response, build_synthetic_response};
use crate::executor::{ExecuteResponse, ExecutorError, HttpClients};
use crate::formats::Format;
use crate::registry;
use crate::secret::Secret;
use crate::translator::concerns::{encode_data_uri, parse_data_uri};
use crate::translator::request::{
    openai_responses::openai_to_openai_responses_request,
    openai_to_claude::openai_to_claude_request, openai_to_gemini::openai_to_gemini_request,
};
use crate::translator::response::{
    claude_to_openai::claude_to_openai_response, gemini_to_openai::gemini_to_openai_response,
    openai_responses::openai_responses_to_openai_response,
};
use crate::translator::schema::{claude_block, openai_block};
use crate::translator::{RequestCtx, StreamState};
use crate::types::Credentials;
use base64::Engine;
use bytes::Bytes;
use futures_util::StreamExt;
use indexmap::IndexMap;
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

// ─────────────────────────────────────────────────────────────────────────────
// Public Dispatch API
// ─────────────────────────────────────────────────────────────────────────────

/// True when `provider` is handled by this module (`qoder`, `qoder-cn`, `zed`, `xiaomi-mimo`).
pub fn handles_provider(provider: &str) -> bool {
    matches!(provider, "qoder" | "qoder-cn" | "zed" | "xiaomi-mimo")
}

/// Execute a request for `qoder`, `qoder-cn`, `zed`, or `xiaomi-mimo`.
pub async fn execute_provider(
    provider: &str,
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    match provider {
        "qoder" | "qoder-cn" => execute_qoder(provider, clients, cfg, req).await,
        "zed" => execute_zed(clients, cfg, req).await,
        "xiaomi-mimo" => execute_xiaomi_mimo(clients, cfg, req).await,
        other => Err(ExecutorError::Config(format!(
            "qoder_zed::execute_provider does not handle provider \"{other}\""
        ))),
    }
}

/// Provider-specific token/cache refresh hook.
///
/// - `qoder` / `qoder-cn`: evicts any cached PAT job token so the next request re-exchanges;
///   device tokens (`dt-...`) cannot refresh through OAuth (`qoder.js` L1046-1048).
/// - `zed`: evicts the cached 50-minute LLM token (`invalidate_zed_llm_token`); Zed uses a
///   long-lived RSA-decrypted `access_token` with no OAuth refresh (`zed.js` L308-311).
/// - `xiaomi-mimo`: evicts the cached Xiaomi account cookie session.
pub async fn refresh_provider_token(
    provider: &str,
    _clients: &HttpClients,
    credentials: &Credentials,
) -> Option<RefreshedCredentials> {
    match provider {
        "qoder" | "qoder-cn" => {
            invalidate_qoder_pat_cache(provider, credentials);
            None
        }
        "zed" => {
            invalidate_zed_llm_token(credentials);
            None
        }
        "xiaomi-mimo" => {
            invalidate_mimo_account_cookie_cache();
            None
        }
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared Helpers (HeaderMap conversion, relay proxy, timeouts, SSE response)
// ─────────────────────────────────────────────────────────────────────────────

fn resolve_connect_timeout(
    provider: &str,
    cfg: &RuntimeConfig,
    provider_overrides: Option<&Map<String, Value>>,
) -> Duration {
    let override_ms = provider_overrides
        .and_then(|o| o.get("connectTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0);
    if let Some(ms) = override_ms {
        return Duration::from_millis(ms);
    }
    if let Some(ms) = registry::transport(provider).and_then(|t| t.timeout_ms) {
        return Duration::from_millis(ms);
    }
    cfg.fetch_connect_timeout
}

fn to_reqwest_header_map(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(name), Ok(val)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            out.insert(name, val);
        }
    }
    out
}

fn apply_relay_proxy_headers(
    url: &str,
    headers: &mut IndexMap<String, String>,
    credentials: &Credentials,
) -> String {
    if let Some(relay_url) = credentials
        .psd_str("vercelRelayUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Ok(parsed) = url::Url::parse(url) {
            let target_origin = parsed.origin().ascii_serialization();
            let mut target_path = parsed.path().to_string();
            if let Some(q) = parsed.query() {
                target_path.push('?');
                target_path.push_str(q);
            }
            headers.insert("x-relay-target".to_string(), target_origin);
            headers.insert("x-relay-path".to_string(), target_path);
            return relay_url.to_string();
        }
    }
    url.to_string()
}

fn build_sse_response(
    status: u16,
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
) -> reqwest::Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(
        reqwest::header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    build_synthetic_response(status, &headers, reqwest::Body::wrap_stream(stream))
}

fn credentials_display_name(credentials: &Credentials) -> &str {
    credentials
        .connection
        .as_ref()
        .and_then(|c| c.get("displayName"))
        .and_then(Value::as_str)
        .or_else(|| credentials.psd_str("displayName"))
        .or(credentials.connection_name.as_deref())
        .unwrap_or("")
}

fn credentials_email(credentials: &Credentials) -> &str {
    credentials
        .connection
        .as_ref()
        .and_then(|c| c.get("email"))
        .and_then(Value::as_str)
        .or_else(|| credentials.psd_str("email"))
        .unwrap_or("")
}

fn credentials_user_id(credentials: &Credentials) -> Option<&str> {
    credentials
        .psd_str("userId")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credentials
                .connection
                .as_ref()
                .and_then(|c| c.get("userId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}...")
    } else {
        taken
    }
}

fn sha256_hex(input: &[u8]) -> String {
    hex::encode(Sha256::digest(input))
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust Crypto Primitives for Qoder COSY Signing (RFC 1321 MD5,
// FIPS 197 AES-128-CBC + PKCS#7, RSAES-PKCS1-v1_5 + SPKI DER parser)
// ─────────────────────────────────────────────────────────────────────────────

const MD5_SHIFT: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// RFC 1321 MD5 digest (pure Rust, `#![forbid(unsafe_code)]`).
pub fn md5_digest(input: &[u8]) -> [u8; 16] {
    let bit_len = (input.len() as u64).wrapping_mul(8);
    let pad_len = (56 + 64 - ((input.len() + 1) % 64)) % 64;
    let mut padded = Vec::with_capacity(input.len() + 1 + pad_len + 8);
    padded.extend_from_slice(input);
    padded.push(0x80);
    padded.resize(padded.len() + pad_len, 0u8);
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.chunks_exact(64) {
        let mut m = [0u32; 16];
        for (i, word_bytes) in chunk.chunks_exact(4).enumerate() {
            if let (Some(slot), Ok(arr)) = (m.get_mut(i), <[u8; 4]>::try_from(word_bytes)) {
                *slot = u32::from_le_bytes(arr);
            }
        }

        let mut a = a0;
        let mut b = b0;
        let mut c = c0;
        let mut d = d0;

        for i in 0..64usize {
            let (f, g) = if i < 16 {
                ((b & c) | ((!b) & d), i)
            } else if i < 32 {
                ((d & b) | ((!d) & c), (5 * i + 1) % 16)
            } else if i < 48 {
                (b ^ c ^ d, (3 * i + 5) % 16)
            } else {
                (c ^ (b | (!d)), (7 * i) % 16)
            };
            let mi = m.get(g).copied().unwrap_or(0);
            let ki = MD5_K.get(i).copied().unwrap_or(0);
            let si = MD5_SHIFT.get(i).copied().unwrap_or(0);
            let tmp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(ki).wrapping_add(mi);
            b = b.wrapping_add(sum.rotate_left(si));
            a = tmp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

/// Lowercase 32-character hex MD5 digest.
pub fn md5_hex(input: &[u8]) -> String {
    hex::encode(md5_digest(input))
}

const AES_SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const AES_RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
fn aes_xtime(x: u8) -> u8 {
    let hi = x & 0x80;
    let shifted = x << 1;
    if hi != 0 {
        shifted ^ 0x1b
    } else {
        shifted
    }
}

fn aes128_expand_key(key: &[u8; 16]) -> [[u8; 16]; 11] {
    let mut words = [[0u8; 4]; 44];
    for (word, chunk) in words.iter_mut().take(4).zip(key.chunks_exact(4)) {
        if let Ok(arr) = <[u8; 4]>::try_from(chunk) {
            *word = arr;
        }
    }
    for i in 4..44 {
        let mut temp = words[i - 1];
        if i % 4 == 0 {
            temp = [
                AES_SBOX[temp[1] as usize] ^ AES_RCON[i / 4 - 1],
                AES_SBOX[temp[2] as usize],
                AES_SBOX[temp[3] as usize],
                AES_SBOX[temp[0] as usize],
            ];
        }
        let prev = words[i - 4];
        words[i] = [
            prev[0] ^ temp[0],
            prev[1] ^ temp[1],
            prev[2] ^ temp[2],
            prev[3] ^ temp[3],
        ];
    }
    let mut round_keys = [[0u8; 16]; 11];
    for (r, rk) in round_keys.iter_mut().enumerate() {
        for w in 0..4 {
            let word = words[4 * r + w];
            rk[4 * w] = word[0];
            rk[4 * w + 1] = word[1];
            rk[4 * w + 2] = word[2];
            rk[4 * w + 3] = word[3];
        }
    }
    round_keys
}

/// FIPS 197 AES-128 single-block encryption.
pub fn aes128_encrypt_block(input: &[u8; 16], key: &[u8; 16]) -> [u8; 16] {
    let round_keys = aes128_expand_key(key);
    aes128_encrypt_block_with_rk(input, &round_keys)
}

fn aes128_encrypt_block_with_rk(input: &[u8; 16], rk: &[[u8; 16]; 11]) -> [u8; 16] {
    let mut s = *input;
    for (sb, &kb) in s.iter_mut().zip(rk[0].iter()) {
        *sb ^= kb;
    }

    for round_key in rk.iter().skip(1) {
        let is_final = std::ptr::eq(round_key, &rk[10]);
        // SubBytes
        for b in &mut s {
            *b = AES_SBOX[*b as usize];
        }
        // ShiftRows (column-major state: s[col * 4 + row])
        let tmp = s;
        s[1] = tmp[5];
        s[5] = tmp[9];
        s[9] = tmp[13];
        s[13] = tmp[1];

        s[2] = tmp[10];
        s[6] = tmp[14];
        s[10] = tmp[2];
        s[14] = tmp[6];

        s[3] = tmp[15];
        s[7] = tmp[3];
        s[11] = tmp[7];
        s[15] = tmp[11];

        // MixColumns (omitted on final round 10)
        if !is_final {
            for col in 0..4 {
                let idx = col * 4;
                let a0 = s[idx];
                let a1 = s[idx + 1];
                let a2 = s[idx + 2];
                let a3 = s[idx + 3];
                let t = a0 ^ a1 ^ a2 ^ a3;
                s[idx] = a0 ^ t ^ aes_xtime(a0 ^ a1);
                s[idx + 1] = a1 ^ t ^ aes_xtime(a1 ^ a2);
                s[idx + 2] = a2 ^ t ^ aes_xtime(a2 ^ a3);
                s[idx + 3] = a3 ^ t ^ aes_xtime(a3 ^ a0);
            }
        }

        // AddRoundKey
        for (sb, &kb) in s.iter_mut().zip(round_key.iter()) {
            *sb ^= kb;
        }
    }
    s
}

/// FIPS 197 AES-128-CBC encryption with PKCS#7 padding.
pub fn aes128_cbc_encrypt_pkcs7(plaintext: &[u8], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let rk = aes128_expand_key(key);
    let pad = 16 - (plaintext.len() % 16);
    let total_len = plaintext.len() + pad;
    let mut padded = Vec::with_capacity(total_len);
    padded.extend_from_slice(plaintext);
    padded.resize(total_len, pad as u8);

    let mut out = Vec::with_capacity(total_len);
    let mut prev = *iv;
    for chunk in padded.chunks_exact(16) {
        let mut block = [0u8; 16];
        for ((dst, &src), &pv) in block.iter_mut().zip(chunk.iter()).zip(prev.iter()) {
            *dst = src ^ pv;
        }
        let enc = aes128_encrypt_block_with_rk(&block, &rk);
        out.extend_from_slice(&enc);
        prev = enc;
    }
    out
}

/// Minimal pure-Rust arbitrary-precision unsigned integer (base 2^32, little-endian limbs)
/// used exclusively for RSA-PKCS#1 v1.5 modular exponentiation (`e = 65537`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct BigUint {
    limbs: Vec<u32>,
}

impl BigUint {
    fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    fn one() -> Self {
        Self { limbs: vec![1] }
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn is_one(&self) -> bool {
        self.limbs.len() == 1 && self.limbs.first() == Some(&1)
    }

    fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity(bytes.len().div_ceil(4));
        let mut idx = bytes.len();
        while idx > 0 {
            let start = idx.saturating_sub(4);
            let mut word = 0u32;
            for b in bytes.get(start..idx).unwrap_or(&[]) {
                word = (word << 8) | (*b as u32);
            }
            limbs.push(word);
            idx = start;
        }
        let mut out = Self { limbs };
        out.normalize();
        out
    }

    fn to_be_bytes_padded(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut pos = len;
        for &limb in &self.limbs {
            let be = limb.to_be_bytes();
            for &byte in be.iter().rev() {
                if pos == 0 {
                    return out;
                }
                pos -= 1;
                if let Some(slot) = out.get_mut(pos) {
                    *slot = byte;
                }
            }
        }
        out
    }

    fn bit_len(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 0;
        };
        (self.limbs.len() - 1) * 32 + (32 - top.leading_zeros() as usize)
    }

    fn bit(&self, idx: usize) -> bool {
        let limb_idx = idx / 32;
        let bit_idx = idx % 32;
        self.limbs
            .get(limb_idx)
            .is_some_and(|&w| ((w >> bit_idx) & 1) != 0)
    }

    fn cmp_mag(&self, other: &Self) -> Ordering {
        match self.limbs.len().cmp(&other.limbs.len()) {
            Ordering::Equal => {
                for (a, b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                    match a.cmp(b) {
                        Ordering::Equal => continue,
                        non_eq => return non_eq,
                    }
                }
                Ordering::Equal
            }
            non_eq => non_eq,
        }
    }

    fn shl(&self, bits: usize) -> Self {
        if self.is_zero() || bits == 0 {
            return self.clone();
        }
        let word_shift = bits / 32;
        let bit_shift = bits % 32;
        let mut out = vec![0u32; self.limbs.len() + word_shift + 1];
        if bit_shift == 0 {
            for (i, &w) in self.limbs.iter().enumerate() {
                if let Some(slot) = out.get_mut(i + word_shift) {
                    *slot = w;
                }
            }
        } else {
            let mut carry = 0u32;
            for (i, &w) in self.limbs.iter().enumerate() {
                let shifted = (w << bit_shift) | carry;
                carry = w >> (32 - bit_shift);
                if let Some(slot) = out.get_mut(i + word_shift) {
                    *slot = shifted;
                }
            }
            if let Some(slot) = out.get_mut(self.limbs.len() + word_shift) {
                *slot = carry;
            }
        }
        let mut res = Self { limbs: out };
        res.normalize();
        res
    }

    fn shr1_assign(&mut self) {
        let mut carry = 0u32;
        for w in self.limbs.iter_mut().rev() {
            let next_carry = *w & 1;
            *w = (*w >> 1) | (carry << 31);
            carry = next_carry;
        }
        self.normalize();
    }

    fn sub_assign(&mut self, rhs: &Self) {
        let mut borrow = 0u64;
        for (i, slot) in self.limbs.iter_mut().enumerate() {
            let a = *slot as u64;
            let b = rhs.limbs.get(i).copied().unwrap_or(0) as u64;
            let sub = b + borrow;
            if a >= sub {
                *slot = (a - sub) as u32;
                borrow = 0;
            } else {
                *slot = ((1u64 << 32) + a - sub) as u32;
                borrow = 1;
            }
        }
        self.normalize();
    }

    fn mul(a: &Self, b: &Self) -> Self {
        if a.is_zero() || b.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u32; a.limbs.len() + b.limbs.len()];
        for (i, &ai) in a.limbs.iter().enumerate() {
            let mut carry = 0u64;
            let ai64 = ai as u64;
            for (j, &bj) in b.limbs.iter().enumerate() {
                let cur = out.get(i + j).copied().unwrap_or(0) as u64;
                let prod = ai64 * (bj as u64) + cur + carry;
                if let Some(slot) = out.get_mut(i + j) {
                    *slot = prod as u32;
                }
                carry = prod >> 32;
            }
            if let Some(slot) = out.get_mut(i + b.limbs.len()) {
                *slot = carry as u32;
            }
        }
        let mut res = Self { limbs: out };
        res.normalize();
        res
    }

    fn rem(a: &Self, m: &Self) -> Self {
        if m.is_zero() || a.cmp_mag(m).is_lt() {
            return a.clone();
        }
        let a_bits = a.bit_len();
        let m_bits = m.bit_len();
        let shift = a_bits.saturating_sub(m_bits);
        let mut r = a.clone();
        let mut shifted = m.shl(shift);
        for _ in 0..=shift {
            if !r.cmp_mag(&shifted).is_lt() {
                r.sub_assign(&shifted);
            }
            shifted.shr1_assign();
        }
        r
    }

    fn mod_pow(base: &Self, exp: &Self, modulus: &Self) -> Self {
        if modulus.is_zero() || modulus.is_one() {
            return Self::zero();
        }
        let mut result = Self::one();
        let mut b = Self::rem(base, modulus);
        let bits = exp.bit_len();
        for bit_idx in 0..bits {
            if exp.bit(bit_idx) {
                let prod = Self::mul(&result, &b);
                result = Self::rem(&prod, modulus);
            }
            if bit_idx + 1 < bits {
                let sq = Self::mul(&b, &b);
                b = Self::rem(&sq, modulus);
            }
        }
        result
    }
}

/// Parse one ASN.1 DER TLV `(tag, value_slice, rest_slice)`.
fn parse_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let &tag = input.first()?;
    let &len_byte = input.get(1)?;
    let (len, hdr_len) = if (len_byte & 0x80) == 0 {
        (len_byte as usize, 2usize)
    } else {
        let count = (len_byte & 0x7f) as usize;
        if count == 0 || count > 4 {
            return None;
        }
        let len_bytes = input.get(2..2 + count)?;
        let mut len = 0usize;
        for &b in len_bytes {
            len = len.checked_shl(8)?.checked_add(b as usize)?;
        }
        (len, 2 + count)
    };
    let end = hdr_len.checked_add(len)?;
    let val = input.get(hdr_len..end)?;
    let rest = input.get(end..)?;
    Some((tag, val, rest))
}

#[derive(Clone, Debug)]
struct RsaPublicKey {
    modulus: BigUint,
    exponent: BigUint,
    modulus_len: usize,
}

fn parse_rsa_spki_pem(pem: &str) -> Option<RsaPublicKey> {
    let b64: String = pem
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
    // SubjectPublicKeyInfo ::= SEQUENCE { algorithm AlgorithmIdentifier, subjectPublicKey BIT STRING }
    let (tag, spki_body, _) = parse_der_tlv(&der)?;
    if tag != 0x30 {
        return None;
    }
    let (alg_tag, _alg_val, after_alg) = parse_der_tlv(spki_body)?;
    if alg_tag != 0x30 {
        return None;
    }
    let (bs_tag, bs_val, _) = parse_der_tlv(after_alg)?;
    if bs_tag != 0x03 || bs_val.first() != Some(&0x00) {
        return None;
    }
    let pkcs1_der = bs_val.get(1..)?;
    // RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }
    let (seq_tag, seq_body, _) = parse_der_tlv(pkcs1_der)?;
    if seq_tag != 0x30 {
        return None;
    }
    let (n_tag, n_raw, after_n) = parse_der_tlv(seq_body)?;
    let (e_tag, e_raw, _) = parse_der_tlv(after_n)?;
    if n_tag != 0x02 || e_tag != 0x02 {
        return None;
    }
    // Strip leading ASN.1 sign-extension zero byte(s).
    let n_trimmed = match n_raw.iter().position(|&b| b != 0) {
        Some(idx) => n_raw.get(idx..).unwrap_or(n_raw),
        None => return None,
    };
    let e_trimmed = match e_raw.iter().position(|&b| b != 0) {
        Some(idx) => e_raw.get(idx..).unwrap_or(e_raw),
        None => return None,
    };
    let modulus = BigUint::from_be_bytes(n_trimmed);
    let exponent = BigUint::from_be_bytes(e_trimmed);
    if modulus.is_zero() || exponent.is_zero() {
        return None;
    }
    Some(RsaPublicKey {
        modulus,
        exponent,
        modulus_len: n_trimmed.len(),
    })
}

/// RSAES-PKCS1-v1_5 encryption (RFC 8017 §7.2.1) with caller-supplied non-zero padding bytes
/// (deterministic entry point for tests).
fn rsa_pkcs1_v15_encrypt_with_ps(
    key: &RsaPublicKey,
    plaintext: &[u8],
    ps: &[u8],
) -> Result<Vec<u8>, String> {
    let k = key.modulus_len;
    if k < 11 || plaintext.len() > k - 11 {
        return Err("rsa: message too long for modulus".to_string());
    }
    let ps_len = k - plaintext.len() - 3;
    if ps.len() != ps_len || ps.contains(&0) {
        return Err("rsa: invalid PKCS#1 v1.5 padding string".to_string());
    }
    let mut em = Vec::with_capacity(k);
    em.push(0x00);
    em.push(0x02);
    em.extend_from_slice(ps);
    em.push(0x00);
    em.extend_from_slice(plaintext);

    let m = BigUint::from_be_bytes(&em);
    let c = BigUint::mod_pow(&m, &key.exponent, &key.modulus);
    Ok(c.to_be_bytes_padded(k))
}

fn rsa_pkcs1_v15_encrypt(key: &RsaPublicKey, plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let k = key.modulus_len;
    if k < 11 || plaintext.len() > k - 11 {
        return Err("rsa: message too long for modulus".to_string());
    }
    let ps_len = k - plaintext.len() - 3;
    let mut ps = Vec::with_capacity(ps_len);
    let mut rng = rand::rng();
    while ps.len() < ps_len {
        let mut buf = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rng, &mut buf);
        for b in buf {
            if b != 0 && ps.len() < ps_len {
                ps.push(b);
            }
        }
    }
    rsa_pkcs1_v15_encrypt_with_ps(key, plaintext, &ps)
}

// ─────────────────────────────────────────────────────────────────────────────
// Qoder & Qoder CN (`open-sse/executors/qoder.js` + `shared/qoder/*.js`
// + `services/qoderModels.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const QODER_REGION_INTL: &str = "intl";
pub const QODER_REGION_CN: &str = "cn";

const QODER_INTL_CHAT_BASE: &str = "https://api3.qoder.sh";
const QODER_INTL_CHAT_BASE_ALT: &str = "https://api2.qoder.sh";
const QODER_INTL_OPENAPI_BASE: &str = "https://openapi.qoder.sh";

const QODER_CN_CHAT_BASE: &str = "https://gateway.qoder.com.cn";
const QODER_CN_OPENAPI_BASE: &str = "https://openapi.qoder.com.cn";

pub const QODER_CHAT_SIG_PATH: &str = "/api/v2/service/pro/sse/agent_chat_generation";
pub const QODER_IMAGE_UPLOAD_SIG_PATH: &str = "/api/v2/image/upload";

pub const QODER_MAX_PAYLOAD_BYTES: usize = 6 * 1024 * 1024;
pub const QODER_INLINE_FALLBACK_MAX_BYTES: usize = 512 * 1024;
const QODER_MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

pub const QODER_CONTEXT_TIER_HEADROOM: f64 = 0.15;
pub const QODER_CONTEXT_TIER_ENV: &str = "QODER_CONTEXT_TIER";

pub const QODER_IDE_VERSION: &str = "1.0.0";
pub const QODER_CLIENT_TYPE: &str = "5";
pub const QODER_DATA_POLICY: &str = "disagree";
pub const QODER_LOGIN_VERSION: &str = "v2";
pub const QODER_MACHINE_OS: &str = "x86_64_windows";
pub const QODER_MACHINE_TYPE: &str = "5";

pub const QODER_QUEUE_CODE: &str = "10605";
pub const QODER_MODEL_QUEUE_MAX_WAIT_ENV: &str = "QODER_MODEL_QUEUE_MAX_WAIT_MS";
const QODER_QUEUE_DEFAULT_MAX_WAIT_MS: u64 = 600_000;
const QODER_QUEUE_DEFAULT_RETRY_MS: u64 = 30_000;
const QODER_QUEUE_MIN_RETRY_MS: u64 = 15_000;
const QODER_QUEUE_MAX_RETRY_MS: u64 = 60_000;
const QODER_QUEUE_STATUS_HINT_FLOOR_MS: u64 = 30_000;

const QODER_CATALOG_TIMEOUT_SECS: u64 = 15;
const QODER_CATALOG_TTL_MS: i64 = 60 * 60 * 1000;
const QODER_PAT_REFRESH_BUFFER_MS: i64 = 5 * 60 * 1000;
const QODER_PAT_DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;
const SSE_DONE: &str = "data: [DONE]\n\n";

/// RSA public key for COSY encryption (extracted from Qoder IDE v0.9, `constants.js`).
pub const QODER_RSA_PUBLIC_KEY: &str = "-----BEGIN PUBLIC KEY-----\n\
MIGfMA0GCSqGSIb3DQEBAQUAA4GNADCBiQKBgQDA8iMH5c02LilrsERw9t6Pv5Nc\n\
4k6Pz1EaDicBMpdpxKduSZu5OANqUq8er4GM95omAGIOPOh+Nx0spthYA2BqGz+l\n\
6HRkPJ7S236FZz73In/KVuLnwI8JJ2CbuJap8kvheCCZpmAWpb/cPx/3Vr/J6I17\n\
XcW+ML9FoCI6AOvOzwIDAQAB\n\
-----END PUBLIC KEY-----";

static QODER_PARSED_RSA_KEY: LazyLock<Option<RsaPublicKey>> =
    LazyLock::new(|| parse_rsa_spki_pem(QODER_RSA_PUBLIC_KEY));

pub fn qoder_region_of(provider_id: &str) -> &'static str {
    if provider_id == "qoder-cn" {
        QODER_REGION_CN
    } else {
        QODER_REGION_INTL
    }
}

fn qoder_openapi_base(region: &str) -> &'static str {
    if region == QODER_REGION_CN {
        QODER_CN_OPENAPI_BASE
    } else {
        QODER_INTL_OPENAPI_BASE
    }
}

/// Resolve the inference host for a Qoder credential & region (`qoderInferenceBase`).
pub fn qoder_inference_base(credentials: &Credentials, region: &str) -> &'static str {
    if region == QODER_REGION_CN {
        return QODER_CN_CHAT_BASE;
    }
    let raw = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str());
    let access = credentials.access_token_str().unwrap_or("");
    if let Some(r) = raw {
        if !r.starts_with("pt-") && (r.starts_with("jt-") || access.starts_with("jt-")) {
            return QODER_INTL_CHAT_BASE_ALT;
        }
    }
    QODER_INTL_CHAT_BASE
}

/// Static fallback `model_config` for frontier keys (`smodel`/`cmodel`) omitted from account catalogs.
pub fn get_qoder_static_model_config(key: &str) -> Option<Value> {
    match key {
        "smodel" => Some(json!({
            "model": "",
            "format": "openai",
            "source": "system",
            "url": "",
            "key": "smodel",
            "display_name": "Sonus",
            "is_vl": true,
            "is_reasoning": true,
            "max_input_tokens": 180000
        })),
        "cmodel" => Some(json!({
            "model": "",
            "format": "openai",
            "source": "system",
            "url": "",
            "key": "cmodel",
            "display_name": "Cantus",
            "is_vl": true,
            "is_reasoning": true,
            "max_input_tokens": 180000
        })),
        _ => None,
    }
}

// ── Qoder WAF body encoding (`encoding.js`) ──────────────────────────────────

const QODER_STD_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const QODER_CUSTOM_ALPHABET: &[u8; 64] =
    b"_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!";

static QODER_S2C: LazyLock<[i16; 128]> = LazyLock::new(|| {
    let mut table = [-1i16; 128];
    for (&std_b, &custom_b) in QODER_STD_ALPHABET.iter().zip(QODER_CUSTOM_ALPHABET.iter()) {
        if let Some(slot) = table.get_mut(std_b as usize) {
            *slot = custom_b as i16;
        }
    }
    table[b'=' as usize] = b'$' as i16;
    table
});

/// Encode plaintext bytes using Qoder's WAF-bypass scheme (`qoderEncodeBody`).
pub fn qoder_encode_body(plaintext: &[u8]) -> String {
    let std = base64::engine::general_purpose::STANDARD.encode(plaintext);
    let bytes = std.as_bytes();
    let n = bytes.len();
    let a = n / 3;

    let mut rearranged = Vec::with_capacity(n);
    rearranged.extend_from_slice(bytes.get(n - a..).unwrap_or(&[]));
    rearranged.extend_from_slice(bytes.get(a..n - a).unwrap_or(&[]));
    rearranged.extend_from_slice(bytes.get(..a).unwrap_or(&[]));

    let table = &*QODER_S2C;
    let mut out = String::with_capacity(n);
    for b in rearranged {
        let mapped = if (b as usize) < 128 && table[b as usize] >= 0 {
            table[b as usize] as u8
        } else {
            b
        };
        out.push(mapped as char);
    }
    out
}

// ── Qoder COSY Signing (`cosy.js`) ───────────────────────────────────────────

/// COSY signing identity inputs (`creds` parameter of `buildCosyHeaders`).
#[derive(Debug, Clone)]
pub struct CosyCreds<'a> {
    pub user_id: &'a str,
    pub auth_token: &'a str,
    pub name: &'a str,
    pub email: &'a str,
    pub machine_id: &'a str,
}

/// Deterministic UUID-shaped machine id derived from `seed` (`deriveMachineId`).
pub fn derive_machine_id(seed: &str) -> String {
    if seed.is_empty() {
        return uuid::Uuid::new_v4().to_string();
    }
    let h = sha256_hex(format!("qoder-machine\0{seed}").as_bytes());
    let p0 = h.get(0..8).unwrap_or("00000000");
    let p1 = h.get(8..12).unwrap_or("0000");
    let p2 = h.get(13..16).unwrap_or("000");
    let p3 = h.get(17..20).unwrap_or("000");
    let p4 = h.get(20..32).unwrap_or("000000000000");
    format!("{p0}-{p1}-5{p2}-a{p3}-{p4}")
}

/// Strip leading `"/algo"` prefix from a URL pathname (`computeSigPath`).
pub fn compute_cosy_sig_path(request_url: &str) -> String {
    let Ok(parsed) = url::Url::parse(request_url) else {
        return String::new();
    };
    let pathname = parsed.path();
    pathname
        .strip_prefix("/algo")
        .unwrap_or(pathname)
        .to_string()
}

/// Compute the COSY MD5 authorization signature (`computeCosySignature`).
pub fn compute_cosy_signature(
    payload_b64: &str,
    cosy_key: &str,
    timestamp: &str,
    body: &[u8],
    sig_path: &str,
) -> String {
    let total =
        payload_b64.len() + cosy_key.len() + timestamp.len() + body.len() + sig_path.len() + 4;
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(payload_b64.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(cosy_key.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(timestamp.as_bytes());
    buf.push(b'\n');
    buf.extend_from_slice(body);
    buf.push(b'\n');
    buf.extend_from_slice(sig_path.as_bytes());
    md5_hex(&buf)
}

fn aes_encrypt_cbc_base64(plaintext: &str, key_str: &str) -> Result<String, String> {
    let key_bytes: [u8; 16] = key_str
        .as_bytes()
        .try_into()
        .map_err(|_| format!("aes key must be 16 bytes, got {}", key_str.len()))?;
    let encrypted = aes128_cbc_encrypt_pkcs7(plaintext.as_bytes(), &key_bytes, &key_bytes);
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

fn rsa_encrypt_qoder_base64(data: &[u8]) -> Result<String, String> {
    let key = QODER_PARSED_RSA_KEY
        .as_ref()
        .ok_or_else(|| "cosy: failed to parse Qoder RSA public key".to_string())?;
    let encrypted = rsa_pkcs1_v15_encrypt(key, data)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(encrypted))
}

/// Build the full `Cosy-*` header set for a single Qoder request (`buildCosyHeaders`).
pub fn build_cosy_headers(
    body: &[u8],
    request_url: &str,
    creds: &CosyCreds<'_>,
    signature_body_override: Option<&[u8]>,
) -> Result<IndexMap<String, String>, String> {
    if creds.user_id.is_empty() {
        return Err("cosy: user id is empty".to_string());
    }
    if creds.auth_token.is_empty() {
        return Err("cosy: auth token is empty".to_string());
    }

    let sig_body = signature_body_override.unwrap_or(body);

    let full_uuid = uuid::Uuid::new_v4().to_string();
    let aes_key = full_uuid.get(..16).unwrap_or("00000000-0000-00");
    let user_info = json!({
        "uid": creds.user_id,
        "security_oauth_token": creds.auth_token,
        "name": creds.name,
        "aid": "",
        "email": creds.email,
    });
    let user_info_json =
        serde_json::to_string(&user_info).map_err(|e| format!("cosy: json error: {e}"))?;
    let info_b64 = aes_encrypt_cbc_base64(&user_info_json, aes_key)?;
    let cosy_key_b64 = rsa_encrypt_qoder_base64(aes_key.as_bytes())?;

    let timestamp = chrono::Utc::now().timestamp().to_string();
    let request_id = uuid::Uuid::new_v4().to_string();
    let payload_json = serde_json::to_string(&json!({
        "version": "v1",
        "requestId": request_id,
        "info": info_b64,
        "cosyVersion": QODER_IDE_VERSION,
        "ideVersion": "",
    }))
    .map_err(|e| format!("cosy: payload json error: {e}"))?;
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(payload_json.as_bytes());

    let sig_path = compute_cosy_sig_path(request_url);
    let sig = compute_cosy_signature(&payload_b64, &cosy_key_b64, &timestamp, sig_body, &sig_path);

    let machine_id = if creds.machine_id.is_empty() {
        uuid::Uuid::new_v4().to_string()
    } else {
        creds.machine_id.to_string()
    };
    let body_hash = md5_hex(body);
    let body_length = body.len().to_string();

    let mut headers = IndexMap::new();
    headers.insert(
        "Authorization".to_string(),
        format!("Bearer COSY.{payload_b64}.{sig}"),
    );
    headers.insert("Cosy-Key".to_string(), cosy_key_b64);
    headers.insert("Cosy-User".to_string(), creds.user_id.to_string());
    headers.insert("Cosy-Date".to_string(), timestamp);
    headers.insert("Cosy-Version".to_string(), QODER_IDE_VERSION.to_string());
    headers.insert("Cosy-Machineid".to_string(), machine_id.clone());
    headers.insert("Cosy-Machinetoken".to_string(), machine_id);
    headers.insert(
        "Cosy-Machinetype".to_string(),
        QODER_MACHINE_TYPE.to_string(),
    );
    headers.insert("Cosy-Machineos".to_string(), QODER_MACHINE_OS.to_string());
    headers.insert("Cosy-Clienttype".to_string(), QODER_CLIENT_TYPE.to_string());
    headers.insert("Cosy-Clientip".to_string(), "127.0.0.1".to_string());
    headers.insert("Cosy-Bodyhash".to_string(), body_hash);
    headers.insert("Cosy-Bodylength".to_string(), body_length);
    headers.insert("Cosy-Sigpath".to_string(), sig_path);
    headers.insert(
        "Cosy-Data-Policy".to_string(),
        QODER_DATA_POLICY.to_string(),
    );
    headers.insert("Cosy-Organization-Id".to_string(), String::new());
    headers.insert("Cosy-Organization-Tags".to_string(), String::new());
    headers.insert("Login-Version".to_string(), QODER_LOGIN_VERSION.to_string());
    headers.insert("X-Request-Id".to_string(), uuid::Uuid::new_v4().to_string());
    Ok(headers)
}

// ── Qoder Context Window Tiers (`contextTier.js`) ────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QoderContextTier {
    pub name: String,
    pub token_count: u64,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QoderTierChoice {
    pub tier: QoderContextTier,
    pub estimated_tokens: u64,
    pub reason: String,
}

static TIER_COUNT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\d+(?:\.\d+)?)\s*([KM])?$").ok());

/// Parse `"200K"` | `"1M"` | `"204800"` | `204800` → integer token count (0 when unparseable).
pub fn parse_tier_token_count(value: &Value) -> u64 {
    if let Some(n) = value.as_f64() {
        return if n.is_finite() && n > 0.0 {
            n.floor() as u64
        } else {
            0
        };
    }
    let Some(s) = value.as_str() else {
        return 0;
    };
    let upper = s.trim().to_ascii_uppercase();
    let Some(caps) = TIER_COUNT_RE.as_ref().and_then(|re| re.captures(&upper)) else {
        return 0;
    };
    let Some(num_str) = caps.get(1).map(|m| m.as_str()) else {
        return 0;
    };
    let Ok(base) = num_str.parse::<f64>() else {
        return 0;
    };
    let mult = match caps.get(2).map(|m| m.as_str()) {
        Some("K") => 1_000.0,
        Some("M") => 1_000_000.0,
        _ => 1.0,
    };
    let n = base * mult;
    if n.is_finite() && n > 0.0 {
        n.floor() as u64
    } else {
        0
    }
}

fn format_tier_name(entry: &Value, token_count: u64) -> String {
    for key in ["name", "label", "display_name", "displayName", "key", "id"] {
        if let Some(s) = entry
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return s.to_string();
        }
    }
    if token_count >= 1_000_000 && token_count % 1_000_000 == 0 {
        format!("{}M", token_count / 1_000_000)
    } else if token_count >= 1_000 && token_count % 1_000 == 0 {
        format!("{}K", token_count / 1_000)
    } else {
        token_count.to_string()
    }
}

/// Normalize a `model_config` into ascending sorted context tiers (`getQoderContextTiers`).
pub fn get_qoder_context_tiers(model_config: &Value) -> Vec<QoderContextTier> {
    let Some(list) = model_config
        .get("context_config")
        .or_else(|| model_config.get("contextConfig"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut by_count: HashMap<u64, QoderContextTier> = HashMap::new();
    for entry in list {
        if !entry.is_object() {
            continue;
        }
        let raw_count = entry
            .get("tokenCount")
            .or_else(|| entry.get("token_count"))
            .or_else(|| entry.get("max_input_tokens"))
            .or_else(|| entry.get("maxInputTokens"))
            .or_else(|| entry.get("contextLength"))
            .or_else(|| entry.get("context_length"));
        let token_count = raw_count.map(parse_tier_token_count).unwrap_or(0);
        if token_count == 0 {
            continue;
        }
        let is_default = entry.get("isDefault") == Some(&Value::Bool(true))
            || entry.get("is_default") == Some(&Value::Bool(true))
            || entry.get("default") == Some(&Value::Bool(true));
        let prev_default = by_count.get(&token_count).is_some_and(|p| p.is_default);
        by_count.insert(
            token_count,
            QoderContextTier {
                name: format_tier_name(entry, token_count),
                token_count,
                is_default: prev_default || is_default,
            },
        );
    }
    let mut tiers: Vec<QoderContextTier> = by_count.into_values().collect();
    tiers.sort_by_key(|t| t.token_count);
    tiers
}

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x1100..=0x11FF
            | 0x2E80..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Estimate prompt size in tokens (CJK ~1 token/char, rest ~4 UTF-16 code units/token).
pub fn estimate_qoder_prompt_tokens(system: &str, messages: &[Value], tools: &[Value]) -> u64 {
    let serialized = match serde_json::to_string(&json!({
        "system": system,
        "messages": messages,
        "tools": tools,
    })) {
        Ok(s) => s,
        Err(_) => return 0,
    };
    let mut cjk = 0usize;
    let mut utf16_len = 0usize;
    for ch in serialized.chars() {
        utf16_len += ch.len_utf16();
        if is_cjk_char(ch) {
            cjk += 1;
        }
    }
    let non_cjk = utf16_len.saturating_sub(cjk);
    ((cjk as f64) + (non_cjk as f64) / 4.0).ceil() as u64
}

fn find_named_tier<'a>(tiers: &'a [QoderContextTier], name: &str) -> Option<&'a QoderContextTier> {
    let wanted: String = name
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    let as_count = parse_tier_token_count(&Value::String(wanted.clone()));
    tiers.iter().find(|t| {
        let tn: String = t
            .name
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_uppercase();
        tn == wanted || (as_count > 0 && t.token_count == as_count)
    })
}

/// Decide which context-window tier (`200K`/`400K`/`1M`) a Qoder request should use.
pub fn resolve_qoder_context_tier(
    model_config: &Value,
    system: &str,
    messages: &[Value],
    tools: &[Value],
    preference: Option<&str>,
    headroom_opt: Option<f64>,
) -> Option<QoderTierChoice> {
    let tiers = get_qoder_context_tiers(model_config);
    let largest = tiers.last()?;
    let default_tier = tiers
        .iter()
        .find(|t| t.is_default)
        .or_else(|| tiers.first())?;

    let mode = preference
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("auto");
    let estimated_tokens = estimate_qoder_prompt_tokens(system, messages, tools);
    let headroom = headroom_opt.unwrap_or(QODER_CONTEXT_TIER_HEADROOM);
    let need = ((estimated_tokens as f64) * (1.0 + headroom)).ceil() as u64;

    if mode.eq_ignore_ascii_case("max") {
        return Some(QoderTierChoice {
            tier: largest.clone(),
            estimated_tokens,
            reason: "forced:max".to_string(),
        });
    }
    if mode.eq_ignore_ascii_case("default") {
        return Some(QoderTierChoice {
            tier: default_tier.clone(),
            estimated_tokens,
            reason: "forced:default".to_string(),
        });
    }
    if !mode.eq_ignore_ascii_case("auto") {
        if let Some(named) = find_named_tier(&tiers, mode) {
            return Some(QoderTierChoice {
                tier: named.clone(),
                estimated_tokens,
                reason: format!("forced:{}", named.name),
            });
        }
    }

    let current_max = model_config
        .get("max_input_tokens")
        .or_else(|| model_config.get("maxInputTokens"))
        .map(parse_tier_token_count)
        .unwrap_or(0);
    let current_limit = if current_max > 0 {
        current_max
    } else {
        default_tier.token_count
    };
    if need <= current_limit {
        return None;
    }

    let fits = tiers
        .iter()
        .find(|t| t.token_count >= need && t.token_count > current_limit);
    let chosen = fits.unwrap_or(largest);
    if chosen.token_count <= current_limit {
        return None;
    }
    Some(QoderTierChoice {
        tier: chosen.clone(),
        estimated_tokens,
        reason: if fits.is_some() {
            "auto:fits".to_string()
        } else {
            "auto:largest".to_string()
        },
    })
}

/// Mirror the chosen context tier into `parameters`, `chat_context.extra.ideModelConfigOverride`,
/// and `model_config` (`applyQoderContextTier`).
pub fn apply_qoder_context_tier(payload: &mut Value, tier: &QoderContextTier) {
    if tier.token_count == 0 {
        return;
    }
    let Some(obj) = payload.as_object_mut() else {
        return;
    };
    let params = obj
        .entry("parameters".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(pobj) = params.as_object_mut() {
        pobj.insert("context_length".to_string(), json!(tier.token_count));
    }

    let chat_ctx = obj
        .entry("chat_context".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(cobj) = chat_ctx.as_object_mut() {
        let extra = cobj
            .entry("extra".to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(eobj) = extra.as_object_mut() {
            let override_obj = eobj
                .entry("ideModelConfigOverride".to_string())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(oobj) = override_obj.as_object_mut() {
                oobj.insert("max_input_tokens".to_string(), json!(tier.token_count));
            }
        }
    }

    if let Some(mc) = obj.get_mut("model_config").and_then(Value::as_object_mut) {
        mc.insert("max_input_tokens".to_string(), json!(tier.token_count));
    }
}

// ── Qoder Attachment Upload & Rewrite (`attachments.js`) ─────────────────────

static DATA_URI_INLINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"data:[^;]+;base64,[A-Za-z0-9+/=\s]+").ok());

fn mime_ext(mime: &str) -> &'static str {
    let m = mime.to_ascii_lowercase();
    if m.contains("png") {
        "png"
    } else if m.contains("jpeg") || m.contains("jpg") {
        "jpg"
    } else if m.contains("gif") {
        "gif"
    } else if m.contains("webp") {
        "webp"
    } else if m.contains("bmp") {
        "bmp"
    } else if m.contains("pdf") {
        "pdf"
    } else {
        "bin"
    }
}

fn decoded_base64_bytes(b64: &str) -> usize {
    let compact_len = b64.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    (compact_len * 3) / 4
}

fn attachment_stub_text(
    name: Option<&str>,
    mime: Option<&str>,
    bytes: Option<usize>,
    reason: &str,
) -> String {
    let label = name
        .filter(|s| !s.is_empty())
        .or_else(|| mime.filter(|s| !s.is_empty()))
        .unwrap_or("attachment");
    let size = match bytes {
        Some(n) if n > 0 => format!(", {n} bytes"),
        _ => String::new(),
    };
    format!("[file omitted: {label}{size} — {reason}]")
}

/// Build a `multipart/form-data` payload for Qoder's `/algo/api/v2/image/upload`.
pub fn build_qoder_multipart_file(
    bytes: &[u8],
    field_name: &str,
    file_name: Option<&str>,
    media_type: &str,
) -> (String, Vec<u8>) {
    let ts = chrono::Utc::now().timestamp_millis() as u64;
    let rand_tail: u64 = rand::Rng::random(&mut rand::rng());
    let boundary = format!("----9routerQoder{ts:x}{rand_tail:x}");
    let fallback_name = format!("upload.{}", mime_ext(media_type));
    let filename = file_name.unwrap_or(&fallback_name);
    let ct = if media_type.is_empty() {
        "application/octet-stream"
    } else {
        media_type
    };
    let head = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"{field_name}\"; filename=\"{filename}\"\r\nContent-Type: {ct}\r\n\r\n"
    );
    let tail = format!("\r\n--{boundary}--\r\n");
    let mut body = Vec::with_capacity(head.len() + bytes.len() + tail.len());
    body.extend_from_slice(head.as_bytes());
    body.extend_from_slice(bytes);
    body.extend_from_slice(tail.as_bytes());
    (boundary, body)
}

fn extract_url_from_upload_response(json: &Value) -> Option<String> {
    let obj = json.as_object()?;
    let result = obj.get("result").and_then(Value::as_object).unwrap_or(obj);
    for container in [result, obj] {
        for key in ["imageUrls", "image_urls"] {
            if let Some(first) = container
                .get(key)
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(first.to_string());
            }
        }
    }
    for key in [
        "imageUrl",
        "image_url",
        "url",
        "ossUrl",
        "oss_url",
        "originalUrl",
        "originUrl",
        "link",
        "image",
    ] {
        if let Some(v) = result
            .get(key)
            .or_else(|| obj.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(v.to_string());
        }
    }
    if let Some(body_str) = obj.get("body").and_then(Value::as_str) {
        if let Ok(nested) = serde_json::from_str::<Value>(body_str) {
            return extract_url_from_upload_response(&nested);
        }
    }
    None
}

async fn upload_qoder_image_http(
    clients: &HttpClients,
    buffer: &[u8],
    media_type: &str,
    credentials: &Credentials,
    region: &str,
) -> Result<String, String> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let base = qoder_inference_base(credentials, region);
    let url = format!("{base}/algo{QODER_IMAGE_UPLOAD_SIG_PATH}?request_id={request_id}");
    let fname = format!("image.{}", mime_ext(media_type));
    let ct = if media_type.is_empty() {
        "application/octet-stream"
    } else {
        media_type
    };
    let (boundary, body) = build_qoder_multipart_file(buffer, "file", Some(&fname), ct);
    let user_id = credentials_user_id(credentials).unwrap_or("");
    let auth_token = credentials.access_token_str().unwrap_or("");
    let machine_id = credentials.psd_str("machineId").unwrap_or("");
    let sig_len = body.len().to_string();
    let cosy = build_cosy_headers(
        &body,
        &url,
        &CosyCreds {
            user_id,
            auth_token,
            name: credentials_display_name(credentials),
            email: credentials_email(credentials),
            machine_id,
        },
        Some(sig_len.as_bytes()),
    )?;

    let mut headers = cosy;
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert(
        "Content-Type".to_string(),
        format!("multipart/form-data; boundary={boundary}"),
    );
    headers.insert("Content-Length".to_string(), body.len().to_string());
    headers.insert(
        "AI-CLIENT-TIMESTAMP".to_string(),
        chrono::Utc::now().timestamp().to_string(),
    );
    headers.insert("Accept-Encoding".to_string(), "identity".to_string());

    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let client = clients.client_for(&dispatch_url, Some(credentials))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .put(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
            .body(body)
            .send(),
    )
    .await
    .map_err(|_| "image upload timed out".to_string())?
    .map_err(|e| e.to_string())?;

    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let txt = resp.text().await.unwrap_or_default();
        return Err(if txt.is_empty() {
            format!("HTTP {st}")
        } else {
            format!("HTTP {st}: {}", truncate_chars(&txt, 180))
        });
    }
    let json: Value = resp
        .json()
        .await
        .map_err(|_| "upload response not valid json".to_string())?;
    extract_url_from_upload_response(&json).ok_or_else(|| "upload response missing url".to_string())
}

enum UploadOutcome {
    Url(String),
    KeepInline,
    Stub(usize),
}

async fn upload_qoder_image_data(
    clients: &HttpClients,
    base64_data: &str,
    media_type: &str,
    credentials: &Credentials,
    region: &str,
    cache: &mut HashMap<String, String>,
) -> UploadOutcome {
    let compact: String = base64_data
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if compact.is_empty() {
        return UploadOutcome::Stub(0);
    }
    let bytes_est = decoded_base64_bytes(&compact);
    if bytes_est > QODER_MAX_IMAGE_BYTES {
        tracing::warn!(
            provider = "qoder",
            bytes = bytes_est,
            "image exceeds upload cap, stubbing"
        );
        return UploadOutcome::Stub(bytes_est);
    }
    let Ok(buffer) = base64::engine::general_purpose::STANDARD.decode(&compact) else {
        return UploadOutcome::Stub(bytes_est);
    };
    let digest = sha256_hex(&buffer);
    if let Some(existing) = cache.get(&digest) {
        return UploadOutcome::Url(existing.clone());
    }
    match upload_qoder_image_http(clients, &buffer, media_type, credentials, region).await {
        Ok(url) if !url.is_empty() => {
            cache.insert(digest, url.clone());
            UploadOutcome::Url(url)
        }
        Ok(_) => {
            if bytes_est <= QODER_INLINE_FALLBACK_MAX_BYTES {
                UploadOutcome::KeepInline
            } else {
                UploadOutcome::Stub(bytes_est)
            }
        }
        Err(err) => {
            tracing::warn!(provider = "qoder", error = %err, bytes = bytes_est, "image upload failed");
            if bytes_est <= QODER_INLINE_FALLBACK_MAX_BYTES {
                UploadOutcome::KeepInline
            } else {
                UploadOutcome::Stub(bytes_est)
            }
        }
    }
}

fn image_url_block(url: &str) -> Value {
    json!({
        "type": openai_block::IMAGE_URL,
        "image_url": { "url": url }
    })
}

fn is_image_mime(mime: &str) -> bool {
    mime.len() >= 6
        && mime
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("image/"))
}

fn replace_large_data_uris_in_text(text: &str) -> String {
    if !text.contains("data:") || text.len() <= 8192 {
        return text.to_string();
    }
    let Some(re) = DATA_URI_INLINE_RE.as_ref() else {
        return text.to_string();
    };
    re.replace_all(text, |caps: &regex::Captures<'_>| {
        let m = caps.get(0).map(|m| m.as_str()).unwrap_or("");
        let parsed = parse_data_uri(m.trim());
        let bytes = parsed
            .as_ref()
            .map(|(_, b64)| decoded_base64_bytes(b64))
            .unwrap_or(m.len());
        if bytes <= QODER_INLINE_FALLBACK_MAX_BYTES {
            m.to_string()
        } else {
            attachment_stub_text(
                None,
                parsed.as_ref().map(|(mime, _)| mime.as_str()),
                Some(bytes),
                "inlined data URI stripped from Qoder context",
            )
        }
    })
    .into_owned()
}

fn strip_remaining_data_uris(messages: &mut [Value]) {
    let re = DATA_URI_INLINE_RE.as_ref();
    for msg in messages.iter_mut() {
        let Some(mobj) = msg.as_object_mut() else {
            continue;
        };
        match mobj.get_mut("content") {
            Some(Value::String(s)) if s.contains("data:") => {
                if let Some(re) = re {
                    *s = re
                        .replace_all(s, |caps: &regex::Captures<'_>| {
                            let len = caps.get(0).map(|m| m.as_str().len()).unwrap_or(0);
                            attachment_stub_text(
                                None,
                                None,
                                Some(len),
                                "payload over Qoder size budget",
                            )
                        })
                        .into_owned();
                }
            }
            Some(Value::Array(blocks)) => {
                for block in blocks.iter_mut() {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    if btype == openai_block::IMAGE_URL {
                        let raw = block.get("image_url").and_then(|u| {
                            u.as_str().or_else(|| u.get("url").and_then(Value::as_str))
                        });
                        if raw.is_some_and(|s| s.starts_with("data:")) {
                            *block = json!({
                                "type": openai_block::TEXT,
                                "text": attachment_stub_text(Some("image"), None, None, "payload over Qoder size budget")
                            });
                            continue;
                        }
                    }
                    if let Some(text) = block
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| s.contains("data:"))
                        .map(str::to_string)
                    {
                        if let Some(re) = re {
                            let replaced = re
                                .replace_all(&text, |caps: &regex::Captures<'_>| {
                                    let len = caps.get(0).map(|m| m.as_str().len()).unwrap_or(0);
                                    attachment_stub_text(
                                        None,
                                        None,
                                        Some(len),
                                        "payload over Qoder size budget",
                                    )
                                })
                                .into_owned();
                            if let Some(bobj) = block.as_object_mut() {
                                bobj.insert("text".to_string(), Value::String(replaced));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn rewrite_qoder_block(
    block: Value,
    clients: &HttpClients,
    credentials: &Credentials,
    region: &str,
    cache: &mut HashMap<String, String>,
) -> Option<Value> {
    if !block.is_object() {
        return Some(block);
    }
    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");

    if btype == openai_block::IMAGE_URL {
        let raw = block
            .get("image_url")
            .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
            .filter(|s| !s.is_empty())?;
        if raw.starts_with("http://") || raw.starts_with("https://") {
            return Some(image_url_block(raw));
        }
        let Some((mime, b64)) = parse_data_uri(raw) else {
            return Some(json!({
                "type": openai_block::TEXT,
                "text": attachment_stub_text(Some("attachment"), None, None, "unreadable data URI")
            }));
        };
        if !is_image_mime(&mime) {
            return Some(json!({
                "type": openai_block::TEXT,
                "text": attachment_stub_text(
                    Some("file"),
                    Some(&mime),
                    Some(decoded_base64_bytes(&b64)),
                    "non-image bytes are not inlined into Qoder context"
                )
            }));
        }
        return Some(
            match upload_qoder_image_data(clients, &b64, &mime, credentials, region, cache).await {
                UploadOutcome::Url(url) => image_url_block(&url),
                UploadOutcome::KeepInline => image_url_block(raw),
                UploadOutcome::Stub(bytes) => json!({
                    "type": openai_block::TEXT,
                    "text": attachment_stub_text(Some("image"), Some(&mime), Some(bytes), "upload failed; not inlined")
                }),
            },
        );
    }

    if btype == openai_block::IMAGE || btype == claude_block::IMAGE {
        if let Some(src) = block.get("source").and_then(Value::as_object) {
            let stype = src.get("type").and_then(Value::as_str).unwrap_or("");
            if stype == "url" {
                if let Some(url) = src.get("url").and_then(Value::as_str) {
                    return Some(image_url_block(url));
                }
            }
            if stype == "base64" {
                if let Some(data) = src
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = src
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("image/png");
                    return Some(
                        match upload_qoder_image_data(
                            clients,
                            data,
                            mime,
                            credentials,
                            region,
                            cache,
                        )
                        .await
                        {
                            UploadOutcome::Url(url) => image_url_block(&url),
                            UploadOutcome::KeepInline => {
                                image_url_block(&encode_data_uri(mime, data))
                            }
                            UploadOutcome::Stub(bytes) => json!({
                                "type": openai_block::TEXT,
                                "text": attachment_stub_text(Some("image"), Some(mime), Some(bytes), "upload failed; not inlined")
                            }),
                        },
                    );
                }
            }
        }
    }

    if btype == openai_block::FILE {
        if let Some(file) = block.get("file").and_then(Value::as_object) {
            let name = file
                .get("filename")
                .or_else(|| file.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("file");
            let file_data = file.get("file_data").and_then(Value::as_str);
            let parsed = file_data.and_then(parse_data_uri);
            let b64 = parsed
                .as_ref()
                .map(|(_, b)| b.as_str())
                .or_else(|| file_data.filter(|s| !s.starts_with("data:")));
            let mime = parsed
                .as_ref()
                .map(|(m, _)| m.as_str())
                .or_else(|| file.get("format").and_then(Value::as_str))
                .unwrap_or("application/octet-stream");
            if let Some(b64_data) = b64 {
                if is_image_mime(mime) {
                    if let UploadOutcome::Url(url) =
                        upload_qoder_image_data(clients, b64_data, mime, credentials, region, cache)
                            .await
                    {
                        return Some(image_url_block(&url));
                    }
                }
            }
            return Some(json!({
                "type": openai_block::TEXT,
                "text": attachment_stub_text(
                    Some(name),
                    Some(mime),
                    Some(decoded_base64_bytes(b64.unwrap_or(""))),
                    "Qoder reads documents via its file API, not inlined bytes"
                )
            }));
        }
    }

    if btype == claude_block::DOCUMENT {
        if let Some(src) = block.get("source").and_then(Value::as_object) {
            let name = block
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("document");
            if src.get("type").and_then(Value::as_str) == Some("base64") {
                if let Some(data) = src
                    .get("data")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mime = src
                        .get("media_type")
                        .and_then(Value::as_str)
                        .unwrap_or("application/pdf");
                    if is_image_mime(mime) {
                        if let UploadOutcome::Url(url) =
                            upload_qoder_image_data(clients, data, mime, credentials, region, cache)
                                .await
                        {
                            return Some(image_url_block(&url));
                        }
                    }
                    return Some(json!({
                        "type": openai_block::TEXT,
                        "text": attachment_stub_text(
                            Some(name),
                            Some(mime),
                            Some(decoded_base64_bytes(data)),
                            "Qoder reads documents via its file API, not inlined bytes"
                        )
                    }));
                }
            }
        }
    }

    if let Some(text) = block.get("text").and_then(Value::as_str) {
        if text.contains("data:") && text.len() > 8192 {
            let replaced = replace_large_data_uris_in_text(text);
            let mut updated = block;
            if let Some(obj) = updated.as_object_mut() {
                obj.insert("text".to_string(), Value::String(replaced));
            }
            return Some(updated);
        }
    }

    Some(block)
}

async fn rewrite_qoder_message_attachments(
    messages: &mut [Value],
    clients: &HttpClients,
    credentials: &Credentials,
    region: &str,
) {
    if messages.is_empty() {
        return;
    }
    let mut cache: HashMap<String, String> = HashMap::new();
    for msg in messages.iter_mut() {
        let Some(mobj) = msg.as_object_mut() else {
            continue;
        };
        if let Some(Value::Array(imgs)) = mobj.shift_remove("images") {
            let extras: Vec<Value> = imgs
                .into_iter()
                .map(|v| {
                    let url = match v {
                        Value::String(s) => s,
                        other => other.to_string(),
                    };
                    image_url_block(&url)
                })
                .collect();
            let mut next_content = match mobj.get("content") {
                Some(Value::Array(arr)) => arr.clone(),
                Some(Value::String(s)) => vec![json!({ "type": openai_block::TEXT, "text": s })],
                _ => vec![json!({ "type": openai_block::TEXT, "text": "" })],
            };
            next_content.extend(extras);
            mobj.insert("content".to_string(), Value::Array(next_content));
        }

        let current = mobj.get("content").cloned();
        match current {
            Some(Value::String(s)) => {
                if s.contains("data:") && s.len() > 8192 {
                    mobj.insert(
                        "content".to_string(),
                        Value::String(replace_large_data_uris_in_text(&s)),
                    );
                }
            }
            Some(Value::Array(blocks)) => {
                let mut out = Vec::with_capacity(blocks.len());
                for block in blocks {
                    if let Some(next) =
                        rewrite_qoder_block(block, clients, credentials, region, &mut cache).await
                    {
                        out.push(next);
                    }
                }
                if out.is_empty() {
                    mobj.insert("content".to_string(), Value::String(String::new()));
                } else {
                    mobj.insert("content".to_string(), Value::Array(out));
                }
            }
            _ => {}
        }
    }

    let size = serde_json::to_vec(&messages).map(|v| v.len()).unwrap_or(0);
    if size > QODER_MAX_PAYLOAD_BYTES {
        tracing::warn!(
            provider = "qoder",
            bytes = size,
            "request exceeds Qoder payload budget after rewrite; stripping leftover data URIs"
        );
        strip_remaining_data_uris(messages);
    }
}

// ── Qoder PAT Exchange & Live Model Catalog (`qoderModels.js`) ───────────────

#[derive(Debug, Clone)]
struct QoderPatEntry {
    access_token: String,
    user_id: String,
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
struct QoderCatalogEntry {
    expires_at_ms: i64,
    raw_configs: HashMap<String, Value>,
}

static QODER_PAT_CACHE: LazyLock<Mutex<HashMap<String, QoderPatEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static QODER_CATALOG_CACHE: LazyLock<Mutex<HashMap<String, QoderCatalogEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static QODER_CATALOG_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn is_qoder_pat(token: Option<&str>) -> bool {
    token.is_some_and(|t| t.starts_with("pt-"))
}

pub fn clear_qoder_catalog() {
    if let Ok(mut g) = QODER_CATALOG_CACHE.lock() {
        g.clear();
    }
}

fn invalidate_qoder_pat_cache(provider: &str, credentials: &Credentials) {
    let raw = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str());
    if let Some(pat) = raw.filter(|t| t.starts_with("pt-")) {
        let region = qoder_region_of(provider);
        let key = format!("{region}:{pat}");
        if let Ok(mut g) = QODER_PAT_CACHE.lock() {
            g.remove(&key);
        }
    }
}

async fn exchange_qoder_job_token(
    clients: &HttpClients,
    pat: &str,
    credentials: &Credentials,
    region: &str,
) -> Result<(String, i64), String> {
    let url = format!("{}/api/v1/jobToken/exchange", qoder_openapi_base(region));
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("User-Agent".to_string(), "qodercli/1.0.0".to_string());
    headers.insert("Cosy-Version".to_string(), QODER_IDE_VERSION.to_string());
    headers.insert("Cosy-ClientType".to_string(), QODER_CLIENT_TYPE.to_string());
    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let client = clients.client_for(&dispatch_url, Some(credentials))?;

    let resp = tokio::time::timeout(
        Duration::from_secs(QODER_CATALOG_TIMEOUT_SECS),
        client
            .post(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
            .json(&json!({ "personal_token": pat }))
            .send(),
    )
    .await
    .map_err(|_| "qoder PAT exchange timed out".to_string())?
    .map_err(|e| e.to_string())?;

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
        .map_err(|e| format!("qoder PAT exchange json error: {e}"))?;
    let job_token = data
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "qoder PAT exchange returned no job token".to_string())?
        .to_string();

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut expires_at_ms = now_ms + QODER_PAT_DEFAULT_TTL_MS;
    if let Some(exp) = data.get("expires_at") {
        if let Some(iso) = exp.as_str() {
            if let Some(ms) = crate::util::parse_iso_ms(iso) {
                expires_at_ms = ms;
            }
        } else if let Some(n) = exp.as_i64().filter(|&v| v > 0) {
            expires_at_ms = if n < 1_000_000_000_000 { n * 1000 } else { n };
        }
    } else if let Some(exp_in) = data.get("expires_in").and_then(Value::as_i64) {
        if exp_in > 0 {
            expires_at_ms = now_ms + exp_in;
        }
    }
    Ok((job_token, expires_at_ms))
}

async fn fetch_qoder_user_id_for_job_token(
    clients: &HttpClients,
    job_token: &str,
    credentials: &Credentials,
    region: &str,
) -> String {
    let url = format!("{}/api/v1/userinfo", qoder_openapi_base(region));
    let mut headers = IndexMap::new();
    headers.insert("Authorization".to_string(), format!("Bearer {job_token}"));
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("User-Agent".to_string(), "qodercli/1.0.0".to_string());
    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let Ok(client) = clients.client_for(&dispatch_url, Some(credentials)) else {
        return String::new();
    };
    let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(QODER_CATALOG_TIMEOUT_SECS),
        client
            .get(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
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

async fn resolve_qoder_credentials(
    clients: &HttpClients,
    credentials: &Credentials,
    region: &str,
) -> Result<Credentials, String> {
    let raw = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str());
    let Some(pat) = raw.filter(|t| t.starts_with("pt-")) else {
        return Ok(credentials.clone());
    };
    let cache_key = format!("{region}:{pat}");
    let now_ms = chrono::Utc::now().timestamp_millis();
    let cached = QODER_PAT_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&cache_key).cloned())
        .filter(|e| e.expires_at_ms - now_ms > QODER_PAT_REFRESH_BUFFER_MS);

    let entry = if let Some(hit) = cached {
        hit
    } else {
        let (job_token, expires_at_ms) =
            exchange_qoder_job_token(clients, pat, credentials, region).await?;
        let user_id =
            fetch_qoder_user_id_for_job_token(clients, &job_token, credentials, region).await;
        let fresh = QoderPatEntry {
            access_token: job_token,
            user_id,
            expires_at_ms,
        };
        if let Ok(mut g) = QODER_PAT_CACHE.lock() {
            if g.len() > 256 {
                g.clear();
            }
            g.insert(cache_key, fresh.clone());
        }
        fresh
    };

    let mut out = credentials.clone();
    out.access_token = Some(Secret::new(entry.access_token));
    out.api_key = None;
    out.provider_specific_data
        .entry("authMethod".to_string())
        .or_insert_with(|| json!("pat"));
    let resolved_uid = if !entry.user_id.is_empty() {
        entry.user_id
    } else {
        credentials_user_id(credentials).unwrap_or("").to_string()
    };
    out.provider_specific_data
        .insert("userId".to_string(), Value::String(resolved_uid));
    if !out.provider_specific_data.contains_key("machineId") {
        out.provider_specific_data
            .insert("machineId".to_string(), Value::String(String::new()));
    }
    Ok(out)
}

fn qoder_catalog_cache_key(credentials: &Credentials, region: &str) -> String {
    let seed = credentials_user_id(credentials)
        .or_else(|| credentials.refresh_token.as_ref().map(Secret::expose))
        .or_else(|| credentials.access_token_str())
        .unwrap_or("anonymous");
    sha256_hex(format!("qoder:{region}:{seed}").as_bytes())
}

fn qoder_catalog_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let Ok(mut map) = QODER_CATALOG_LOCKS.lock() else {
        return Arc::new(tokio::sync::Mutex::new(()));
    };
    if map.len() > 512 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

async fn fetch_qoder_catalog_raw(
    clients: &HttpClients,
    credentials: &Credentials,
    region: &str,
) -> Option<HashMap<String, Value>> {
    let user_id = credentials_user_id(credentials)?;
    let auth_token = credentials.access_token_str()?;
    let url = format!(
        "{}/algo/api/v2/model/list",
        qoder_inference_base(credentials, region)
    );
    let machine_id = credentials.psd_str("machineId").unwrap_or("");
    let cosy = build_cosy_headers(
        &[],
        &url,
        &CosyCreds {
            user_id,
            auth_token,
            name: credentials_display_name(credentials),
            email: credentials_email(credentials),
            machine_id,
        },
        None,
    )
    .ok()?;
    let mut headers = IndexMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Accept-Encoding".to_string(), "identity".to_string());
    for (k, v) in cosy {
        headers.insert(k, v);
    }
    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let client = clients.client_for(&dispatch_url, Some(credentials)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(QODER_CATALOG_TIMEOUT_SECS),
        client
            .get(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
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
    let mut raw_configs = HashMap::new();
    for entry in chat {
        let Some(key) = entry
            .get("key")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        raw_configs.insert(key.to_string(), entry.clone());
    }
    Some(raw_configs)
}

async fn resolve_qoder_catalog(
    clients: &HttpClients,
    credentials: &Credentials,
    region: &str,
    force_refresh: bool,
) -> Option<HashMap<String, Value>> {
    credentials.access_token_str()?;
    credentials_user_id(credentials)?;
    let key = qoder_catalog_cache_key(credentials, region);
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force_refresh {
        if let Some(hit) = QODER_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Some(hit.raw_configs);
        }
    }

    let lock = qoder_catalog_lock(&key);
    let _guard = lock.lock().await;

    if !force_refresh {
        let now_after = chrono::Utc::now().timestamp_millis();
        if let Some(hit) = QODER_CATALOG_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|e| e.expires_at_ms > now_after)
        {
            return Some(hit.raw_configs);
        }
    }

    let fetched = fetch_qoder_catalog_raw(clients, credentials, region).await?;
    let entry = QoderCatalogEntry {
        expires_at_ms: chrono::Utc::now().timestamp_millis() + QODER_CATALOG_TTL_MS,
        raw_configs: fetched.clone(),
    };
    if let Ok(mut g) = QODER_CATALOG_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(key, entry);
    }
    Some(fetched)
}

async fn get_qoder_model_config(
    clients: &HttpClients,
    credentials: &Credentials,
    qoder_key: &str,
    region: &str,
) -> Result<Value, String> {
    if let Some(configs) = resolve_qoder_catalog(clients, credentials, region, false).await {
        if let Some(mut cfg) = configs.get(qoder_key).cloned() {
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("key".to_string(), Value::String(qoder_key.to_string()));
            }
            return Ok(cfg);
        }
    }
    if let Some(configs) = resolve_qoder_catalog(clients, credentials, region, true).await {
        if let Some(mut cfg) = configs.get(qoder_key).cloned() {
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("key".to_string(), Value::String(qoder_key.to_string()));
            }
            return Ok(cfg);
        }
    }
    if let Some(static_cfg) = get_qoder_static_model_config(qoder_key) {
        tracing::info!(
            provider = "qoder",
            model = %qoder_key,
            "using static model_config (absent from account catalog)"
        );
        return Ok(static_cfg);
    }
    Err(format!(
        "qoder: model_config for \"{qoder_key}\" not yet known (run a model list fetch or check upstream connectivity)"
    ))
}

// ── Qoder Queue Handling (`queue.js`) ────────────────────────────────────────

const QODER_QUEUE_NESTED_KEYS: &[&str] = &[
    "error", "data", "body", "message", "cause", "result", "payload",
];

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QoderQueueInfo {
    pub code: Option<String>,
    pub sub_code: Option<String>,
    pub is_queued: Option<bool>,
    pub model_key: Option<String>,
    pub queue_type: Option<String>,
    pub queue_count: Option<f64>,
    pub service_available: Option<bool>,
    pub retry_after_seconds: Option<f64>,
    pub wait_time: Option<f64>,
}

fn json_to_num(v: Option<&Value>) -> Option<f64> {
    match v? {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            trimmed.parse::<f64>().ok().filter(|f| f.is_finite())
        }
        _ => None,
    }
}

fn json_to_str(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_to_bool(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) if s == "true" => Some(true),
        Value::String(s) if s == "false" => Some(false),
        _ => None,
    }
}

fn try_parse_json_container(s: &str) -> Option<Value> {
    let t = s.trim();
    if !(t.starts_with('{') || t.starts_with('[')) {
        return None;
    }
    let parsed: Value = serde_json::from_str(t).ok()?;
    if parsed.is_object() || parsed.is_array() {
        Some(parsed)
    } else {
        None
    }
}

fn walk_nested_objects(root: Value) -> Vec<Map<String, Value>> {
    let mut out = Vec::new();
    let mut seen_strings = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root);
    let mut steps = 0usize;
    while let Some(node) = queue.pop_front() {
        steps += 1;
        if steps > 128 {
            break;
        }
        match node {
            Value::Object(map) => {
                for &key in QODER_QUEUE_NESTED_KEYS {
                    if let Some(v) = map.get(key) {
                        match v {
                            Value::Object(_) | Value::Array(_) => queue.push_back(v.clone()),
                            Value::String(s) if !seen_strings.contains(s) => {
                                seen_strings.insert(s.clone());
                                if let Some(parsed) = try_parse_json_container(s) {
                                    queue.push_back(parsed);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                out.push(map);
            }
            Value::Array(arr) => {
                for item in arr {
                    if item.is_object() || item.is_array() {
                        queue.push_back(item);
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// Parse a possibly double/triple-encoded Qoder `10605` queue payload (`parseQoderQueueInfo`).
pub fn parse_qoder_queue_info(input: &str) -> Option<QoderQueueInfo> {
    let root = try_parse_json_container(input)?;
    parse_qoder_queue_info_value(&root)
}

pub fn parse_qoder_queue_info_value(root: &Value) -> Option<QoderQueueInfo> {
    let objects = walk_nested_objects(root.clone());
    let mut info = QoderQueueInfo::default();
    for obj in &objects {
        if info.code.is_none() {
            info.code = json_to_str(obj.get("code"));
        }
        if info.sub_code.is_none() {
            info.sub_code = json_to_str(obj.get("subCode"));
        }
        if info.is_queued.is_none() {
            info.is_queued = json_to_bool(obj.get("isQueued"));
        }
        if info.model_key.is_none() {
            info.model_key = json_to_str(obj.get("modelKey"));
        }
        if info.queue_type.is_none() {
            info.queue_type = json_to_str(obj.get("queueType"));
        }
        if info.queue_count.is_none() {
            info.queue_count = json_to_num(obj.get("queueCount"));
        }
        if info.service_available.is_none() {
            info.service_available = json_to_bool(obj.get("serviceAvailable"));
        }
        if info.retry_after_seconds.is_none() {
            info.retry_after_seconds = json_to_num(obj.get("retryAfterSeconds"));
        }
        if info.wait_time.is_none() {
            info.wait_time = json_to_num(obj.get("waitTime"));
        }
    }
    let queued = info.is_queued == Some(true)
        || info.service_available == Some(false)
        || info.sub_code.as_deref() == Some("RESOURCE_LIMIT")
        || info.code.as_deref() == Some(QODER_QUEUE_CODE);
    if queued {
        Some(info)
    } else {
        None
    }
}

/// Compute delay before next Qoder queue retry (`computeQoderQueueDelayMs`).
pub fn compute_qoder_queue_delay_ms(info: Option<&QoderQueueInfo>, from_status: bool) -> u64 {
    let hint = info.and_then(|i| i.retry_after_seconds.or(i.wait_time));
    let mut ms = match hint {
        Some(secs) => (secs * 1000.0).max(0.0) as u64,
        None => QODER_QUEUE_DEFAULT_RETRY_MS,
    };
    if from_status {
        ms = ms.max(QODER_QUEUE_STATUS_HINT_FLOOR_MS);
    }
    ms.clamp(QODER_QUEUE_MIN_RETRY_MS, QODER_QUEUE_MAX_RETRY_MS)
}

/// Total wait budget for queued Qoder models (`qoderQueueMaxWaitMs`).
pub fn qoder_queue_max_wait_ms() -> u64 {
    std::env::var(QODER_MODEL_QUEUE_MAX_WAIT_ENV)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(QODER_QUEUE_DEFAULT_MAX_WAIT_MS)
}

/// Build the Qoder queue-status polling URL (`qoderQueueStatusUrl`).
pub fn qoder_queue_status_url(
    base_url: &str,
    request_set_id: Option<&str>,
    model_key: Option<&str>,
    queue_type: Option<&str>,
) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    if let Some(rsid) = request_set_id.filter(|s| !s.is_empty()) {
        ser.append_pair("requestSetId", rsid);
    }
    if let Some(mk) = model_key.filter(|s| !s.is_empty()) {
        ser.append_pair("modelKey", mk);
    }
    if let Some(qt) = queue_type.filter(|s| !s.is_empty()) {
        ser.append_pair("queueType", qt);
    }
    format!(
        "{base_url}/algo/api/v2/service/ask/queue/status?{}",
        ser.finish()
    )
}

/// Parse the Qoder queue-status response (`parseQoderQueueStatus`).
pub fn parse_qoder_queue_status(input: &str) -> Option<QoderQueueInfo> {
    let root = try_parse_json_container(input)?;
    let obj = root.as_object()?;
    let is_queued = json_to_bool(obj.get("isQueued"))?;
    Some(QoderQueueInfo {
        code: None,
        sub_code: json_to_str(obj.get("subCode")),
        is_queued: Some(is_queued),
        model_key: json_to_str(obj.get("modelKey")),
        queue_type: json_to_str(obj.get("queueType")),
        queue_count: json_to_num(obj.get("queueCount")),
        service_available: json_to_bool(obj.get("serviceAvailable")),
        retry_after_seconds: json_to_num(obj.get("retryAfterSeconds")),
        wait_time: json_to_num(obj.get("waitTime")),
    })
}

// ── Qoder SSE Usage Canonicalizer & Coalescer (`sse.js`) ─────────────────────

fn opt_finite_i64(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_f64()?;
    if n.is_finite() {
        Some(n as i64)
    } else {
        None
    }
}

/// Normalize Qoder/OpenAI usage into canonical OpenAI `usage` shape (`canonicalizeQoderUsage`).
pub fn canonicalize_qoder_usage(usage: &Value) -> Option<Value> {
    let obj = usage.as_object()?;
    let prompt = opt_finite_i64(obj.get("prompt_tokens").or_else(|| obj.get("input_tokens")));
    let completion = opt_finite_i64(
        obj.get("completion_tokens")
            .or_else(|| obj.get("output_tokens")),
    );
    if prompt.is_none() && completion.is_none() {
        return None;
    }

    let mut details = obj
        .get("prompt_tokens_details")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let cached = opt_finite_i64(
        details
            .get("cached_tokens")
            .or_else(|| obj.get("cached_tokens"))
            .or_else(|| obj.get("prompt_cache_hit_tokens"))
            .or_else(|| obj.get("cache_read_input_tokens")),
    );
    let cache_creation = opt_finite_i64(
        details
            .get("cache_creation_tokens")
            .or_else(|| obj.get("cache_creation_input_tokens")),
    );

    let prompt_tokens = prompt.unwrap_or(0);
    let completion_tokens = completion.unwrap_or(0);
    let total_tokens =
        opt_finite_i64(obj.get("total_tokens")).unwrap_or(prompt_tokens + completion_tokens);

    let mut out = Map::new();
    out.insert("prompt_tokens".to_string(), json!(prompt_tokens));
    out.insert("completion_tokens".to_string(), json!(completion_tokens));
    out.insert("total_tokens".to_string(), json!(total_tokens));

    if let Some(c) = cached {
        out.insert("cached_tokens".to_string(), json!(c));
        details.insert("cached_tokens".to_string(), json!(c));
    }
    if let Some(cc) = cache_creation {
        details.insert("cache_creation_tokens".to_string(), json!(cc));
    }
    if !details.is_empty() {
        out.insert("prompt_tokens_details".to_string(), Value::Object(details));
    }
    if let Some(comp_details) = obj
        .get("completion_tokens_details")
        .and_then(Value::as_object)
    {
        out.insert(
            "completion_tokens_details".to_string(),
            Value::Object(comp_details.clone()),
        );
    }
    let reasoning = opt_finite_i64(obj.get("reasoning_tokens").or_else(|| {
        obj.get("completion_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
    }));
    if let Some(r) = reasoning {
        out.insert("reasoning_tokens".to_string(), json!(r));
    }

    Some(Value::Object(out))
}

fn qoder_finish_reason_of(parsed: &Value) -> Option<String> {
    let choice = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            choice
                .and_then(|c| c.get("delta"))
                .and_then(|d| d.get("finish_reason"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            parsed
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(str::to_string)
}

fn qoder_has_valuable_delta(parsed: &Value) -> bool {
    let Some(delta) = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("delta"))
        .and_then(Value::as_object)
    else {
        return false;
    };
    if delta
        .get("content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return true;
    }
    if delta
        .get("reasoning_content")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return true;
    }
    if delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    if delta
        .get("role")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
    {
        return true;
    }
    false
}

/// Coalesces Qoder's split `finish_reason` + trailing `choices: []` usage frames into a single
/// OpenAI `include_usage`-style terminal chunk (`createQoderSseCoalescer`).
pub struct QoderSseCoalescer {
    default_model: String,
    pending_finish: Option<String>,
    pending_usage: Option<Value>,
    last_id: Option<String>,
    last_created: Option<i64>,
    last_model: String,
    pub done_emitted: bool,
    finish_already_forwarded: bool,
}

impl QoderSseCoalescer {
    pub fn new(model: impl Into<String>) -> Self {
        let model_str = model.into();
        Self {
            default_model: model_str.clone(),
            pending_finish: None,
            pending_usage: None,
            last_id: None,
            last_created: None,
            last_model: model_str,
            done_emitted: false,
            finish_already_forwarded: false,
        }
    }

    fn format_sse_data(text: &str) -> String {
        let clean = text.replace(['\r', '\n'], "");
        format!("data: {clean}\n\n")
    }

    fn emit_terminal(&mut self, out: &mut Vec<String>) {
        if self.pending_finish.is_none() && self.pending_usage.is_none() {
            return;
        }
        let finish = self
            .pending_finish
            .take()
            .unwrap_or_else(|| "stop".to_string());
        let usage = self.pending_usage.take();
        let id = self
            .last_id
            .clone()
            .unwrap_or_else(|| format!("qoder-{}", chrono::Utc::now().timestamp_millis()));
        let created = self
            .last_created
            .unwrap_or_else(|| chrono::Utc::now().timestamp());
        let model = if self.last_model.is_empty() {
            self.default_model.clone()
        } else {
            self.last_model.clone()
        };
        let mut chunk = Map::new();
        chunk.insert("id".to_string(), json!(id));
        chunk.insert("object".to_string(), json!("chat.completion.chunk"));
        chunk.insert("created".to_string(), json!(created));
        chunk.insert("model".to_string(), json!(model));
        chunk.insert(
            "choices".to_string(),
            json!([{ "index": 0, "delta": {}, "finish_reason": finish }]),
        );
        if let Some(u) = usage {
            chunk.insert("usage".to_string(), u);
        }
        if let Ok(s) = serde_json::to_string(&Value::Object(chunk)) {
            out.push(Self::format_sse_data(&s));
        }
    }

    fn emit_done(&mut self, out: &mut Vec<String>) {
        if self.done_emitted {
            return;
        }
        out.push(SSE_DONE.to_string());
        self.done_emitted = true;
    }

    pub fn flush(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        if self.done_emitted {
            return out;
        }
        if self.pending_usage.is_some()
            || (self.pending_finish.is_some() && !self.finish_already_forwarded)
        {
            self.emit_terminal(&mut out);
        }
        self.emit_done(&mut out);
        out
    }

    /// Process one unwrapped `envelope.body` string. Returns `(sse_frames, is_terminal)`.
    pub fn handle_inner(&mut self, inner: &str) -> (Vec<String>, bool) {
        let mut out = Vec::new();
        if self.done_emitted {
            return (out, true);
        }
        if inner.is_empty() {
            return (out, false);
        }
        if inner == "[DONE]" {
            out.extend(self.flush());
            return (out, true);
        }

        let parsed = match serde_json::from_str::<Value>(inner) {
            Ok(v) if v.is_object() => v,
            Ok(_) => return (out, false),
            Err(_) => {
                out.push(Self::format_sse_data(inner));
                return (out, false);
            }
        };

        if let Some(id) = parsed
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.last_id = Some(id.to_string());
        }
        if let Some(created) = parsed.get("created").and_then(Value::as_i64) {
            self.last_created = Some(created);
        }
        if let Some(m) = parsed
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.last_model = m.to_string();
        }

        if let Some(usage) = parsed.get("usage").and_then(canonicalize_qoder_usage) {
            self.pending_usage = Some(usage);
        }

        let finish = qoder_finish_reason_of(&parsed);
        if qoder_has_valuable_delta(&parsed) {
            out.push(Self::format_sse_data(inner));
            if let Some(f) = finish {
                self.finish_already_forwarded = true;
                self.pending_finish = if self.pending_usage.is_some() {
                    Some(f)
                } else {
                    None
                };
            }
            if self.pending_finish.is_some() && self.pending_usage.is_some() {
                self.emit_terminal(&mut out);
                self.emit_done(&mut out);
                return (out, true);
            }
            return (out, false);
        }

        if let Some(f) = finish {
            self.pending_finish = Some(f);
        }

        if (self.pending_finish.is_some() || self.finish_already_forwarded)
            && self.pending_usage.is_some()
        {
            if self.pending_finish.is_none() {
                self.pending_finish = Some("stop".to_string());
            }
            self.emit_terminal(&mut out);
            self.emit_done(&mut out);
            return (out, true);
        }

        (out, false)
    }
}

// ── Qoder Request Builder, Billing Detection & SSE Wrapper (`qoder.js`) ──────

static BILLING_CODE_112_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""code"\s*:\s*"112""#).ok());

/// True when a Qoder error body indicates billing/quota exhaustion (`code` 110/112 or `pricingUrl`).
/// Deliberately excludes code `10605` (transient model queue).
pub fn is_qoder_billing_block(inner: &str) -> bool {
    if inner.is_empty() {
        return false;
    }
    if inner.to_ascii_lowercase().contains("pricingurl") {
        return true;
    }
    if let Ok(parsed) = serde_json::from_str::<Value>(inner) {
        let code = parsed.get("code").and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        });
        if matches!(code.as_deref(), Some("110" | "112")) {
            return true;
        }
    }
    BILLING_CODE_112_RE
        .as_ref()
        .is_some_and(|re| re.is_match(inner))
}

fn qoder_extract_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| item.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
    }
}

fn qoder_normalize_content(content: Option<&Value>) -> Value {
    match content {
        None | Some(Value::Null) => Value::String(String::new()),
        Some(Value::String(s)) => Value::String(s.clone()),
        Some(Value::Array(items)) => {
            let mut blocks: Vec<Value> = Vec::new();
            let mut text_parts: Vec<String> = Vec::new();
            let mut has_image = false;

            for item in items {
                if !item.is_object() {
                    continue;
                }
                let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
                let image_url = if itype == openai_block::IMAGE_URL {
                    item.get("image_url")
                        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                } else {
                    None
                };

                if let Some(url) = image_url {
                    blocks.push(image_url_block(&url));
                    has_image = true;
                } else if itype == claude_block::IMAGE {
                    if let Some(src) = item.get("source").and_then(Value::as_object) {
                        let stype = src.get("type").and_then(Value::as_str).unwrap_or("");
                        let url = if stype == "base64" {
                            src.get("data")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(|d| {
                                    let mt = src
                                        .get("media_type")
                                        .and_then(Value::as_str)
                                        .unwrap_or("image/png");
                                    encode_data_uri(mt, d)
                                })
                        } else {
                            src.get("url")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        };
                        if let Some(u) = url {
                            blocks.push(image_url_block(&u));
                            has_image = true;
                        }
                    }
                } else if itype == openai_block::FILE {
                    let name = item
                        .get("file")
                        .and_then(|f| f.get("filename").or_else(|| f.get("name")))
                        .and_then(Value::as_str)
                        .unwrap_or("file");
                    let stub = format!(
                        "[file omitted: {name} — Qoder reads documents via its file API, not inlined bytes]"
                    );
                    if has_image || !blocks.is_empty() {
                        blocks.push(json!({ "type": openai_block::TEXT, "text": stub }));
                    } else {
                        text_parts.push(stub);
                    }
                } else if itype == claude_block::DOCUMENT {
                    let name = item
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("document");
                    let stub = format!(
                        "[file omitted: {name} — Qoder reads documents via its file API, not inlined bytes]"
                    );
                    if has_image || !blocks.is_empty() {
                        blocks.push(json!({ "type": openai_block::TEXT, "text": stub }));
                    } else {
                        text_parts.push(stub);
                    }
                } else if let Some(text) = item
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if has_image || !blocks.is_empty() {
                        blocks.push(json!({ "type": openai_block::TEXT, "text": text }));
                    } else {
                        text_parts.push(text.to_string());
                    }
                }
            }

            if !has_image {
                return Value::String(text_parts.join("\n"));
            }
            if !text_parts.is_empty() {
                blocks.insert(
                    0,
                    json!({ "type": openai_block::TEXT, "text": text_parts.join("\n") }),
                );
            }
            Value::Array(blocks)
        }
        Some(other) => Value::String(other.to_string()),
    }
}

fn qoder_normalize_messages(messages: &[Value]) -> (Vec<Value>, String) {
    let mut system_parts = Vec::new();
    let mut out = Vec::new();
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) == Some("system") {
            let text = qoder_extract_text(mobj.get("content"));
            if !text.is_empty() {
                system_parts.push(text);
            }
            continue;
        }
        let mut cloned = mobj.clone();
        cloned.insert(
            "content".to_string(),
            qoder_normalize_content(mobj.get("content")),
        );
        out.push(Value::Object(cloned));
    }
    (out, system_parts.join("\n\n"))
}

fn qoder_last_user_text(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        if msg.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        match msg.get("content") {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(_)) => return qoder_extract_text(msg.get("content")),
            _ => {}
        }
    }
    String::new()
}

fn qoder_stable_hash(prefix: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    for p in parts {
        hasher.update(b"\0");
        hasher.update(p.as_bytes());
    }
    let hex_str = hex::encode(hasher.finalize());
    hex_str.get(..16).unwrap_or(&hex_str).to_string()
}

fn qoder_stable_chat_record_id(
    model: &str,
    messages: &[Value],
    tools: Option<&Value>,
    max_tokens: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"qoder-record\0");
    hasher.update(model.as_bytes());
    for msg in messages {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        if let Some(role) = mobj.get("role").and_then(Value::as_str) {
            hasher.update(b"\0");
            hasher.update(role.as_bytes());
        }
        match mobj.get("content") {
            Some(Value::String(s)) if !s.is_empty() => {
                hasher.update(b"\0");
                hasher.update(s.as_bytes());
            }
            Some(arr @ Value::Array(_)) => {
                hasher.update(b"\0");
                if let Ok(s) = serde_json::to_string(arr) {
                    hasher.update(s.as_bytes());
                }
            }
            _ => {}
        }
    }
    if let Some(t) = tools {
        hasher.update(b"\0");
        if let Ok(s) = serde_json::to_string(t) {
            hasher.update(s.as_bytes());
        }
    }
    hasher.update(format!("\0mt={max_tokens}").as_bytes());
    let hex_str = hex::encode(hasher.finalize());
    hex_str.get(..16).unwrap_or(&hex_str).to_string()
}

async fn build_qoder_request_body(
    clients: &HttpClients,
    model: &str,
    body: &Value,
    credentials: &Credentials,
    region: &str,
) -> Result<(String, Value), String> {
    let qoder_key = model
        .strip_prefix("qoder/")
        .or_else(|| model.strip_prefix("qoder-cn/"))
        .unwrap_or(model)
        .to_string();

    let model_config = get_qoder_model_config(clients, credentials, &qoder_key, region).await?;

    let mut incoming: Vec<Value> = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    rewrite_qoder_message_attachments(&mut incoming, clients, credentials, region).await;

    let (messages, system_text) = qoder_normalize_messages(&incoming);
    let tools_val = body.get("tools");
    let tools_arr: Vec<Value> = tools_val
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let is_reasoning = model_config
        .get("is_reasoning")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_output_tokens = model_config
        .get("max_output_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let mut max_tokens: i64 = if max_output_tokens > 0 {
        max_output_tokens
    } else {
        32_768
    };
    if let Some(mt) = body
        .get("max_tokens")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0 && v < max_tokens)
    {
        max_tokens = mt;
    }
    if let Some(mct) = body
        .get("max_completion_tokens")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0 && v < max_tokens)
    {
        max_tokens = mct;
    }

    let last_user = qoder_last_user_text(&messages);
    let user_id = credentials_user_id(credentials).unwrap_or("");
    let session_id = qoder_stable_hash("qoder-session", &[user_id, &qoder_key]);
    let record_id = qoder_stable_chat_record_id(&qoder_key, &messages, tools_val, max_tokens);

    let env_pref = std::env::var(QODER_CONTEXT_TIER_ENV).ok();
    let tier_choice = resolve_qoder_context_tier(
        &model_config,
        &system_text,
        &messages,
        &tools_arr,
        env_pref.as_deref(),
        None,
    );
    if let Some(ref tc) = tier_choice {
        tracing::info!(
            provider = "qoder",
            tier = %tc.tier.name,
            token_count = tc.tier.token_count,
            reason = %tc.reason,
            estimated_tokens = tc.estimated_tokens,
            "selected Qoder context tier"
        );
    }

    let mut payload = json!({
        "request_id": uuid::Uuid::new_v4().to_string(),
        "request_set_id": record_id,
        "chat_record_id": record_id,
        "session_id": session_id,
        "stream": true,
        "chat_task": "FREE_INPUT",
        "is_reply": true,
        "is_retry": false,
        "source": 1,
        "version": "3",
        "session_type": "qodercli",
        "agent_id": "agent_common",
        "task_id": "common",
        "code_language": "",
        "chat_prompt": "",
        "image_urls": Value::Null,
        "aliyun_user_type": "",
        "system": system_text,
        "messages": messages,
        "tools": tools_arr,
        "parameters": { "max_tokens": max_tokens },
        "chat_context": {
            "chatPrompt": "",
            "imageUrls": Value::Null,
            "extra": {
                "context": [],
                "modelConfig": { "key": qoder_key, "is_reasoning": is_reasoning },
                "originalContent": last_user,
            },
            "features": [],
            "text": last_user,
        },
        "model_config": model_config,
        "business": {
            "product": "cli",
            "version": "1.0.0",
            "type": "agent",
            "stage": "start",
            "id": uuid::Uuid::new_v4().to_string(),
            "name": truncate_chars(&last_user, 30),
            "begin_at": chrono::Utc::now().timestamp_millis(),
        },
    });
    if let Some(ref tc) = tier_choice {
        apply_qoder_context_tier(&mut payload, &tc.tier);
    }

    Ok((qoder_key, payload))
}

struct QoderFirstFramePeek {
    is_error: bool,
    is_billing: bool,
    status_val: i64,
    message: String,
    consumed: String,
    upstream_done: bool,
}

fn parse_qoder_status_val(envelope: &Value) -> i64 {
    match envelope.get("statusCodeValue") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(200),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(200),
        _ => 200,
    }
}

fn extract_qoder_envelope_body(envelope: &Value) -> String {
    match envelope.get("body") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
    }
}

async fn peek_first_qoder_frame<S>(upstream: &mut S) -> QoderFirstFramePeek
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin,
{
    let mut consumed = String::new();
    let mut offset = 0usize;
    let mut upstream_done = false;

    loop {
        let nl = consumed
            .get(offset..)
            .and_then(|s| s.find('\n'))
            .map(|rel| offset + rel);
        if nl.is_none() && !upstream_done {
            match upstream.next().await {
                Some(Ok(chunk)) => {
                    consumed.push_str(&String::from_utf8_lossy(&chunk));
                    continue;
                }
                Some(Err(_)) | None => {
                    upstream_done = true;
                    continue;
                }
            }
        }
        if offset >= consumed.len() {
            return QoderFirstFramePeek {
                is_error: false,
                is_billing: false,
                status_val: 200,
                message: String::new(),
                consumed,
                upstream_done,
            };
        }
        let end = nl.unwrap_or(consumed.len());
        let line = consumed
            .get(offset..end)
            .unwrap_or("")
            .trim_end_matches('\r')
            .trim();
        offset = if nl.is_some() {
            end + 1
        } else {
            consumed.len()
        };

        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let data = rest.trim_start();
        if data == "[DONE]" {
            return QoderFirstFramePeek {
                is_error: false,
                is_billing: false,
                status_val: 200,
                message: String::new(),
                consumed,
                upstream_done,
            };
        }
        let Ok(envelope) = serde_json::from_str::<Value>(data) else {
            return QoderFirstFramePeek {
                is_error: false,
                is_billing: false,
                status_val: 200,
                message: String::new(),
                consumed,
                upstream_done,
            };
        };
        let status_val = parse_qoder_status_val(&envelope);
        let inner = extract_qoder_envelope_body(&envelope);
        if status_val != 200 {
            let is_billing = is_qoder_billing_block(&inner);
            let message = if inner.is_empty() {
                format!("upstream status {status_val}")
            } else {
                inner
            };
            return QoderFirstFramePeek {
                is_error: true,
                is_billing,
                status_val,
                message,
                consumed,
                upstream_done,
            };
        }
        return QoderFirstFramePeek {
            is_error: false,
            is_billing: false,
            status_val: 200,
            message: String::new(),
            consumed,
            upstream_done,
        };
    }
}

fn process_qoder_sse_line(
    raw_line: &str,
    model: &str,
    coalescer: &mut QoderSseCoalescer,
    done_emitted: &mut bool,
    out: &mut Vec<String>,
) {
    if *done_emitted {
        return;
    }
    let trimmed = raw_line.trim_end_matches('\r').trim();
    if trimmed.is_empty() {
        return;
    }
    let Some(rest) = trimmed.strip_prefix("data:") else {
        return;
    };
    let data = rest.trim_start();
    if data == "[DONE]" {
        out.extend(coalescer.flush());
        if coalescer.done_emitted {
            *done_emitted = true;
        }
        return;
    }
    let Ok(envelope) = serde_json::from_str::<Value>(data) else {
        return;
    };
    let status_val = parse_qoder_status_val(&envelope);
    let inner = extract_qoder_envelope_body(&envelope);
    if status_val != 200 {
        tracing::warn!(
            provider = "qoder",
            status = status_val,
            body = %truncate_chars(&inner, 300),
            "Qoder mid-stream error envelope"
        );
        if is_qoder_billing_block(&inner) {
            let err_msg = if inner.is_empty() {
                format!("qoder billing block ({status_val})")
            } else {
                inner
            };
            let err_obj = json!({
                "error": {
                    "message": err_msg,
                    "code": "qoder_billing_block",
                    "status": 403,
                    "type": "quota_error",
                }
            });
            if let Ok(s) = serde_json::to_string(&err_obj) {
                out.push(format!("data: {s}\n\n"));
            }
            out.push(SSE_DONE.to_string());
            *done_emitted = true;
            return;
        }
        let msg = if inner.is_empty() {
            format!("upstream status {status_val}")
        } else {
            inner
        };
        let err_chunk = json!({
            "id": format!("qoder-error-{}", chrono::Utc::now().timestamp_millis()),
            "object": "chat.completion.chunk",
            "created": chrono::Utc::now().timestamp(),
            "model": model,
            "choices": [{
                "index": 0,
                "delta": { "content": format!("\n[qoder error {status_val}: {}]", truncate_chars(&msg, 200)) },
                "finish_reason": "stop",
            }],
        });
        if let Ok(s) = serde_json::to_string(&err_chunk) {
            out.push(format!("data: {s}\n\n"));
        }
        out.push(SSE_DONE.to_string());
        *done_emitted = true;
        return;
    }
    if inner.is_empty() {
        return;
    }
    let (frames, _) = coalescer.handle_inner(&inner);
    out.extend(frames);
    if coalescer.done_emitted {
        *done_emitted = true;
    }
}

fn spawn_qoder_sse_bridge<S>(
    status: u16,
    initial_consumed: String,
    upstream_done: bool,
    mut upstream: S,
    model: String,
) -> reqwest::Response
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Unpin + Send + 'static,
{
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut buffer = initial_consumed;
        let mut coalescer = QoderSseCoalescer::new(model.clone());
        let mut done_emitted = false;
        let mut out = Vec::new();

        // Drain already-peeked lines first.
        while let Some(pos) = buffer.find('\n') {
            let line = buffer.get(..pos).unwrap_or("").to_string();
            buffer.drain(..=pos);
            process_qoder_sse_line(&line, &model, &mut coalescer, &mut done_emitted, &mut out);
            for frame in out.drain(..) {
                if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                    return;
                }
            }
            if done_emitted {
                return;
            }
        }

        if upstream_done {
            if !buffer.is_empty() {
                let tail = std::mem::take(&mut buffer);
                process_qoder_sse_line(&tail, &model, &mut coalescer, &mut done_emitted, &mut out);
                for frame in out.drain(..) {
                    if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                        return;
                    }
                }
            }
        } else {
            while !done_emitted {
                let Some(item) = upstream.next().await else {
                    if !buffer.is_empty() {
                        let tail = std::mem::take(&mut buffer);
                        process_qoder_sse_line(
                            &tail,
                            &model,
                            &mut coalescer,
                            &mut done_emitted,
                            &mut out,
                        );
                        for frame in out.drain(..) {
                            if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                                return;
                            }
                        }
                    }
                    break;
                };
                match item {
                    Ok(chunk) => {
                        buffer.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(pos) = buffer.find('\n') {
                            let line = buffer.get(..pos).unwrap_or("").to_string();
                            buffer.drain(..=pos);
                            process_qoder_sse_line(
                                &line,
                                &model,
                                &mut coalescer,
                                &mut done_emitted,
                                &mut out,
                            );
                            for frame in out.drain(..) {
                                if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                                    return;
                                }
                            }
                            if done_emitted {
                                // Drop upstream immediately to terminate Qoder keepalive socket.
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        if !done_emitted {
            for frame in coalescer.flush() {
                if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                    return;
                }
            }
        }
    });
    build_sse_response(status, rx)
}

/// Unwrap Qoder's `{statusCodeValue, body}` SSE envelope into standard OpenAI SSE (`wrapQoderSSE`).
pub async fn wrap_qoder_sse(response: reqwest::Response, model: &str) -> reqwest::Response {
    if !response.status().is_success() {
        return response;
    }
    let status = response.status().as_u16();
    let mut upstream = response.bytes_stream();
    let peek = peek_first_qoder_frame(&mut upstream).await;
    if peek.is_error {
        let err_status = if peek.is_billing {
            403
        } else if (400..=599).contains(&peek.status_val) {
            peek.status_val as u16
        } else {
            502
        };
        return build_synthetic_json_response(
            err_status,
            &json!({ "error": { "message": peek.message, "code": peek.status_val } }),
        );
    }
    spawn_qoder_sse_bridge(
        status,
        peek.consumed,
        peek.upstream_done,
        upstream,
        model.to_string(),
    )
}

struct QoderQueuePollParams<'a> {
    region: &'a str,
    model_key: &'a str,
    queue_type: Option<&'a str>,
    request_set_id: &'a str,
    request_id: &'a str,
    session_id: &'a str,
}

async fn fetch_qoder_queue_status(
    clients: &HttpClients,
    credentials: &Credentials,
    params: &QoderQueuePollParams<'_>,
) -> Option<QoderQueueInfo> {
    let base = qoder_inference_base(credentials, params.region);
    let status_url = qoder_queue_status_url(
        base,
        Some(params.request_set_id),
        Some(params.model_key),
        params.queue_type,
    );
    let user_id = credentials_user_id(credentials)?;
    let auth_token = credentials.access_token_str()?;
    let machine_id = credentials
        .psd_str("machineId")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| derive_machine_id(user_id));
    let cosy = build_cosy_headers(
        &[],
        &status_url,
        &CosyCreds {
            user_id,
            auth_token,
            name: credentials_display_name(credentials),
            email: credentials_email(credentials),
            machine_id: &machine_id,
        },
        None,
    )
    .ok()?;
    let mut headers = IndexMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Accept-Encoding".to_string(), "identity".to_string());
    headers.insert("X-Request-ID".to_string(), params.request_id.to_string());
    headers.insert("X-Session-ID".to_string(), params.session_id.to_string());
    for (k, v) in cosy {
        headers.insert(k, v);
    }
    let dispatch_url = apply_relay_proxy_headers(&status_url, &mut headers, credentials);
    let client = clients.client_for(&dispatch_url, Some(credentials)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(QODER_CATALOG_TIMEOUT_SECS),
        client
            .get(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.unwrap_or_default();
    parse_qoder_queue_status(&text)
}

async fn execute_qoder(
    provider: &str,
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let region = qoder_region_of(provider);
    let mut credentials = req.credentials.clone();
    let raw_tok = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str());
    if is_qoder_pat(raw_tok) {
        match resolve_qoder_credentials(clients, &credentials, region).await {
            Ok(resolved) => credentials = resolved,
            Err(err) => {
                tracing::error!(provider = %provider, error = %err, "Qoder PAT exchange failed");
                let url = format!(
                    "{}/algo{QODER_CHAT_SIG_PATH}?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1",
                    qoder_inference_base(&credentials, region)
                );
                return Ok(ExecuteResponse {
                    response: build_synthetic_json_response(
                        401,
                        &json!({ "error": { "message": format!("qoder PAT exchange failed: {err}") } }),
                    ),
                    url,
                    headers: IndexMap::new(),
                    transformed_body: req.body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        }
    }

    let url = format!(
        "{}/algo{QODER_CHAT_SIG_PATH}?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1",
        qoder_inference_base(&credentials, region)
    );
    let Some(user_id) = credentials_user_id(&credentials).map(str::to_string) else {
        return Ok(ExecuteResponse {
            response: build_synthetic_json_response(
                401,
                &json!({ "error": { "message": "qoder credential is missing userId; reconnect the account" } }),
            ),
            url,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    };
    let Some(auth_token) = credentials.access_token_str().map(str::to_string) else {
        return Ok(ExecuteResponse {
            response: build_synthetic_json_response(
                401,
                &json!({ "error": { "message": "qoder credential is missing accessToken; reconnect the account" } }),
            ),
            url,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    };

    let (qoder_key, attempt_payload) =
        match build_qoder_request_body(clients, req.model, &req.body, &credentials, region).await {
            Ok(built) => built,
            Err(err) => {
                return Ok(ExecuteResponse {
                    response: build_synthetic_json_response(
                        400,
                        &json!({ "error": { "message": err } }),
                    ),
                    url,
                    headers: IndexMap::new(),
                    transformed_body: req.body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        };

    let machine_id = credentials
        .psd_str("machineId")
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| derive_machine_id(&user_id));
    let timeout = resolve_connect_timeout(provider, cfg, req.provider_overrides);
    let label = format!("{provider}/{qoder_key}");
    let max_queue_wait_ms = qoder_queue_max_wait_ms();
    let wait_started = std::time::Instant::now();
    let mut status_polls_enabled = true;
    let mut ready_replay_used = false;

    loop {
        let plain_bytes = serde_json::to_vec(&attempt_payload)?;
        let encoded_str = qoder_encode_body(&plain_bytes);
        let encoded_bytes = encoded_str.into_bytes();

        let cosy = match build_cosy_headers(
            &encoded_bytes,
            &url,
            &CosyCreds {
                user_id: &user_id,
                auth_token: &auth_token,
                name: credentials_display_name(&credentials),
                email: credentials_email(&credentials),
                machine_id: &machine_id,
            },
            None,
        ) {
            Ok(h) => h,
            Err(err) => {
                return Ok(ExecuteResponse {
                    response: build_synthetic_json_response(
                        401,
                        &json!({ "error": { "message": format!("qoder cosy signing failed: {err}") } }),
                    ),
                    url,
                    headers: IndexMap::new(),
                    transformed_body: attempt_payload,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        };

        let model_source = attempt_payload
            .get("model_config")
            .and_then(|mc| mc.get("source"))
            .and_then(Value::as_str)
            .unwrap_or("system");
        let mut headers = IndexMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        headers.insert("Accept".to_string(), "text/event-stream".to_string());
        headers.insert("Cache-Control".to_string(), "no-cache".to_string());
        headers.insert("X-Model-Key".to_string(), qoder_key.clone());
        headers.insert("X-Model-Source".to_string(), model_source.to_string());
        headers.insert("Accept-Encoding".to_string(), "identity".to_string());
        for (k, v) in cosy {
            headers.insert(k, v);
        }
        if let Some(ov_headers) = req
            .provider_overrides
            .and_then(|o| o.get("headers"))
            .and_then(Value::as_object)
        {
            for (k, v) in ov_headers {
                if let Some(s) = v.as_str() {
                    headers.insert(k.clone(), s.to_string());
                }
            }
        }

        let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, &credentials);
        let client = clients
            .client_for(&dispatch_url, Some(&credentials))
            .map_err(ExecutorError::Proxy)?;

        let sent = tokio::time::timeout(
            timeout,
            client
                .post(&dispatch_url)
                .headers(to_reqwest_header_map(&headers))
                .body(encoded_bytes)
                .send(),
        )
        .await
        .map_err(|_| {
            ExecutorError::Timeout(format!(
                "Upstream did not send response headers within {} ms",
                timeout.as_millis()
            ))
        })?
        .map_err(|e| ExecutorError::Transport(e.to_string()))?;

        if !sent.status().is_success() {
            return Ok(ExecuteResponse {
                response: sent,
                url,
                headers,
                transformed_body: attempt_payload,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }

        let status = sent.status().as_u16();
        let mut upstream = sent.bytes_stream();
        let peek = peek_first_qoder_frame(&mut upstream).await;
        let queue_info = if peek.is_error {
            parse_qoder_queue_info(&peek.message)
        } else {
            None
        };

        let Some(qinfo) = queue_info else {
            if peek.is_error {
                let err_status = if peek.is_billing {
                    403
                } else if (400..=599).contains(&peek.status_val) {
                    peek.status_val as u16
                } else {
                    502
                };
                let msg = if peek.message.is_empty() {
                    "qoder upstream error".to_string()
                } else {
                    peek.message
                };
                return Ok(ExecuteResponse {
                    response: build_synthetic_json_response(
                        err_status,
                        &json!({ "error": { "message": msg, "code": peek.status_val } }),
                    ),
                    url,
                    headers,
                    transformed_body: attempt_payload,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }

            let wrapped =
                spawn_qoder_sse_bridge(status, peek.consumed, peek.upstream_done, upstream, label);
            return Ok(ExecuteResponse {
                response: wrapped,
                url,
                headers,
                transformed_body: attempt_payload,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        };

        // Drop queued stream before waiting/polling.
        drop(upstream);

        let waited_ms = wait_started.elapsed().as_millis() as u64;
        if waited_ms >= max_queue_wait_ms {
            let waited_secs = (waited_ms + 500) / 1000;
            let qtype = qinfo.queue_type.as_deref().unwrap_or("?");
            tracing::warn!(
                provider = %provider,
                model = %label,
                waited_secs,
                queue_type = %qtype,
                "Qoder model queue wait timed out"
            );
            return Ok(ExecuteResponse {
                response: build_synthetic_json_response(
                    503,
                    &json!({
                        "error": {
                            "message": format!(
                                "qoder model \"{qoder_key}\" is still queued after {waited_secs}s (queueType={qtype}); retry shortly"
                            ),
                            "code": "qoder_model_queued",
                            "type": "rate_limit_error",
                        }
                    }),
                ),
                url,
                headers,
                transformed_body: attempt_payload,
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }

        let mut delay_ms = compute_qoder_queue_delay_ms(Some(&qinfo), false);
        if status_polls_enabled {
            let rsid = attempt_payload
                .get("request_set_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let rid = attempt_payload
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let sid = attempt_payload
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let poll_model = qinfo.model_key.as_deref().unwrap_or(&qoder_key);
            let poll_params = QoderQueuePollParams {
                region,
                model_key: poll_model,
                queue_type: qinfo.queue_type.as_deref(),
                request_set_id: rsid,
                request_id: rid,
                session_id: sid,
            };
            match fetch_qoder_queue_status(clients, &credentials, &poll_params).await {
                None => {
                    status_polls_enabled = false;
                }
                Some(polled) if polled.is_queued == Some(false) => {
                    if ready_replay_used {
                        status_polls_enabled = false;
                        tracing::info!(
                            provider = %provider,
                            model = %qoder_key,
                            "queue status claims ready but still refused; falling back to timed replays"
                        );
                    } else {
                        ready_replay_used = true;
                        delay_ms = 0;
                    }
                }
                Some(polled) => {
                    delay_ms = compute_qoder_queue_delay_ms(Some(&polled), true);
                    tracing::info!(
                        provider = %provider,
                        model = %qoder_key,
                        delay_ms,
                        "Qoder model still queued; waiting before replay"
                    );
                }
            }
        }

        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Zed Hosted LLM Aggregator (`open-sse/executors/zed.js` + `shared/zedAuth.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const ZED_CLOUD_BASE_URL: &str = "https://cloud.zed.dev";
pub const ZED_LLM_BASE_URL: &str = "https://cloud.zed.dev";

pub const ZED_HEADER_EXPIRED_TOKEN: &str = "x-zed-expired-token";
pub const ZED_HEADER_OUTDATED_TOKEN: &str = "x-zed-outdated-token";
pub const ZED_HEADER_CLIENT_SUPPORTS_STATUS: &str = "x-zed-client-supports-status-messages";
pub const ZED_HEADER_CLIENT_SUPPORTS_STREAM_ENDED: &str =
    "x-zed-client-supports-stream-ended-request-completion-status";
pub const ZED_HEADER_CLIENT_SUPPORTS_XAI: &str = "x-zed-client-supports-x-ai";
pub const ZED_HEADER_SYSTEM_ID: &str = "x-zed-system-id";

const ZED_LLM_TOKEN_TTL_MS: i64 = 50 * 60 * 1000;
const ZED_MODEL_CACHE_TTL_MS: i64 = 60 * 60 * 1000;
const ZED_META_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone)]
struct ZedCachedToken {
    token: String,
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ZedModelCatalog {
    pub expires_at_ms: i64,
    pub raw_by_id: HashMap<String, Value>,
}

static ZED_LLM_TOKEN_CACHE: LazyLock<Mutex<HashMap<String, ZedCachedToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static ZED_MODEL_CACHE: LazyLock<Mutex<HashMap<String, ZedModelCatalog>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static ZED_MODEL_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn zed_normalize_id_value(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Array(arr) => arr
            .first()
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Value::Object(obj) => obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// Build `Authorization: {userId} {accessToken}` for Zed Cloud API calls (`buildZedUserAuthHeader`).
pub fn build_zed_user_auth_header(credentials: &Credentials) -> Result<String, String> {
    let user_id = credentials_user_id(credentials);
    let access_token = credentials
        .access_token_str()
        .or_else(|| credentials.api_key_str());
    match (user_id, access_token) {
        (Some(uid), Some(tok)) => Ok(format!("{uid} {tok}")),
        _ => Err("Zed credential is missing userId or accessToken".to_string()),
    }
}

fn zed_system_id(credentials: &Credentials) -> Option<&str> {
    credentials
        .psd_str("systemId")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credentials
                .connection
                .as_ref()
                .and_then(|c| c.get("systemId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
}

/// Resolve organization id from credentials or `/client/users/me` response (`resolveZedOrganizationId`).
pub fn resolve_zed_organization_id(
    credentials: &Credentials,
    user_info: Option<&Value>,
) -> Option<String> {
    if let Some(explicit) = zed_normalize_id_value(
        credentials
            .provider_specific_data
            .get("organizationId")
            .or_else(|| {
                credentials
                    .provider_specific_data
                    .get("defaultOrganizationId")
            }),
    ) {
        return Some(explicit);
    }
    let ui = user_info?;
    if let Some(from_user) = zed_normalize_id_value(
        ui.get("default_organization_id")
            .or_else(|| ui.get("defaultOrganizationId")),
    ) {
        return Some(from_user);
    }
    let orgs = ui.get("organizations").and_then(Value::as_array)?;
    let chosen = orgs
        .iter()
        .find(|item| item.get("is_personal") == Some(&Value::Bool(true)))
        .or_else(|| orgs.first())?;
    zed_normalize_id_value(chosen.get("id"))
}

fn token_tail_16(token: &str) -> &str {
    let char_count = token.chars().count();
    if char_count <= 16 {
        return token;
    }
    let start_byte = token
        .char_indices()
        .nth(char_count - 16)
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    token.get(start_byte..).unwrap_or(token)
}

fn zed_token_cache_key(credentials: &Credentials, organization_id: &str) -> String {
    let uid = credentials_user_id(credentials).unwrap_or("unknown");
    let tok = credentials
        .access_token_str()
        .or_else(|| credentials.api_key_str())
        .unwrap_or("");
    let org = if organization_id.is_empty() {
        "default"
    } else {
        organization_id
    };
    format!("{uid}:{org}:{}", token_tail_16(tok))
}

fn zed_model_cache_key(credentials: &Credentials) -> String {
    let org = resolve_zed_organization_id(credentials, None).unwrap_or_else(|| "default".into());
    zed_token_cache_key(credentials, &org)
}

/// Evict cached Zed LLM token(s) for `credentials` (`invalidate_zed_llm_token`).
pub fn invalidate_zed_llm_token(credentials: &Credentials) {
    let uid = credentials_user_id(credentials).unwrap_or("unknown");
    let tok = credentials
        .access_token_str()
        .or_else(|| credentials.api_key_str())
        .unwrap_or("");
    let prefix = format!("{uid}:");
    let suffix = format!(":{}", token_tail_16(tok));
    if let Ok(mut guard) = ZED_LLM_TOKEN_CACHE.lock() {
        guard.retain(|k, _| !(k.starts_with(&prefix) && k.ends_with(&suffix)));
    }
}

/// Clear all in-memory Zed caches (`clearZedCaches`).
pub fn clear_zed_caches() {
    if let Ok(mut g) = ZED_LLM_TOKEN_CACHE.lock() {
        g.clear();
    }
    if let Ok(mut g) = ZED_MODEL_CACHE.lock() {
        g.clear();
    }
}

fn zed_cloud_base(credentials: &Credentials) -> String {
    credentials
        .psd_str("cloudBaseUrl")
        .or_else(|| {
            registry::transport("zed")
                .and_then(|t| t.extra.get("cloudBaseUrl"))
                .and_then(Value::as_str)
        })
        .unwrap_or(ZED_CLOUD_BASE_URL)
        .trim_end_matches('/')
        .to_string()
}

fn zed_llm_base(credentials: &Credentials) -> String {
    credentials
        .psd_str("llmBaseUrl")
        .or_else(|| {
            registry::transport("zed")
                .and_then(|t| t.extra.get("llmBaseUrl"))
                .and_then(Value::as_str)
        })
        .unwrap_or(ZED_LLM_BASE_URL)
        .trim_end_matches('/')
        .to_string()
}

async fn fetch_zed_authenticated_user(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Result<Value, ExecutorError> {
    let auth =
        build_zed_user_auth_header(credentials).map_err(|m| ExecutorError::UpstreamStatus {
            status: 401,
            message: m,
        })?;
    let url = format!("{}/client/users/me", zed_cloud_base(credentials));
    let mut headers = IndexMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Authorization".to_string(), auth);
    if let Some(sid) = zed_system_id(credentials) {
        headers.insert(ZED_HEADER_SYSTEM_ID.to_string(), sid.to_string());
    }
    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let client = clients
        .client_for(&dispatch_url, Some(credentials))
        .map_err(ExecutorError::Proxy)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(ZED_META_TIMEOUT_SECS),
        client
            .get(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("Zed /client/users/me timed out".to_string()))?
    .map_err(|e| ExecutorError::Transport(e.to_string()))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let data = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
    if !(200..300).contains(&status) {
        let msg = data
            .get("message")
            .or_else(|| data.get("error").and_then(|e| e.get("message")))
            .or_else(|| data.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if text.is_empty() {
                    format!("HTTP {status}")
                } else {
                    text
                }
            });
        return Err(ExecutorError::UpstreamStatus {
            status,
            message: msg,
        });
    }
    Ok(data)
}

/// Mint (and cache for 50 minutes) a Zed short-lived LLM token (`POST /client/llm_tokens`).
pub async fn fetch_zed_llm_token(
    clients: &HttpClients,
    credentials: &Credentials,
    force_refresh: bool,
) -> Result<String, ExecutorError> {
    let mut org_id = resolve_zed_organization_id(credentials, None);
    if org_id.is_none() {
        let user_info = fetch_zed_authenticated_user(clients, credentials).await?;
        org_id = resolve_zed_organization_id(credentials, Some(&user_info));
    }
    let Some(organization_id) = org_id.filter(|s| !s.is_empty()) else {
        return Err(ExecutorError::UpstreamStatus {
            status: 401,
            message: "No Zed organization selected".to_string(),
        });
    };

    let cache_key = zed_token_cache_key(credentials, &organization_id);
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force_refresh {
        if let Some(hit) = ZED_LLM_TOKEN_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&cache_key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Ok(hit.token);
        }
    }

    let auth =
        build_zed_user_auth_header(credentials).map_err(|m| ExecutorError::UpstreamStatus {
            status: 401,
            message: m,
        })?;
    let url = format!("{}/client/llm_tokens", zed_cloud_base(credentials));
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert("Authorization".to_string(), auth);
    if let Some(sid) = zed_system_id(credentials) {
        headers.insert(ZED_HEADER_SYSTEM_ID.to_string(), sid.to_string());
    }
    let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
    let client = clients
        .client_for(&dispatch_url, Some(credentials))
        .map_err(ExecutorError::Proxy)?;

    let resp = tokio::time::timeout(
        Duration::from_secs(ZED_META_TIMEOUT_SECS),
        client
            .post(&dispatch_url)
            .headers(to_reqwest_header_map(&headers))
            .json(&json!({ "organization_id": organization_id }))
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("Zed /client/llm_tokens timed out".to_string()))?
    .map_err(|e| ExecutorError::Transport(e.to_string()))?;

    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    let data = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
    if !(200..300).contains(&status) {
        let msg = data
            .get("message")
            .or_else(|| data.get("error").and_then(|e| e.get("message")))
            .or_else(|| data.get("error"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                if text.is_empty() {
                    format!("HTTP {status}")
                } else {
                    text
                }
            });
        return Err(ExecutorError::UpstreamStatus {
            status,
            message: msg,
        });
    }

    let token = data
        .get("token")
        .and_then(|t| {
            t.as_str()
                .or_else(|| t.as_array().and_then(|a| a.first()).and_then(Value::as_str))
                .or_else(|| t.get("value").and_then(Value::as_str))
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ExecutorError::UpstreamStatus {
            status: 502,
            message: "Zed did not return an LLM token".to_string(),
        })?
        .to_string();

    if let Ok(mut g) = ZED_LLM_TOKEN_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            ZedCachedToken {
                token: token.clone(),
                expires_at_ms: chrono::Utc::now().timestamp_millis() + ZED_LLM_TOKEN_TTL_MS,
            },
        );
    }
    Ok(token)
}

/// True when a Zed response indicates the short-lived LLM token must be refreshed and retried.
pub fn should_refresh_zed_llm_token(status: u16, headers: &HeaderMap) -> bool {
    status == 401
        || headers.contains_key(ZED_HEADER_EXPIRED_TOKEN)
        || headers.contains_key(ZED_HEADER_OUTDATED_TOKEN)
}

async fn zed_llm_fetch(
    clients: &HttpClients,
    credentials: &Credentials,
    method: reqwest::Method,
    path: &str,
    extra_headers: &IndexMap<String, String>,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> Result<reqwest::Response, ExecutorError> {
    let url = format!("{}{path}", zed_llm_base(credentials));

    for attempt in 0..2 {
        let force_refresh = attempt > 0;
        if force_refresh {
            invalidate_zed_llm_token(credentials);
        }
        let token = fetch_zed_llm_token(clients, credentials, force_refresh).await?;
        let mut headers = extra_headers.clone();
        headers.insert("Authorization".to_string(), format!("Bearer {token}"));
        let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, credentials);
        let client = clients
            .client_for(&dispatch_url, Some(credentials))
            .map_err(ExecutorError::Proxy)?;

        let mut builder = client
            .request(method.clone(), &dispatch_url)
            .headers(to_reqwest_header_map(&headers));
        if let Some(ref b) = body {
            builder = builder.body(b.clone());
        }
        let resp = tokio::time::timeout(timeout, builder.send())
            .await
            .map_err(|_| {
                ExecutorError::Timeout(format!(
                    "Upstream did not send response headers within {} ms",
                    timeout.as_millis()
                ))
            })?
            .map_err(|e| ExecutorError::Transport(e.to_string()))?;

        if attempt == 0 && should_refresh_zed_llm_token(resp.status().as_u16(), resp.headers()) {
            continue;
        }
        return Ok(resp);
    }

    Err(ExecutorError::Transport(
        "Zed LLM fetch exhausted retries".to_string(),
    ))
}

fn zed_model_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let Ok(mut map) = ZED_MODEL_LOCKS.lock() else {
        return Arc::new(tokio::sync::Mutex::new(()));
    };
    if map.len() > 256 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

/// Resolve and cache the live Zed model catalog (`GET https://cloud.zed.dev/models`).
pub async fn resolve_zed_models(
    clients: &HttpClients,
    credentials: &Credentials,
    force_refresh: bool,
) -> Result<Option<ZedModelCatalog>, ExecutorError> {
    if credentials.access_token_str().is_none() && credentials.api_key_str().is_none() {
        return Ok(None);
    }
    let key = zed_model_cache_key(credentials);
    let now_ms = chrono::Utc::now().timestamp_millis();
    if !force_refresh {
        if let Some(hit) = ZED_MODEL_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|e| e.expires_at_ms > now_ms)
        {
            return Ok(Some(hit));
        }
    }

    let lock = zed_model_lock(&key);
    let _guard = lock.lock().await;

    if !force_refresh {
        let now_after = chrono::Utc::now().timestamp_millis();
        if let Some(hit) = ZED_MODEL_CACHE
            .lock()
            .ok()
            .and_then(|g| g.get(&key).cloned())
            .filter(|e| e.expires_at_ms > now_after)
        {
            return Ok(Some(hit));
        }
    }

    let mut headers = IndexMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    headers.insert(
        ZED_HEADER_CLIENT_SUPPORTS_XAI.to_string(),
        "true".to_string(),
    );

    let resp = zed_llm_fetch(
        clients,
        credentials,
        reqwest::Method::GET,
        "/models",
        &headers,
        None,
        Duration::from_secs(ZED_META_TIMEOUT_SECS),
    )
    .await?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        return Err(ExecutorError::UpstreamStatus {
            status,
            message: format!("Zed models failed: {status} {text}"),
        });
    }

    let data: Value = resp
        .json()
        .await
        .map_err(|e| ExecutorError::Transport(format!("Zed models json error: {e}")))?;
    let mut raw_by_id = HashMap::new();
    if let Some(models) = data.get("models").and_then(Value::as_array) {
        for raw in models {
            if let Some(id) = zed_normalize_id_value(raw.get("id")) {
                raw_by_id.insert(id, raw.clone());
            }
        }
    }
    let catalog = ZedModelCatalog {
        expires_at_ms: chrono::Utc::now().timestamp_millis() + ZED_MODEL_CACHE_TTL_MS,
        raw_by_id,
    };
    if let Ok(mut g) = ZED_MODEL_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(key, catalog.clone());
    }
    Ok(Some(catalog))
}

/// Normalize Zed catalog provider value or model id to exact wire enum
/// (`"anthropic"`, `"open_ai"`, `"google"`, `"x_ai"`).
pub fn normalize_zed_provider(value: Option<&str>, model: &str) -> &'static str {
    if let Some(raw) = value.filter(|s| !s.is_empty()) {
        match raw.to_ascii_lowercase().as_str() {
            "anthropic" => return "anthropic",
            "openai" | "open_ai" => return "open_ai",
            "google" | "gemini" => return "google",
            "xai" | "x_ai" | "x-ai" => return "x_ai",
            _ => {}
        }
    }
    let m = model.to_ascii_lowercase();
    if m.contains("claude") {
        "anthropic"
    } else if m.contains("gemini") {
        "google"
    } else if m.contains("grok") || m.contains("xai") {
        "x_ai"
    } else {
        "open_ai"
    }
}

/// Build Zed's inner `provider_request` payload for one of its 4 wire providers.
pub fn build_zed_provider_request(
    zed_provider: &str,
    model: &str,
    body: &Value,
    stream: bool,
    credentials: &Credentials,
) -> Result<Value, ExecutorError> {
    let mut creds_clone = credentials.clone();
    let mut ctx = RequestCtx::new(Some("zed"));
    ctx.credentials = Some(&mut creds_clone);

    match zed_provider {
        "anthropic" => openai_to_claude_request(model, body.clone(), true, &mut ctx)
            .map_err(|e| ExecutorError::Config(format!("Zed Anthropic translation failed: {e}"))),
        "google" => {
            let mut gemini_req = openai_to_gemini_request(model, body.clone(), true, &mut ctx)
                .map_err(|e| {
                    ExecutorError::Config(format!("Zed Gemini translation failed: {e}"))
                })?;
            // Zed's hosted Gemini backend uses Vertex safety vocabulary; drop public-Gemini safetySettings.
            if let Some(obj) = gemini_req.as_object_mut() {
                obj.shift_remove("safetySettings");
            }
            Ok(gemini_req)
        }
        "open_ai" => openai_to_openai_responses_request(model, body.clone(), true, &mut ctx)
            .map_err(|e| ExecutorError::Config(format!("Zed OpenAI translation failed: {e}"))),
        _ => {
            // x_ai is OpenAI-shaped — forward as-is with model + stream.
            let mut obj = body.as_object().cloned().unwrap_or_default();
            obj.insert("model".to_string(), Value::String(model.to_string()));
            obj.insert("stream".to_string(), Value::Bool(stream));
            Ok(Value::Object(obj))
        }
    }
}

/// Build the `POST https://cloud.zed.dev/completions` envelope JSON.
pub fn build_zed_completions_envelope(
    zed_provider: &str,
    model: &str,
    body: &Value,
    provider_request: Value,
    credentials: &Credentials,
) -> Value {
    let mut env = Map::new();
    let thread_id = body
        .get("thread_id")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| {
            credentials
                .client_session_id
                .as_ref()
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.clone()))
        });
    if let Some(tid) = thread_id {
        env.insert("thread_id".to_string(), tid);
    }
    if let Some(pid) = body.get("prompt_id").filter(|v| !v.is_null()) {
        env.insert("prompt_id".to_string(), pid.clone());
    }
    if let Some(intent) = body.get("intent").filter(|v| !v.is_null()) {
        env.insert("intent".to_string(), intent.clone());
    }
    if let Some(mode) = body.get("mode").filter(|v| !v.is_null()) {
        env.insert("mode".to_string(), mode.clone());
    }
    env.insert(
        "provider".to_string(),
        Value::String(zed_provider.to_string()),
    );
    env.insert("model".to_string(), Value::String(model.to_string()));
    env.insert("provider_request".to_string(), provider_request);
    Value::Object(env)
}

enum ZedLine {
    Done,
    Status(Value),
    Event(Value),
}

fn unwrap_zed_line(line: &str) -> Option<ZedLine> {
    let mut text = line.trim_end_matches('\r').trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text.strip_prefix("data:") {
        text = rest.trim_start();
    }
    if text == "[DONE]" {
        return Some(ZedLine::Done);
    }
    let parsed: Value = serde_json::from_str(text).ok()?;
    if let Some(obj) = parsed.as_object() {
        if let Some(ev) = obj.get("event") {
            return Some(ZedLine::Event(ev.clone()));
        }
        if let Some(st) = obj.get("status") {
            return Some(ZedLine::Status(st.clone()));
        }
    }
    Some(ZedLine::Event(parsed))
}

fn zed_status_kind_and_message(status: &Value) -> (Option<String>, Option<String>) {
    match status {
        Value::String(s) => (Some(s.clone()), None),
        Value::Object(obj) => {
            if let Some(t) = obj.get("type").and_then(Value::as_str) {
                let msg = obj
                    .get("message")
                    .or_else(|| obj.get("error"))
                    .or_else(|| obj.get("code"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return (Some(t.to_string()), msg);
            }
            if let Some((first_key, first_val)) = obj.iter().next() {
                if let Some(inner) = first_val.as_object() {
                    let msg = inner
                        .get("message")
                        .or_else(|| inner.get("error"))
                        .or_else(|| inner.get("code"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    return (Some(first_key.clone()), msg);
                }
                return (
                    Some(first_key.clone()),
                    first_val.as_str().map(str::to_string),
                );
            }
            (None, None)
        }
        _ => (None, None),
    }
}

fn init_zed_stream_state(zed_provider: &str, model: &str) -> StreamState {
    let fmt = match zed_provider {
        "anthropic" => Format::Claude,
        "google" => Format::Gemini,
        "open_ai" => Format::OpenAiResponses,
        _ => Format::OpenAi,
    };
    let mut state = StreamState::new(fmt);
    state.model = Some(model.to_string());
    state
}

fn convert_zed_provider_event(
    zed_provider: &str,
    event: Option<Value>,
    state: &mut StreamState,
) -> Vec<Value> {
    match zed_provider {
        "anthropic" => claude_to_openai_response(event, state),
        "google" => gemini_to_openai_response(event, state),
        "open_ai" => openai_responses_to_openai_response(event, state),
        _ => event.into_iter().collect(),
    }
}

fn zed_error_chunk(model: &str, message: &str) -> Value {
    json!({
        "id": format!("chatcmpl-zed-error-{}", chrono::Utc::now().timestamp_millis()),
        "object": "chat.completion.chunk",
        "created": chrono::Utc::now().timestamp(),
        "model": model,
        "choices": [{
            "index": 0,
            "delta": { "content": format!("[Zed error] {message}") },
            "finish_reason": "stop",
        }],
    })
}

fn enqueue_zed_sse_chunks(chunks: Vec<Value>, buf_out: &mut Vec<Bytes>) {
    for item in chunks {
        if item.is_null() {
            continue;
        }
        if let Ok(s) = serde_json::to_string(&item) {
            buf_out.push(Bytes::from(format!("data: {s}\n\n")));
        }
    }
}

fn process_zed_stream_line(
    line: &str,
    zed_provider: &str,
    model: &str,
    state: &mut StreamState,
    buf_out: &mut Vec<Bytes>,
    is_done: &mut bool,
) {
    if *is_done {
        return;
    }
    let Some(payload) = unwrap_zed_line(line) else {
        return;
    };
    match payload {
        ZedLine::Done => {
            let tail = convert_zed_provider_event(zed_provider, None, state);
            enqueue_zed_sse_chunks(tail, buf_out);
            buf_out.push(Bytes::from_static(SSE_DONE.as_bytes()));
            *is_done = true;
        }
        ZedLine::Status(st) => {
            let (kind, msg) = zed_status_kind_and_message(&st);
            if kind.as_deref() == Some("failed") {
                let m = msg.unwrap_or_else(|| "request failed".to_string());
                enqueue_zed_sse_chunks(vec![zed_error_chunk(model, &m)], buf_out);
                let tail = convert_zed_provider_event(zed_provider, None, state);
                enqueue_zed_sse_chunks(tail, buf_out);
                buf_out.push(Bytes::from_static(SSE_DONE.as_bytes()));
                *is_done = true;
            } else if kind.as_deref() == Some("stream_ended") {
                let tail = convert_zed_provider_event(zed_provider, None, state);
                enqueue_zed_sse_chunks(tail, buf_out);
                buf_out.push(Bytes::from_static(SSE_DONE.as_bytes()));
                *is_done = true;
            }
        }
        ZedLine::Event(ev) => {
            let converted = convert_zed_provider_event(zed_provider, Some(ev), state);
            enqueue_zed_sse_chunks(converted, buf_out);
        }
    }
}

/// Translate a Zed NDJSON/SSE completion stream into standard OpenAI SSE (`wrapZedCompletionStream`).
pub fn wrap_zed_completion_stream(
    response: reqwest::Response,
    zed_provider: &'static str,
    model: String,
) -> reqwest::Response {
    if !response.status().is_success() {
        return response;
    }
    let status = response.status().as_u16();
    let mut upstream = response.bytes_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

    tokio::spawn(async move {
        let mut state = init_zed_stream_state(zed_provider, &model);
        let mut buffer = String::new();
        let mut done = false;
        let mut out_frames: Vec<Bytes> = Vec::new();

        while !done {
            let Some(item) = upstream.next().await else {
                break;
            };
            match item {
                Ok(chunk) => {
                    buffer.push_str(&String::from_utf8_lossy(&chunk));
                    while let Some(pos) = buffer.find('\n') {
                        let line = buffer.get(..pos).unwrap_or("").to_string();
                        buffer.drain(..=pos);
                        process_zed_stream_line(
                            &line,
                            zed_provider,
                            &model,
                            &mut state,
                            &mut out_frames,
                            &mut done,
                        );
                        for frame in out_frames.drain(..) {
                            if tx.send(Ok(frame)).await.is_err() {
                                return;
                            }
                        }
                        if done {
                            return;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }

        if !done {
            if !buffer.is_empty() {
                let tail_line = std::mem::take(&mut buffer);
                process_zed_stream_line(
                    &tail_line,
                    zed_provider,
                    &model,
                    &mut state,
                    &mut out_frames,
                    &mut done,
                );
            }
            if !done {
                let tail = convert_zed_provider_event(zed_provider, None, &mut state);
                enqueue_zed_sse_chunks(tail, &mut out_frames);
                out_frames.push(Bytes::from_static(SSE_DONE.as_bytes()));
            }
            for frame in out_frames {
                if tx.send(Ok(frame)).await.is_err() {
                    return;
                }
            }
        }
    });

    build_sse_response(status, rx)
}

async fn resolve_zed_wire_provider(
    clients: &HttpClients,
    model: &str,
    credentials: &Credentials,
) -> &'static str {
    match resolve_zed_models(clients, credentials, false).await {
        Ok(Some(catalog)) => {
            let mut raw = catalog.raw_by_id.get(model).cloned();
            if raw.is_none() {
                if let Ok(Some(refreshed)) = resolve_zed_models(clients, credentials, true).await {
                    raw = refreshed.raw_by_id.get(model).cloned();
                }
            }
            let cat_provider = raw
                .as_ref()
                .and_then(|r| r.get("provider"))
                .and_then(Value::as_str);
            normalize_zed_provider(cat_provider, model)
        }
        Ok(None) => normalize_zed_provider(None, model),
        Err(err) => {
            tracing::warn!(
                provider = "zed",
                model = %model,
                error = %err,
                "Zed model catalog unavailable, inferring provider from model id"
            );
            normalize_zed_provider(None, model)
        }
    }
}

async fn execute_zed(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let zed_provider = resolve_zed_wire_provider(clients, req.model, req.credentials).await;
    let provider_request = build_zed_provider_request(
        zed_provider,
        req.model,
        &req.body,
        req.stream,
        req.credentials,
    )?;
    let payload = build_zed_completions_envelope(
        zed_provider,
        req.model,
        &req.body,
        provider_request,
        req.credentials,
    );
    let body_bytes = serde_json::to_vec(&payload)?;

    let app_version = registry::transport("zed")
        .and_then(|t| t.extra.get("appVersion"))
        .and_then(Value::as_str)
        .unwrap_or("0.200.0");

    let mut headers = IndexMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert(
        "Accept".to_string(),
        "application/x-ndjson, text/event-stream, */*".to_string(),
    );
    headers.insert("User-Agent".to_string(), "9router/zed".to_string());
    headers.insert("x-zed-version".to_string(), app_version.to_string());
    headers.insert(
        ZED_HEADER_CLIENT_SUPPORTS_STATUS.to_string(),
        "true".to_string(),
    );
    headers.insert(
        ZED_HEADER_CLIENT_SUPPORTS_STREAM_ENDED.to_string(),
        "true".to_string(),
    );
    if let Some(ov_headers) = req
        .provider_overrides
        .and_then(|o| o.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in ov_headers {
            if let Some(s) = v.as_str() {
                headers.insert(k.clone(), s.to_string());
            }
        }
    }

    let timeout = resolve_connect_timeout("zed", cfg, req.provider_overrides);
    let response = zed_llm_fetch(
        clients,
        req.credentials,
        reqwest::Method::POST,
        "/completions",
        &headers,
        Some(body_bytes),
        timeout,
    )
    .await?;

    let wrapped = if response.status().is_success() {
        wrap_zed_completion_stream(response, zed_provider, req.model.to_string())
    } else {
        response
    };

    let mut logged_headers = IndexMap::new();
    logged_headers.insert("Content-Type".to_string(), "application/json".to_string());
    logged_headers.insert(
        "Authorization".to_string(),
        "Bearer <zed-llm-token>".to_string(),
    );

    Ok(ExecuteResponse {
        response: wrapped,
        url: format!("{}/completions", zed_llm_base(req.credentials)),
        headers: logged_headers,
        transformed_body: payload,
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Xiaomi MiMo Dual-Route Executor (`xiaomi-mimo.js` + `shared/mimoAccount.js`)
// ─────────────────────────────────────────────────────────────────────────────

const MIMO_ACCOUNT_MODELS: &[&str] = &[
    "mimo-v2.6-pro",
    "mimo-v2.6-flash",
    "mimo-v2.6-pro-ultraspeed",
];

pub const MIMO_API_UA: &str =
    "miNative PC/Normal Windows_NT/10.0.19045 SDKV/1.0.0 DEVT/PC DEVS/Windows APP/miaccount_desktop APPV/0.1.0";
const MIMO_SSO_UA: &str = "MiClaw/1.0";
const MIMO_ACCOUNT_HOST: &str = "account.xiaomi.com";
const MIMO_COOKIE_TTL_MS: i64 = 30 * 60 * 1000;
const MIMO_SSO_TIMEOUT_SECS: u64 = 20;

#[derive(Debug, Clone)]
struct MimoCachedCookie {
    cookie: String,
    at_ms: i64,
}

static MIMO_COOKIE_CACHE: LazyLock<Mutex<HashMap<String, MimoCachedCookie>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static MIMO_COOKIE_LOCKS: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

static MIMO_NONCE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""nonce"\s*:\s*(\d+)"#).ok());

/// Strip a leading `provider/` prefix from a Xiaomi MiMo model id (`bareModel`).
pub fn xiaomi_mimo_bare_model(model: &str) -> &str {
    match model.find('/') {
        Some(idx) => model.get(idx + 1..).unwrap_or(model),
        None => model,
    }
}

/// Resolve the MiMo account-service cluster base URL (`resolveMimoServerBase`).
pub fn resolve_mimo_server_base(psd: &Map<String, Value>) -> &'static str {
    let region = psd
        .get("region")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    match region.as_str() {
        "cn" => "https://mimo-server-cn.xiaomimimo.com",
        "ams" => "https://mimo-server-ams.xiaomimimo.com",
        "ru" => "https://mimo-server-ru.xiaomimimo.com",
        "in" => "https://mimo-server-in.xiaomimimo.com",
        _ => "https://mimo-server-sgp.xiaomimimo.com",
    }
}

fn mimo_sid_for_region(region: &str) -> &'static str {
    match region.to_ascii_lowercase().as_str() {
        "cn" => "mimopc",
        "ams" => "mimoams",
        "ru" => "mimoru",
        "in" => "mimoin",
        _ => "mimosgp",
    }
}

fn mimo_direct_stored_cookie(psd: &Map<String, Value>) -> Option<String> {
    for key in ["__mimoAccountCookie", "mimoAccountCookie"] {
        if let Some(s) = psd
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_string());
        }
    }
    None
}

/// True when `model` + `credentials` should take the Xiaomi MiMo account-service cookie route.
pub fn is_xiaomi_mimo_account_route(
    model: &str,
    credentials: &Credentials,
    resolved_cookie: Option<&str>,
) -> bool {
    let bare = xiaomi_mimo_bare_model(model);
    if !MIMO_ACCOUNT_MODELS.contains(&bare) {
        return false;
    }
    resolved_cookie.is_some_and(|c| !c.is_empty())
        || mimo_direct_stored_cookie(&credentials.provider_specific_data).is_some()
        || credentials
            .psd_str("mimoPassToken")
            .is_some_and(|s| !s.is_empty())
}

/// Clear all cached Xiaomi MiMo account cookies (`invalidateMimoAccountCookieCache`).
pub fn invalidate_mimo_account_cookie_cache() {
    if let Ok(mut g) = MIMO_COOKIE_CACHE.lock() {
        g.clear();
    }
}

/// Percent-encode matching JS `encodeURIComponent` (leaves `A-Z a-z 0-9 - _ . ! ~ * ' ( )`).
fn encode_uri_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.as_bytes() {
        let keep = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(*byte as char);
        } else {
            out.push('%');
            let hex_chars = b"0123456789ABCDEF";
            out.push(hex_chars[(byte >> 4) as usize] as char);
            out.push(hex_chars[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Compute Xiaomi SSO Phase-2 `clientSign = encodeURIComponent(base64(sha1("nonce=...&...")))`.
pub fn mimo_signature_client_sign(nonce: &str, ssecurity: &str) -> String {
    let input = if ssecurity.trim().is_empty() {
        format!("nonce={nonce}")
    } else {
        format!("nonce={nonce}&{ssecurity}")
    };
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, input.as_bytes());
    let b64 = base64::engine::general_purpose::STANDARD.encode(digest.as_ref());
    encode_uri_component(&b64)
}

/// Format a cookie jar (`IndexMap<String, String>`) into a `Cookie` header string.
pub fn build_mimo_cookie_header(jar: &IndexMap<String, String>) -> String {
    jar.iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn absorb_set_cookie_headers(jar: &mut IndexMap<String, String>, headers: &HeaderMap) {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        let Ok(raw) = val.to_str() else {
            continue;
        };
        let first_pair = raw.trim().split(';').next().unwrap_or("");
        if let Some((name, value)) = first_pair.split_once('=') {
            let k = name.trim();
            let v = value.trim();
            if !k.is_empty() && !v.is_empty() {
                jar.insert(k.to_string(), v.to_string());
            }
        }
    }
}

fn mimo_desktop_cookie_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    #[cfg(target_os = "windows")]
    {
        Some(
            home.join("AppData")
                .join("Roaming")
                .join("Xiaomi MiMo")
                .join("Partitions")
                .join("xiaomi-account")
                .join("Network")
                .join("Cookies"),
        )
    }
    #[cfg(target_os = "macos")]
    {
        Some(
            home.join("Library")
                .join("Application Support")
                .join("Xiaomi MiMo")
                .join("Partitions")
                .join("xiaomi-account")
                .join("Network")
                .join("Cookies"),
        )
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        Some(
            home.join(".config")
                .join("Xiaomi MiMo")
                .join("Partitions")
                .join("xiaomi-account")
                .join("Network")
                .join("Cookies"),
        )
    }
}

async fn read_desktop_account_cookies() -> Option<IndexMap<String, String>> {
    let src = mimo_desktop_cookie_path()?;
    if !src.exists() {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let rand_id: u32 = rand::Rng::random(&mut rand::rng());
        let tmp = std::env::temp_dir().join(format!(
            "9r-mimo-cookies-{}-{rand_id:08x}.db",
            std::process::id()
        ));
        if std::fs::copy(&src, &tmp).is_err() {
            return None;
        }
        let result = (|| -> Option<IndexMap<String, String>> {
            let conn = rusqlite::Connection::open_with_flags(
                &tmp,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .ok()?;
            let mut stmt = conn
                .prepare("SELECT name, value FROM cookies WHERE host_key = ?1")
                .ok()?;
            let host_key = format!(".{MIMO_ACCOUNT_HOST}");
            let rows = stmt
                .query_map([host_key], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()?;
            let mut jar = IndexMap::new();
            for row in rows.flatten() {
                if !row.0.is_empty() && !row.1.is_empty() {
                    jar.insert(row.0, row.1);
                }
            }
            if jar.contains_key("passToken") {
                Some(jar)
            } else {
                None
            }
        })();
        let _ = std::fs::remove_file(&tmp);
        result
    })
    .await
    .ok()
    .flatten()
}

fn mimo_cookie_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    let Ok(mut map) = MIMO_COOKIE_LOCKS.lock() else {
        return Arc::new(tokio::sync::Mutex::new(()));
    };
    if map.len() > 256 {
        map.retain(|_, v| Arc::strong_count(v) > 1);
    }
    Arc::clone(
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
    )
}

async fn acquire_mimo_via_desktop_phases(
    clients: &HttpClients,
    pass_jar: &IndexMap<String, String>,
    credentials: &Credentials,
    region: &str,
) -> Option<String> {
    let is_cn = region.eq_ignore_ascii_case("cn");
    let sid = mimo_sid_for_region(region);
    let mut jar = pass_jar.clone();

    // PHASE 1: GET /pass/serviceLogin with ONLY {userId, passToken, cUserId}.
    let mut p1_jar = IndexMap::new();
    for key in ["userId", "passToken", "cUserId"] {
        if let Some(v) = jar.get(key).filter(|s| !s.is_empty()) {
            p1_jar.insert(key.to_string(), v.clone());
        }
    }
    let p1_url = format!(
        "https://{MIMO_ACCOUNT_HOST}/pass/serviceLogin?_locale=zh_CN&_snsNone=true&sid={}&_json=true",
        encode_uri_component(sid)
    );
    let p1_client = if is_cn {
        clients.direct().clone()
    } else {
        clients.client_for(&p1_url, Some(credentials)).ok()?
    };

    let p1_resp = tokio::time::timeout(
        Duration::from_secs(MIMO_SSO_TIMEOUT_SECS),
        p1_client
            .get(&p1_url)
            .header("Cookie", build_mimo_cookie_header(&p1_jar))
            .header("User-Agent", MIMO_SSO_UA)
            .header("Accept", "application/json")
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    let p1_status = p1_resp.status().as_u16();
    let p1_headers = p1_resp.headers().clone();
    let raw = p1_resp.text().await.unwrap_or_default();
    let clean = raw.strip_prefix("&&&START&&&").unwrap_or(&raw);
    let raw_nonce = MIMO_NONCE_RE
        .as_ref()
        .and_then(|re| re.captures(clean))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let parsed = serde_json::from_str::<Value>(clean).ok();
    let code = parsed
        .as_ref()
        .and_then(|j| j.get("code"))
        .and_then(Value::as_i64);
    let location = parsed
        .as_ref()
        .and_then(|j| j.get("location"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let ssecurity = parsed
        .as_ref()
        .and_then(|j| j.get("ssecurity"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let nonce = raw_nonce.or_else(|| {
        parsed.as_ref().and_then(|j| j.get("nonce")).and_then(|v| {
            v.as_str()
                .map(str::to_string)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        })
    });

    let (Some(0), Some(loc), Some(sec), Some(nonce_str)) = (code, location, ssecurity, nonce)
    else {
        tracing::warn!(
            provider = "xiaomi-mimo",
            sid = %sid,
            http = p1_status,
            code = ?code,
            "MiMo SSO phase1 failed"
        );
        return None;
    };
    absorb_set_cookie_headers(&mut jar, &p1_headers);

    // PHASE 2: clientSign redirect chain — CRITICAL: MUST NOT send any Cookie header!
    let sep = if loc.contains('?') { "&" } else { "?" };
    let mut current = format!(
        "{loc}{sep}clientSign={}",
        mimo_signature_client_sign(&nonce_str, sec)
    );

    let p2_direct_no_redirect = if is_cn {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .ok()
    } else {
        None
    };

    for _hop in 0..8 {
        let client = if let Some(ref direct_nr) = p2_direct_no_redirect {
            direct_nr.clone()
        } else {
            clients
                .no_redirect_client_for(&current, Some(credentials))
                .ok()?
        };
        let res = tokio::time::timeout(
            Duration::from_secs(MIMO_SSO_TIMEOUT_SECS),
            client
                .get(&current)
                .header("User-Agent", MIMO_SSO_UA)
                .send(),
        )
        .await
        .ok()?
        .ok()?;
        let status = res.status().as_u16();
        absorb_set_cookie_headers(&mut jar, res.headers());
        let next_loc = res
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if (300..400).contains(&status) {
            if let Some(l) = next_loc {
                if let Ok(resolved) = url::Url::parse(&current).and_then(|base| base.join(&l)) {
                    current = resolved.to_string();
                    continue;
                }
            }
        }
        break;
    }

    let sid_key = format!("{sid}_serviceToken");
    if !jar.contains_key("serviceToken") {
        if let Some(tok) = jar.get(&sid_key).cloned() {
            jar.insert("serviceToken".to_string(), tok);
        }
    }
    if !jar.contains_key("serviceToken") {
        tracing::warn!(provider = "xiaomi-mimo", sid = %sid, "MiMo SSO phase2 returned no serviceToken");
        return None;
    }

    let mut filtered = IndexMap::new();
    for (k, v) in jar {
        if v.is_empty() {
            continue;
        }
        if k == "serviceToken" || k == "userId" || k.ends_with("_ph") || k.ends_with("_slh") {
            filtered.insert(k, v);
        }
    }
    Some(build_mimo_cookie_header(&filtered))
}

/// Acquire (and cache for 30 minutes) the Xiaomi MiMo account-session `Cookie` header.
pub async fn get_mimo_account_cookie(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Option<String> {
    let psd = &credentials.provider_specific_data;
    if let Some(direct) = mimo_direct_stored_cookie(psd) {
        return Some(direct);
    }

    let api_base = resolve_mimo_server_base(psd);
    let pass_jar = if let Some(pt) = psd
        .get("mimoPassToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let mut jar = IndexMap::new();
        jar.insert("passToken".to_string(), pt.to_string());
        if let Some(uid) = psd
            .get("mimoUserId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            jar.insert("userId".to_string(), uid.to_string());
        }
        if let Some(cuid) = psd
            .get("mimoCUserId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            jar.insert("cUserId".to_string(), cuid.to_string());
        }
        jar
    } else {
        read_desktop_account_cookies().await?
    };

    let pass_token = pass_jar.get("passToken")?.as_str();
    let cache_key = sha256_hex(format!("{api_base}|{pass_token}").as_bytes());
    let now_ms = chrono::Utc::now().timestamp_millis();

    if let Some(hit) = MIMO_COOKIE_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&cache_key).cloned())
        .filter(|e| now_ms - e.at_ms < MIMO_COOKIE_TTL_MS)
    {
        return Some(hit.cookie);
    }

    let lock = mimo_cookie_lock(&cache_key);
    let _guard = lock.lock().await;

    let now_after = chrono::Utc::now().timestamp_millis();
    if let Some(hit) = MIMO_COOKIE_CACHE
        .lock()
        .ok()
        .and_then(|g| g.get(&cache_key).cloned())
        .filter(|e| now_after - e.at_ms < MIMO_COOKIE_TTL_MS)
    {
        return Some(hit.cookie);
    }

    let region = psd.get("region").and_then(Value::as_str).unwrap_or("sgp");
    let cookie = acquire_mimo_via_desktop_phases(clients, &pass_jar, credentials, region).await?;
    if let Ok(mut g) = MIMO_COOKIE_CACHE.lock() {
        if g.len() > 256 {
            g.clear();
        }
        g.insert(
            cache_key,
            MimoCachedCookie {
                cookie: cookie.clone(),
                at_ms: chrono::Utc::now().timestamp_millis(),
            },
        );
    }
    Some(cookie)
}

/// Build the account-route headers for `xiaomi-mimo` (`XiaomiMimoExecutor.buildHeaders`).
pub fn build_xiaomi_mimo_account_headers(
    cookie: &str,
    stream: bool,
    provider_overrides: Option<&Map<String, Value>>,
) -> IndexMap<String, String> {
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());
    headers.insert(
        "Accept".to_string(),
        if stream {
            "text/event-stream".to_string()
        } else {
            "application/json".to_string()
        },
    );
    headers.insert("User-Agent".to_string(), MIMO_API_UA.to_string());
    headers.insert("Cookie".to_string(), cookie.to_string());
    if let Some(ov_headers) = provider_overrides
        .and_then(|o| o.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in ov_headers {
            if let Some(s) = v.as_str() {
                headers.insert(k.clone(), s.to_string());
            }
        }
    }
    headers
}

/// Transform a `xiaomi-mimo` request body (`XiaomiMimoExecutor.transformRequest`).
///
/// On the account route, bridges `reasoning_effort` → `output_config.effort` (mapping `xhigh` → `high`)
/// and fills `temperature = 1.0` / `top_p = 0.95` defaults when unset.
pub fn transform_xiaomi_mimo_request(
    model: &str,
    body: Value,
    stream: bool,
    credentials: &Credentials,
    url: &str,
    is_account_route: bool,
) -> Value {
    let orig_reasoning_effort = body
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string);
    let orig_output_effort = body
        .get("output_config")
        .and_then(|oc| oc.get("effort"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let default_exec = DefaultExecutor::new("xiaomi-mimo");
    let mut out = default_exec.transform_request(model, body, stream, credentials, url);

    if is_account_route {
        if let Some(obj) = out.as_object_mut() {
            let raw_effort = obj
                .get("reasoning_effort")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or(orig_reasoning_effort)
                .or(orig_output_effort);
            if let Some(effort) = raw_effort.filter(|s| !s.is_empty()) {
                obj.shift_remove("reasoning_effort");
                let lower = effort.to_ascii_lowercase();
                let norm = if lower == "xhigh" {
                    "high".to_string()
                } else {
                    lower
                };
                let mut oc = obj
                    .get("output_config")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                oc.insert("effort".to_string(), Value::String(norm));
                obj.insert("output_config".to_string(), Value::Object(oc));
            }

            if obj.get("temperature").is_none_or(Value::is_null) {
                obj.insert("temperature".to_string(), json!(1.0));
            }
            if obj.get("top_p").is_none_or(Value::is_null) {
                obj.insert("top_p".to_string(), json!(0.95));
            }
        }
    }

    out
}

async fn send_post_with_standard_retries(
    clients: &HttpClients,
    timeout: Duration,
    url: &str,
    headers: &mut IndexMap<String, String>,
    body_bytes: Vec<u8>,
    credentials: &Credentials,
) -> Result<reqwest::Response, ExecutorError> {
    let dispatch_url = apply_relay_proxy_headers(url, headers, credentials);
    let mut retries_done = 0usize;
    let mut force_fresh = false;
    loop {
        let client = if force_fresh {
            clients
                .fresh_client_for(&dispatch_url, Some(credentials))
                .map_err(ExecutorError::Proxy)?
        } else {
            clients
                .client_for(&dispatch_url, Some(credentials))
                .map_err(ExecutorError::Proxy)?
        };
        let send_res = tokio::time::timeout(
            timeout,
            client
                .post(&dispatch_url)
                .headers(to_reqwest_header_map(headers))
                .body(body_bytes.clone())
                .send(),
        )
        .await;
        match send_res {
            Ok(Ok(resp)) => {
                let status = resp.status().as_u16();
                let (max_attempts, delay_ms) = match status {
                    502 => (3usize, 3000u64),
                    503 => (3, 2000),
                    504 => (2, 3000),
                    _ => (0, 0),
                };
                if max_attempts > 0 && retries_done < max_attempts {
                    retries_done += 1;
                    if status == 502 {
                        force_fresh = true;
                    }
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    continue;
                }
                return Ok(resp);
            }
            Ok(Err(err)) => {
                if retries_done < 3 {
                    retries_done += 1;
                    force_fresh = true;
                    tokio::time::sleep(Duration::from_millis(3000)).await;
                    continue;
                }
                return Err(ExecutorError::Transport(err.to_string()));
            }
            Err(_) => {
                if retries_done < 3 {
                    retries_done += 1;
                    force_fresh = true;
                    tokio::time::sleep(Duration::from_millis(3000)).await;
                    continue;
                }
                return Err(ExecutorError::Timeout(format!(
                    "Upstream did not send response headers within {} ms",
                    timeout.as_millis()
                )));
            }
        }
    }
}

async fn execute_xiaomi_mimo(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let timeout = resolve_connect_timeout("xiaomi-mimo", cfg, req.provider_overrides);
    let default_exec = DefaultExecutor::new("xiaomi-mimo");

    let wants_account = is_xiaomi_mimo_account_route(req.model, req.credentials, None);
    let acquired_cookie = if wants_account {
        get_mimo_account_cookie(clients, req.credentials).await
    } else {
        None
    };

    if let Some(cookie) = acquired_cookie {
        let url = format!(
            "{}/api/route/chat/completions",
            resolve_mimo_server_base(&req.credentials.provider_specific_data)
        );
        let transformed = transform_xiaomi_mimo_request(
            req.model,
            req.body.clone(),
            req.stream,
            req.credentials,
            &url,
            true,
        );
        let body_bytes = serde_json::to_vec(&transformed)?;
        let mut headers =
            build_xiaomi_mimo_account_headers(&cookie, req.stream, req.provider_overrides);

        let response = send_post_with_standard_retries(
            clients,
            timeout,
            &url,
            &mut headers,
            body_bytes.clone(),
            req.credentials,
        )
        .await?;

        // A cached session cookie can expire early — invalidate and retry once with a fresh cookie.
        if response.status().as_u16() == 401
            && mimo_direct_stored_cookie(&req.credentials.provider_specific_data).is_none()
        {
            invalidate_mimo_account_cookie_cache();
            if let Some(fresh_cookie) = get_mimo_account_cookie(clients, req.credentials).await {
                let mut retry_headers = build_xiaomi_mimo_account_headers(
                    &fresh_cookie,
                    req.stream,
                    req.provider_overrides,
                );
                let retry_resp = send_post_with_standard_retries(
                    clients,
                    timeout,
                    &url,
                    &mut retry_headers,
                    body_bytes,
                    req.credentials,
                )
                .await?;
                return Ok(ExecuteResponse {
                    response: retry_resp,
                    url,
                    headers: retry_headers,
                    transformed_body: transformed,
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
        }

        return Ok(ExecuteResponse {
            response,
            url,
            headers,
            transformed_body: transformed,
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Cloud API route (OpenAI `/v1/chat/completions` or Anthropic `/anthropic/v1/messages`).
    let url = default_exec.build_url(req.model, req.stream, 0, req.credentials)?;
    let transformed = transform_xiaomi_mimo_request(
        req.model,
        req.body.clone(),
        req.stream,
        req.credentials,
        &url,
        false,
    );
    let mut headers = default_exec.build_headers_for_url(
        req.credentials,
        req.stream,
        req.model,
        &transformed,
        &url,
        req.provider_overrides,
    );
    let body_bytes = serde_json::to_vec(&transformed)?;
    let response = send_post_with_standard_retries(
        clients,
        timeout,
        &url,
        &mut headers,
        body_bytes,
        req.credentials,
    )
    .await?;

    Ok(ExecuteResponse {
        response,
        url,
        headers,
        transformed_body: transformed,
        response_format: None,
        renamed_tool_names: None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Unit Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_expected_providers_only() {
        assert!(handles_provider("qoder"));
        assert!(handles_provider("qoder-cn"));
        assert!(handles_provider("zed"));
        assert!(handles_provider("xiaomi-mimo"));
        assert!(!handles_provider("openai"));
        assert!(!handles_provider("mimo-free"));
    }

    #[test]
    fn md5_rfc1321_test_vectors() {
        let cases = [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("a", "0cc175b9c0f1b6a831c399e269772661"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "c3fcd3d76192e4007dfb496cca67e13b",
            ),
            (
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                "d174ab98d277d9f5a5611c2c9f419d9f",
            ),
            (
                "12345678901234567890123456789012345678901234567890123456789012345678901234567890",
                "57edf4a22be3c955ac49da2e2107b67a",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(md5_hex(input.as_bytes()), expected, "input={input:?}");
        }
    }

    #[test]
    fn aes128_fips197_and_nist_cbc_vectors() {
        // FIPS 197 Appendix B single block
        let key: [u8; 16] = hex::decode("2b7e151628aed2a6abf7158809cf4f3c")
            .unwrap()
            .try_into()
            .unwrap();
        let pt_block: [u8; 16] = hex::decode("3243f6a8885a308d313198a2e0370734")
            .unwrap()
            .try_into()
            .unwrap();
        let ct_block = aes128_encrypt_block(&pt_block, &key);
        assert_eq!(hex::encode(ct_block), "3925841d02dc09fbdc118597196a0b32");

        // NIST SP 800-38A F.2.1 AES-128-CBC (first 4 blocks + PKCS#7 16-byte padding block)
        let iv: [u8; 16] = hex::decode("000102030405060708090a0b0c0d0e0f")
            .unwrap()
            .try_into()
            .unwrap();
        let pt = hex::decode(
            "6bc1bee22e409f96e93d7e117393172a\
             ae2d8a571e03ac9c9eb76fac45af8e51\
             30c81c46a35ce411e5fbc1191a0a52ef\
             f69f2445df4f9b17ad2b417be66c3710",
        )
        .unwrap();
        let ct = aes128_cbc_encrypt_pkcs7(&pt, &key, &iv);
        assert_eq!(ct.len(), 80); // 64 bytes plaintext + 16 bytes PKCS#7 pad
        assert_eq!(
            hex::encode(&ct[..64]),
            "7649abac8119b246cee98e9b12e9197d\
             5086cb9b507219ee95db113a917678b2\
             73bed6b8e3c1743b7116e69e22229516\
             3ff1caa1681fac09120eca307586e1a7"
        );
    }

    #[test]
    fn rsa_spki_parse_and_pkcs1_v15_encrypt_roundtrip() {
        // Verify QODER_RSA_PUBLIC_KEY parses cleanly as 1024-bit RSA (e = 65537).
        let qoder_key = parse_rsa_spki_pem(QODER_RSA_PUBLIC_KEY).expect("parse Qoder RSA key");
        assert_eq!(qoder_key.modulus_len, 128);
        assert_eq!(qoder_key.modulus.bit_len(), 1024);
        assert_eq!(
            qoder_key.exponent,
            BigUint::from_be_bytes(&[0x01, 0x00, 0x01])
        );
        let enc = rsa_pkcs1_v15_encrypt(&qoder_key, b"01234567-89ab-cd").unwrap();
        assert_eq!(enc.len(), 128);

        // Deterministic RSA round-trip with verified 63-bit primes p and q so n ≈ 2^126 < i128::MAX
        // (16-byte modulus >= 11 + 5 bytes for PKCS#1 v1.5) and extended Euclidean mod_inv stays in i128.
        let p: u128 = 9_223_372_036_854_775_783; // 2^63 - 25 (prime)
        let q: u128 = 9_223_372_036_854_775_643; // 2^63 - 165 (prime)
        let n: u128 = p * q;
        let phi: u128 = (p - 1) * (q - 1);
        let e: u128 = 65537;
        // Extended Euclidean modular inverse of e mod phi
        fn mod_inv(a: u128, m: u128) -> u128 {
            let (mut old_r, mut r) = (a as i128, m as i128);
            let (mut old_s, mut s) = (1i128, 0i128);
            while r != 0 {
                let q = old_r / r;
                (old_r, r) = (r, old_r - q * r);
                (old_s, s) = (s, old_s - q * s);
            }
            assert_eq!(old_r, 1);
            ((old_s % m as i128) + m as i128) as u128 % m
        }
        let d = mod_inv(e, phi);
        let n_big = BigUint::from_be_bytes(&n.to_be_bytes());
        let e_big = BigUint::from_be_bytes(&e.to_be_bytes());
        let d_big = BigUint::from_be_bytes(&d.to_be_bytes());
        let pub_key = RsaPublicKey {
            modulus: n_big.clone(),
            exponent: e_big,
            modulus_len: 16,
        };
        let msg = b"hello"; // 5 bytes -> k - 5 - 3 = 8 bytes of PS
        let ps = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let ct = rsa_pkcs1_v15_encrypt_with_ps(&pub_key, msg, &ps).unwrap();
        let decrypted =
            BigUint::mod_pow(&BigUint::from_be_bytes(&ct), &d_big, &n_big).to_be_bytes_padded(16);
        assert_eq!(&decrypted[0..2], &[0x00, 0x02]);
        assert_eq!(&decrypted[2..10], &ps);
        assert_eq!(decrypted[10], 0x00);
        assert_eq!(&decrypted[11..16], msg);
    }

    #[test]
    fn cosy_headers_complete_and_verifiable() {
        let creds = CosyCreds {
            user_id: "test-user-id",
            auth_token: "dt-test-token",
            name: "Test",
            email: "test@example.com",
            machine_id: "fixed-machine-id",
        };
        let url = "https://api3.qoder.sh/algo/api/v2/service/pro/sse/agent_chat_generation?FetchKeys=llm_model_result&AgentId=agent_common&Encode=1";
        let body = b"hello qoder";
        let headers = build_cosy_headers(body, url, &creds, None).unwrap();

        let required = [
            "Authorization",
            "Cosy-Key",
            "Cosy-User",
            "Cosy-Date",
            "Cosy-Version",
            "Cosy-Machineid",
            "Cosy-Machinetoken",
            "Cosy-Machinetype",
            "Cosy-Machineos",
            "Cosy-Clienttype",
            "Cosy-Clientip",
            "Cosy-Bodyhash",
            "Cosy-Bodylength",
            "Cosy-Sigpath",
            "Cosy-Data-Policy",
            "Cosy-Organization-Id",
            "Cosy-Organization-Tags",
            "Login-Version",
            "X-Request-Id",
        ];
        for k in required {
            assert!(headers.contains_key(k), "missing header {k}");
        }
        assert_eq!(
            headers["Cosy-Sigpath"],
            "/api/v2/service/pro/sse/agent_chat_generation"
        );
        assert_eq!(headers["Cosy-Bodyhash"], md5_hex(body));
        assert_eq!(headers["Cosy-Bodylength"], body.len().to_string());
        assert_eq!(headers["Cosy-Machineid"], "fixed-machine-id");
        assert_eq!(headers["Cosy-Machinetoken"], "fixed-machine-id");

        // Verify signature recomputation matches Authorization header
        let auth = &headers["Authorization"];
        assert!(auth.starts_with("Bearer COSY."));
        let parts: Vec<&str> = auth
            .strip_prefix("Bearer COSY.")
            .unwrap()
            .split('.')
            .collect();
        assert_eq!(parts.len(), 2);
        let expected_sig = compute_cosy_signature(
            parts[0],
            &headers["Cosy-Key"],
            &headers["Cosy-Date"],
            body,
            &headers["Cosy-Sigpath"],
        );
        assert_eq!(parts[1], expected_sig);

        // Signature override (image upload signs ASCII byte length while Bodyhash describes multipart bytes)
        let sig_body = body.len().to_string();
        let up_headers = build_cosy_headers(body, url, &creds, Some(sig_body.as_bytes())).unwrap();
        assert_eq!(up_headers["Cosy-Bodyhash"], md5_hex(body));
        let up_parts: Vec<&str> = up_headers["Authorization"]
            .strip_prefix("Bearer COSY.")
            .unwrap()
            .split('.')
            .collect();
        assert_eq!(
            up_parts[1],
            compute_cosy_signature(
                up_parts[0],
                &up_headers["Cosy-Key"],
                &up_headers["Cosy-Date"],
                sig_body.as_bytes(),
                &up_headers["Cosy-Sigpath"],
            )
        );
    }

    #[test]
    fn qoder_waf_encoding_and_inference_hosts() {
        assert_eq!(qoder_encode_body(b""), "");
        assert_eq!(qoder_encode_body(b"abcdef").len(), 8);
        assert_eq!(qoder_encode_body(b"hello").len(), 8);
        // Verify exact custom alphabet & rearrangement on "hello":
        // base64("hello") = "aGVsbG8=" (n=8, a=2) -> tail="8=" + mid="VsbG" + head="aG" = "8=VsbGaG"
        let encoded_hello = qoder_encode_body(b"hello");
        assert_eq!(encoded_hello.len(), 8);
        let allowed = "_doRTgHZBKcGVjlvpC,@aFSx#DPuNJme&i*MzLOEn)sUrthbf%Y^w.(kIQyXqWA!$";
        for ch in encoded_hello.chars() {
            assert!(allowed.contains(ch), "unexpected char {ch:?}");
        }
        assert!(encoded_hello.contains('$'));
        assert_eq!(encoded_hello, qoder_encode_body(b"hello"));
        assert_ne!(qoder_encode_body(b"abc"), qoder_encode_body(b"xyz"));

        // Regional & token-type inference base URLs
        let dt_creds = Credentials {
            access_token: Some(Secret::new("dt-abc")),
            ..Default::default()
        };
        let jt_creds = Credentials {
            access_token: Some(Secret::new("jt-xyz")),
            ..Default::default()
        };
        assert_eq!(
            qoder_inference_base(&dt_creds, QODER_REGION_INTL),
            "https://api3.qoder.sh"
        );
        assert_eq!(
            qoder_inference_base(&jt_creds, QODER_REGION_INTL),
            "https://api2.qoder.sh"
        );
        assert_eq!(
            qoder_inference_base(&jt_creds, QODER_REGION_CN),
            "https://gateway.qoder.com.cn"
        );
    }

    #[test]
    fn qoder_context_tier_selection_and_application() {
        let model_cfg = json!({
            "key": "qmodel_38max",
            "max_input_tokens": 180_000,
            "context_config": [
                { "name": "200K", "tokenCount": 200_000, "isDefault": true },
                { "name": "400K", "tokenCount": 400_000, "isDefault": false },
                { "name": "1M", "tokenCount": 1_000_000, "isDefault": false }
            ]
        });

        let small_msgs = vec![json!({ "role": "user", "content": "abcd".repeat(50_000) })];
        assert!(resolve_qoder_context_tier(&model_cfg, "", &small_msgs, &[], None, None).is_none());

        let med_msgs = vec![json!({ "role": "user", "content": "abcd".repeat(250_000) })];
        let med = resolve_qoder_context_tier(&model_cfg, "", &med_msgs, &[], None, None).unwrap();
        assert_eq!(med.tier.name, "400K");
        assert_eq!(med.reason, "auto:fits");

        let huge_msgs = vec![json!({ "role": "user", "content": "abcd".repeat(1_200_000) })];
        let huge = resolve_qoder_context_tier(&model_cfg, "", &huge_msgs, &[], None, None).unwrap();
        assert_eq!(huge.tier.name, "1M");
        assert_eq!(huge.reason, "auto:largest");

        let forced =
            resolve_qoder_context_tier(&model_cfg, "", &small_msgs, &[], Some("max"), None)
                .unwrap();
        assert_eq!(forced.tier.token_count, 1_000_000);
        assert_eq!(forced.reason, "forced:max");

        let mut payload = json!({
            "parameters": { "max_tokens": 32_768 },
            "chat_context": { "extra": { "context": [] } },
            "model_config": model_cfg
        });
        apply_qoder_context_tier(&mut payload, &forced.tier);
        assert_eq!(payload["parameters"]["context_length"], json!(1_000_000));
        assert_eq!(
            payload["chat_context"]["extra"]["ideModelConfigOverride"]["max_input_tokens"],
            json!(1_000_000)
        );
        assert_eq!(
            payload["model_config"]["max_input_tokens"],
            json!(1_000_000)
        );
    }

    #[test]
    fn qoder_queue_parsing_and_sse_coalescer() {
        // Doubly-nested 10605 queue payload
        let inner = json!({
            "isQueued": true,
            "modelKey": "auto",
            "queueCount": 0,
            "queueType": "p3",
            "retryAfterSeconds": 30,
            "serviceAvailable": false,
            "subCode": "RESOURCE_LIMIT",
            "waitTime": 30
        })
        .to_string();
        let nested =
            json!({ "code": "10605", "message": inner, "subCode": "RESOURCE_LIMIT" }).to_string();
        let info = parse_qoder_queue_info(&nested).expect("queue info");
        assert_eq!(info.is_queued, Some(true));
        assert_eq!(info.model_key.as_deref(), Some("auto"));
        assert_eq!(info.queue_type.as_deref(), Some("p3"));
        assert_eq!(compute_qoder_queue_delay_ms(Some(&info), false), 30_000);
        assert_eq!(
            compute_qoder_queue_delay_ms(
                Some(&QoderQueueInfo {
                    retry_after_seconds: Some(2.0),
                    ..Default::default()
                }),
                true
            ),
            30_000
        );
        assert!(!is_qoder_billing_block(&nested));
        assert!(is_qoder_billing_block(
            r#"{"code":"112","message":"Quota exhausted"}"#
        ));

        // SSE coalescer combines split finish_reason + choices:[] usage trailer into one terminal chunk + [DONE]
        let mut coalescer = QoderSseCoalescer::new("qoder/ultimate");
        let (f1, term1) = coalescer.handle_inner(
            r#"{"id":"cmpl-1","created":1700000000,"model":"ultimate","choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
        );
        assert!(!term1);
        assert_eq!(f1.len(), 1);
        assert!(f1[0].contains(r#""content":"Hi""#));

        let (f2, term2) = coalescer.handle_inner(
            r#"{"id":"cmpl-1","choices":[{"index":0,"delta":{"finish_reason":"stop"}}]}"#,
        );
        assert!(!term2);
        assert!(f2.is_empty());

        let (f3, term3) = coalescer.handle_inner(
            r#"{"id":"cmpl-1","choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_cache_hit_tokens":40}}"#,
        );
        assert!(term3);
        assert!(coalescer.done_emitted);
        assert_eq!(f3.len(), 2);
        let term_json: Value =
            serde_json::from_str(f3[0].strip_prefix("data: ").unwrap().trim()).unwrap();
        assert_eq!(term_json["choices"][0]["finish_reason"], json!("stop"));
        assert_eq!(term_json["usage"]["prompt_tokens"], json!(100));
        assert_eq!(term_json["usage"]["completion_tokens"], json!(20));
        assert_eq!(term_json["usage"]["total_tokens"], json!(120));
        assert_eq!(
            term_json["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(40)
        );
        assert_eq!(f3[1], SSE_DONE);
    }

    #[test]
    fn zed_token_cache_eviction_and_completions_envelope() {
        let mut creds = Credentials {
            access_token: Some(Secret::new("zed-secret-access-token-1234567890")),
            client_session_id: Some("thread-abc".to_string()),
            ..Default::default()
        };
        creds
            .provider_specific_data
            .insert("userId".into(), json!("user-42"));
        creds
            .provider_specific_data
            .insert("organizationId".into(), json!("org-99"));

        assert_eq!(
            build_zed_user_auth_header(&creds).unwrap(),
            "user-42 zed-secret-access-token-1234567890"
        );

        let key = zed_token_cache_key(&creds, "org-99");
        {
            let mut g = ZED_LLM_TOKEN_CACHE.lock().unwrap();
            g.insert(
                key.clone(),
                ZedCachedToken {
                    token: "cached-llm-jwt".to_string(),
                    expires_at_ms: chrono::Utc::now().timestamp_millis() + 60_000,
                },
            );
        }
        assert!(ZED_LLM_TOKEN_CACHE.lock().unwrap().contains_key(&key));

        // x-zed-expired-token triggers refresh + eviction
        let mut expired_headers = HeaderMap::new();
        expired_headers.insert(
            HeaderName::from_static(ZED_HEADER_EXPIRED_TOKEN),
            HeaderValue::from_static("true"),
        );
        assert!(should_refresh_zed_llm_token(200, &expired_headers));
        assert!(should_refresh_zed_llm_token(401, &HeaderMap::new()));
        assert!(!should_refresh_zed_llm_token(200, &HeaderMap::new()));

        invalidate_zed_llm_token(&creds);
        assert!(!ZED_LLM_TOKEN_CACHE.lock().unwrap().contains_key(&key));

        // Wire provider enum normalization
        assert_eq!(normalize_zed_provider(Some("Anthropic"), "x"), "anthropic");
        assert_eq!(normalize_zed_provider(Some("OpenAi"), "x"), "open_ai");
        assert_eq!(normalize_zed_provider(Some("Google"), "x"), "google");
        assert_eq!(normalize_zed_provider(Some("XAi"), "x"), "x_ai");
        assert_eq!(normalize_zed_provider(None, "claude-opus-4-6"), "anthropic");
        assert_eq!(normalize_zed_provider(None, "gemini-2.5-pro"), "google");
        assert_eq!(normalize_zed_provider(None, "grok-4"), "x_ai");
        assert_eq!(normalize_zed_provider(None, "gpt-5"), "open_ai");

        // Gemini provider_request strips safetySettings; Anthropic includes tool_result.is_error; envelope carries thread_id/prompt_id/intent/mode
        let chat_body = json!({
            "prompt_id": "prompt-7",
            "intent": "user_prompt",
            "mode": "normal",
            "messages": [
                { "role": "user", "content": "hi" }
            ]
        });
        let gem_req =
            build_zed_provider_request("google", "gemini-2.5-pro", &chat_body, true, &creds)
                .unwrap();
        assert!(gem_req.get("safetySettings").is_none());

        let env =
            build_zed_completions_envelope("google", "gemini-2.5-pro", &chat_body, gem_req, &creds);
        assert_eq!(env["thread_id"], json!("thread-abc"));
        assert_eq!(env["prompt_id"], json!("prompt-7"));
        assert_eq!(env["intent"], json!("user_prompt"));
        assert_eq!(env["mode"], json!("normal"));
        assert_eq!(env["provider"], json!("google"));
        assert_eq!(env["model"], json!("gemini-2.5-pro"));
        assert!(env["provider_request"].is_object());

        let tool_body = json!({
            "messages": [
                { "role": "user", "content": "list" },
                {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "ls", "arguments": "{}" }
                    }]
                },
                { "role": "tool", "tool_call_id": "call_1", "content": "README.md" }
            ]
        });
        let claude_req =
            build_zed_provider_request("anthropic", "claude-sonnet-4-5", &tool_body, true, &creds)
                .unwrap();
        let tool_result = claude_req["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().into_iter().flatten())
            .find(|b| b["type"] == "tool_result")
            .expect("tool_result block");
        assert_eq!(tool_result["is_error"], json!(false));
    }

    #[test]
    fn xiaomi_mimo_cookie_headers_and_effort_mapping() {
        let mut creds = Credentials::default();
        creds
            .provider_specific_data
            .insert("mimoPassToken".into(), json!("pass-123"));
        creds
            .provider_specific_data
            .insert("region".into(), json!("cn"));

        assert!(is_xiaomi_mimo_account_route("mimo-v2.6-pro", &creds, None));
        assert!(is_xiaomi_mimo_account_route(
            "xiaomi/mimo-v2.6-flash",
            &creds,
            None
        ));
        assert!(!is_xiaomi_mimo_account_route("mimo-v2.5-pro", &creds, None));
        assert_eq!(
            resolve_mimo_server_base(&creds.provider_specific_data),
            "https://mimo-server-cn.xiaomimimo.com"
        );

        let mut jar = IndexMap::new();
        jar.insert("serviceToken".to_string(), "svc-tok".to_string());
        jar.insert("userId".to_string(), "12345".to_string());
        jar.insert("empty".to_string(), String::new());
        let cookie_str = build_mimo_cookie_header(&jar);
        assert_eq!(cookie_str, "serviceToken=svc-tok; userId=12345");

        let headers = build_xiaomi_mimo_account_headers(&cookie_str, true, None);
        assert_eq!(headers["Cookie"], "serviceToken=svc-tok; userId=12345");
        assert_eq!(headers["User-Agent"], MIMO_API_UA);
        assert_eq!(headers["Accept"], "text/event-stream");
        assert!(!headers.contains_key("Authorization"));

        // reasoning_effort -> output_config.effort (xhigh -> high) + temperature/top_p defaults
        let body = json!({
            "messages": [{ "role": "user", "content": "solve" }],
            "reasoning_effort": "xhigh"
        });
        let transformed = transform_xiaomi_mimo_request(
            "mimo-v2.6-pro",
            body,
            true,
            &creds,
            "https://mimo-server-cn.xiaomimimo.com/api/route/chat/completions",
            true,
        );
        assert!(transformed.get("reasoning_effort").is_none());
        assert_eq!(transformed["output_config"]["effort"], json!("high"));
        assert_eq!(transformed["temperature"], json!(1.0));
        assert_eq!(transformed["top_p"], json!(0.95));

        // Cloud route leaves reasoning_effort untouched and omits account defaults
        let cloud_body = json!({
            "messages": [{ "role": "user", "content": "hi" }]
        });
        let cloud_out = transform_xiaomi_mimo_request(
            "mimo-v2.5-pro",
            cloud_body,
            true,
            &Credentials::default(),
            "https://api.xiaomimimo.com/v1/chat/completions",
            false,
        );
        assert!(cloud_out.get("output_config").is_none());
        assert!(cloud_out.get("temperature").is_none());

        // Verify clientSign deterministic SHA-1 + base64 + encodeURIComponent
        let sign = mimo_signature_client_sign("123456789", "ssec==");
        assert!(!sign.is_empty());
        assert!(!sign.contains('+'));
        assert!(!sign.contains('/'));
        assert!(!sign.contains('='));
    }

    #[tokio::test]
    async fn wrap_qoder_sse_handles_billing_block_and_clean_stream() {
        // First-frame billing block (code 112) maps to HTTP 403 JSON
        let billing_env = json!({
            "statusCodeValue": 403,
            "body": r#"{"code":"112","message":"Quota exhausted","pricingUrl":"https://qoder.sh/pricing"}"#
        });
        let raw_billing = build_synthetic_response(
            200,
            &HeaderMap::new(),
            reqwest::Body::from(format!("data: {billing_env}\n\n")),
        );
        let wrapped_billing = wrap_qoder_sse(raw_billing, "qoder/ultimate").await;
        assert_eq!(wrapped_billing.status().as_u16(), 403);
        let body: Value = wrapped_billing.json().await.unwrap();
        assert!(body["error"]["message"].as_str().unwrap().contains("112"));

        // Clean stream coalesces content + finish + usage into OpenAI SSE ending with [DONE]
        let chunk_env = json!({
            "statusCodeValue": 200,
            "body": r#"{"id":"q1","created":1700000001,"model":"ultimate","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#
        });
        let finish_env = json!({
            "statusCodeValue": 200,
            "body": r#"{"id":"q1","choices":[{"index":0,"delta":{"finish_reason":"stop"}}]}"#
        });
        let usage_env = json!({
            "statusCodeValue": 200,
            "body": r#"{"id":"q1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":4}}"#
        });
        let sse_body = format!("data: {chunk_env}\n\ndata: {finish_env}\n\ndata: {usage_env}\n\n");
        let raw_ok =
            build_synthetic_response(200, &HeaderMap::new(), reqwest::Body::from(sse_body));
        let wrapped_ok = wrap_qoder_sse(raw_ok, "qoder/ultimate").await;
        assert_eq!(wrapped_ok.status().as_u16(), 200);
        let out_text = wrapped_ok.text().await.unwrap();
        assert!(out_text.contains(r#""content":"Hello""#));
        assert!(out_text.contains(r#""finish_reason":"stop""#));
        assert!(out_text.contains(r#""total_tokens":16"#));
        assert!(out_text.contains("data: [DONE]"));
    }

    #[tokio::test]
    async fn wrap_zed_completion_stream_translates_claude_ndjson_to_openai_sse() {
        let lines = [
            json!({
                "event": {
                    "type": "message_start",
                    "message": { "id": "msg_z1", "model": "claude-sonnet-4-5", "usage": { "input_tokens": 10 } }
                }
            })
            .to_string(),
            json!({
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": { "type": "text_delta", "text": "Hello from Zed" }
                }
            })
            .to_string(),
            json!({
                "event": {
                    "type": "message_delta",
                    "delta": { "stop_reason": "end_turn" },
                    "usage": { "output_tokens": 5 }
                }
            })
            .to_string(),
            json!({ "status": "stream_ended" }).to_string(),
        ]
        .join("\n")
            + "\n";

        let raw = build_synthetic_response(200, &HeaderMap::new(), reqwest::Body::from(lines));
        let wrapped = wrap_zed_completion_stream(raw, "anthropic", "claude-sonnet-4-5".to_string());
        assert_eq!(wrapped.status().as_u16(), 200);
        let text = wrapped.text().await.unwrap();
        assert!(text.contains(r#""role":"assistant""#));
        assert!(text.contains(r#""content":"Hello from Zed""#));
        assert!(text.contains(r#""finish_reason":"stop""#));
        assert!(text.contains("data: [DONE]"));
    }
}

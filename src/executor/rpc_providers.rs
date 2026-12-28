//! Specialized RPC / protocol executors (`cursor`, `windsurf`, `trae`),
//! Cursor 3.34 DPoP session refresh, and Gemini 4 multi-hop long decode
//! (reference: `open-sse/executors/{cursor,windsurf,trae}.js`,
//! `open-sse/utils/{cursorProtobuf,cursorChecksum,cursorSession,dpop,geminiLongDecode}.js`,
//! `open-sse/services/cursorModels.js`).

use crate::config::RuntimeConfig;
use crate::executor::providers::{build_synthetic_json_response, build_synthetic_response};
use crate::executor::{
    DefaultExecutor, ExecuteRequest, ExecuteResponse, ExecutorError, HttpClients,
    RefreshedCredentials,
};
use crate::formats::Format;
use crate::registry;
use crate::secret::Secret;
use crate::types::Credentials;
use crate::usage::estimate_usage;
use base64::Engine;
use bytes::Bytes;
use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use flate2::write::GzEncoder;
use flate2::Compression;
use futures_util::StreamExt;
use indexmap::IndexMap;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;
use tokio_stream::wrappers::ReceiverStream;

/// Return `true` for providers handled by this RPC/protocol executor module.
pub fn handles_provider(provider: &str) -> bool {
    matches!(provider, "cursor" | "windsurf" | "trae")
}

/// Dispatch `cursor`, `windsurf`, or `trae` upstream execution.
pub async fn execute_provider(
    provider: &str,
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    match provider {
        "cursor" => execute_cursor(clients, cfg, req).await,
        "windsurf" => execute_windsurf(clients, cfg, req).await,
        "trae" => execute_trae(clients, cfg, req).await,
        other => Err(ExecutorError::Config(format!(
            "rpc_providers does not handle provider: {other}"
        ))),
    }
}

fn header_map_from_index(headers: &IndexMap<String, String>) -> HeaderMap {
    let mut hmap = HeaderMap::new();
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            hmap.insert(hn, hv);
        }
    }
    hmap
}

fn apply_override_headers(
    headers: &mut IndexMap<String, String>,
    overrides: Option<&Map<String, Value>>,
) {
    if let Some(ov_headers) = overrides
        .and_then(|o| o.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in ov_headers {
            if let Some(s) = v.as_str() {
                headers.insert(k.clone(), s.to_string());
            }
        }
    }
}

fn sse_response_headers() -> HeaderMap {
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
        reqwest::header::CONNECTION,
        HeaderValue::from_static("keep-alive"),
    );
    headers
}

fn format_openai_sse_chunk(
    id: &str,
    created: i64,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
    usage: Option<&Value>,
) -> String {
    let mut obj = Map::new();
    obj.insert("id".into(), json!(id));
    obj.insert("object".into(), json!("chat.completion.chunk"));
    obj.insert("created".into(), json!(created));
    obj.insert("model".into(), json!(model));
    obj.insert(
        "choices".into(),
        json!([{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]),
    );
    if let Some(u) = usage {
        obj.insert("usage".into(), u.clone());
    }
    let serialized = serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into());
    format!("data: {serialized}\n\n")
}

// ═════════════════════════════════════════════════════════════════════════════
// 1. PROTOBUF WIRE CODEC & CONNECT-RPC ENVELOPE FRAMING (`cursorProtobuf.js`)
// ═════════════════════════════════════════════════════════════════════════════

pub const WIRE_VARINT: u8 = 0;
pub const WIRE_FIXED64: u8 = 1;
pub const WIRE_LEN: u8 = 2;
pub const WIRE_FIXED32: u8 = 5;

pub const COMPRESS_FLAG_NONE: u8 = 0x00;
pub const COMPRESS_FLAG_GZIP: u8 = 0x01;
pub const COMPRESS_FLAG_TRAILER: u8 = 0x02;
pub const COMPRESS_FLAG_GZIP_TRAILER: u8 = 0x03;

const MAX_DECOMPRESS_BYTES: u64 = 64 * 1024 * 1024;

/// Decoded protobuf field value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtoValue {
    Varint(u64),
    Bytes(Vec<u8>),
    Fixed64([u8; 8]),
    Fixed32([u8; 4]),
}

impl ProtoValue {
    pub fn as_varint(&self) -> Option<u64> {
        match self {
            Self::Varint(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<String> {
        self.as_bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Fixed64(b) => Some(f64::from_le_bytes(*b)),
            _ => None,
        }
    }
}

/// Encode an unsigned 64-bit integer as protobuf base-128 varint.
pub fn encode_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    while value >= 0x80 {
        out.push(((value as u8) & 0x7F) | 0x80);
        value >>= 7;
    }
    out.push((value as u8) & 0x7F);
    out
}

/// ZigZag encode a signed 64-bit integer (`sint64`).
pub fn encode_zigzag_i64(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

/// ZigZag decode an unsigned 64-bit integer back into `sint64`.
pub fn decode_zigzag_i64(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

/// Decode a protobuf varint starting at `offset`. Returns `(value, next_offset)`.
pub fn decode_varint(buf: &[u8], mut offset: usize) -> Option<(u64, usize)> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while let Some(&b) = buf.get(offset) {
        offset += 1;
        if shift >= 64 {
            return None;
        }
        result |= u64::from(b & 0x7F) << shift;
        if (b & 0x80) == 0 {
            return Some((result, offset));
        }
        shift += 7;
    }
    None
}

pub fn encode_field_varint(field_num: u32, value: u64) -> Vec<u8> {
    let tag = (u64::from(field_num) << 3) | u64::from(WIRE_VARINT);
    let mut out = encode_varint(tag);
    out.extend_from_slice(&encode_varint(value));
    out
}

pub fn encode_field_bytes(field_num: u32, data: &[u8]) -> Vec<u8> {
    let tag = (u64::from(field_num) << 3) | u64::from(WIRE_LEN);
    let mut out = encode_varint(tag);
    out.extend_from_slice(&encode_varint(data.len() as u64));
    out.extend_from_slice(data);
    out
}

pub fn encode_field_str(field_num: u32, value: &str) -> Vec<u8> {
    encode_field_bytes(field_num, value.as_bytes())
}

pub fn encode_field_fixed64_f64(field_num: u32, value: f64) -> Vec<u8> {
    let tag = (u64::from(field_num) << 3) | u64::from(WIRE_FIXED64);
    let mut out = encode_varint(tag);
    out.extend_from_slice(&value.to_le_bytes());
    out
}

/// Encode `BidiRequestId { field 1: string request_id }`.
pub fn encode_bidi_request_id(request_id: &str) -> Vec<u8> {
    encode_field_str(1, request_id)
}

/// Decode `BidiRequestId { field 1: string request_id }`.
pub fn decode_bidi_request_id(data: &[u8]) -> Option<String> {
    let msg = decode_message(data);
    msg.get(&1)?.first()?.as_str()
}

/// Decode one protobuf field from `buf` starting at `offset`.
pub fn decode_field(buf: &[u8], offset: usize) -> Option<(u32, u8, ProtoValue, usize)> {
    let (tag, pos1) = decode_varint(buf, offset)?;
    let field_num = u32::try_from(tag >> 3).ok()?;
    let wire_type = (tag & 0x07) as u8;
    match wire_type {
        WIRE_VARINT => {
            let (v, next) = decode_varint(buf, pos1)?;
            Some((field_num, wire_type, ProtoValue::Varint(v), next))
        }
        WIRE_LEN => {
            let (len_u64, pos2) = decode_varint(buf, pos1)?;
            let len = usize::try_from(len_u64).ok()?;
            let end = pos2.checked_add(len)?;
            let slice = buf.get(pos2..end)?;
            Some((field_num, wire_type, ProtoValue::Bytes(slice.to_vec()), end))
        }
        WIRE_FIXED64 => {
            let end = pos1.checked_add(8)?;
            let slice = buf.get(pos1..end)?;
            let arr: [u8; 8] = slice.try_into().ok()?;
            Some((field_num, wire_type, ProtoValue::Fixed64(arr), end))
        }
        WIRE_FIXED32 => {
            let end = pos1.checked_add(4)?;
            let slice = buf.get(pos1..end)?;
            let arr: [u8; 4] = slice.try_into().ok()?;
            Some((field_num, wire_type, ProtoValue::Fixed32(arr), end))
        }
        _ => None,
    }
}

/// Decode all fields of a protobuf message into `field_number -> Vec<ProtoValue>`.
pub fn decode_message(data: &[u8]) -> BTreeMap<u32, Vec<ProtoValue>> {
    let mut fields: BTreeMap<u32, Vec<ProtoValue>> = BTreeMap::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let Some((field_num, _, value, next)) = decode_field(data, pos) else {
            break;
        };
        if next <= pos {
            break;
        }
        fields.entry(field_num).or_default().push(value);
        pos = next;
    }
    fields
}

/// Wrap payload in a 5-byte ConnectRPC envelope (`[flags, u32be len]`).
pub fn wrap_connect_rpc_frame(payload: &[u8], compress: bool) -> Vec<u8> {
    let (flags, body): (u8, Vec<u8>) = if compress {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        if enc.write_all(payload).is_ok() {
            match enc.finish() {
                Ok(gz) => (COMPRESS_FLAG_GZIP, gz),
                Err(_) => (COMPRESS_FLAG_NONE, payload.to_vec()),
            }
        } else {
            (COMPRESS_FLAG_NONE, payload.to_vec())
        }
    } else {
        (COMPRESS_FLAG_NONE, payload.to_vec())
    };

    let len = body.len() as u32;
    let mut frame = Vec::with_capacity(5 + body.len());
    frame.push(flags);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&body);
    frame
}

fn read_bounded<R: Read>(reader: R) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(MAX_DECOMPRESS_BYTES).read_to_end(&mut out)?;
    Ok(out)
}

/// Decompress a ConnectRPC frame payload using gzip (`0x1f 0x8b`), zlib (`0x78`),
/// or raw deflate fallback (`decompressPayload` in `cursor.js:397-439`).
pub fn decompress_connect_payload(payload: &[u8], flags: u8) -> Vec<u8> {
    if payload.len() > 10 && payload.first() == Some(&0x7b) && payload.get(1) == Some(&0x22) {
        if let Ok(text) = std::str::from_utf8(payload) {
            if text.starts_with("{\"error\"") {
                return payload.to_vec();
            }
        }
    }

    if matches!(
        flags,
        COMPRESS_FLAG_GZIP | COMPRESS_FLAG_TRAILER | COMPRESS_FLAG_GZIP_TRAILER
    ) {
        if let Ok(gz) = read_bounded(GzDecoder::new(payload)) {
            if !gz.is_empty() || payload.is_empty() {
                return gz;
            }
        }
        if let Ok(zl) = read_bounded(ZlibDecoder::new(payload)) {
            if !zl.is_empty() {
                return zl;
            }
        }
        if let Ok(raw) = read_bounded(DeflateDecoder::new(payload)) {
            if !raw.is_empty() {
                return raw;
            }
        }
    }
    payload.to_vec()
}

/// One decoded ConnectRPC frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectRpcFrame {
    pub flags: u8,
    pub length: usize,
    pub payload: Vec<u8>,
    pub consumed: usize,
}

/// Parse one ConnectRPC frame from `buf` if complete.
pub fn parse_connect_rpc_frame(buf: &[u8]) -> Option<ConnectRpcFrame> {
    let header = buf.get(0..5)?;
    let flags = *header.first()?;
    let len_bytes: [u8; 4] = header.get(1..5)?.try_into().ok()?;
    let length = u32::from_be_bytes(len_bytes) as usize;
    let end = 5usize.checked_add(length)?;
    let raw_payload = buf.get(5..end)?;
    let payload = decompress_connect_payload(raw_payload, flags);
    Some(ConnectRpcFrame {
        flags,
        length,
        payload,
        consumed: end,
    })
}

/// Parsed ConnectRPC trailer error (`cursorConnectTrailerError` in `cursorSession.js:145-168`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorTrailerError {
    pub message: String,
    pub auth: bool,
}

pub fn cursor_connect_trailer_error(payload: &[u8]) -> Option<CursorTrailerError> {
    if payload.is_empty() {
        return None;
    }
    let decoded = if payload.first() == Some(&0x1f) && payload.get(1) == Some(&0x8b) {
        read_bounded(GzDecoder::new(payload)).ok()?
    } else {
        payload.to_vec()
    };
    let text = std::str::from_utf8(&decoded).ok()?.trim();
    if !text.starts_with('{') {
        return None;
    }
    let parsed: Value = serde_json::from_str(text).ok()?;
    let err = parsed.get("error")?.as_object()?;
    let debug = err
        .get("details")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|d| d.get("debug"))
        .and_then(Value::as_object);
    let code = debug
        .and_then(|d| d.get("error"))
        .and_then(Value::as_str)
        .or_else(|| err.get("code").and_then(Value::as_str))
        .unwrap_or("");
    let detail = debug
        .and_then(|d| d.get("details"))
        .and_then(|det| {
            det.get("detail")
                .or_else(|| det.get("title"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let parts: Vec<&str> = [code, detail]
        .into_iter()
        .filter(|s| !s.is_empty() && *s != "Error")
        .collect();
    let message = if !parts.is_empty() {
        parts.join(": ")
    } else {
        let m = err.get("message").and_then(Value::as_str).unwrap_or("");
        if !m.is_empty() && m != "Error" {
            m.to_string()
        } else if !code.is_empty() {
            code.to_string()
        } else {
            return None;
        }
    };
    let auth = code == "ERROR_NOT_LOGGED_IN"
        || err.get("code").and_then(Value::as_str) == Some("unauthenticated");
    Some(CursorTrailerError { message, auth })
}

// ═════════════════════════════════════════════════════════════════════════════
// 2. CURSOR EXECUTOR + CHECKSUM + PROTOBUF + AGENT SERVICE + DPOP REFRESH
// ═════════════════════════════════════════════════════════════════════════════

pub const CURSOR_SAFE_STORAGE_PREFIX: &str = "cursor-safe-storage:v1:";
pub const CURSOR_SESSION_REFRESH_PREFIX: &str = "session_rt_";
pub const CURSOR_TOKEN_URL: &str = "https://api2.cursor.sh/oauth/token";
const CURSOR_CHAT_URL: &str =
    "https://api2.cursor.sh/aiserver.v1.ChatService/StreamUnifiedChatWithTools";
const CURSOR_AGENT_ENDPOINT: &str = "https://agent.api5.cursor.sh";
const CURSOR_AGENT_RUN_PATH: &str = "/agent.v1.AgentService/Run";
const CURSOR_MODELS_PATH: &str = "/agent.v1.AgentService/GetUsableModels";
const CURSOR_REFRESH_LEAD_MS: i64 = 60_000;
const CURSOR_TAIL_ONLY_THRESHOLD_DEFAULT: usize = 80;
const CURSOR_EMPTY_TURN_MAX_RETRIES_DEFAULT: usize = 1;
const CURSOR_MODELS_CACHE_TTL_MS: i64 = 5 * 60 * 1000;

const CLIENT_SIDE_TOOL_V2_MCP: u64 = 19;
const CURSOR_ROLE_USER: u64 = 1;
const CURSOR_ROLE_ASSISTANT: u64 = 2;
const UNIFIED_MODE_CHAT: u64 = 1;
const UNIFIED_MODE_AGENT: u64 = 2;
const THINKING_LEVEL_UNSPECIFIED: u64 = 0;
const THINKING_LEVEL_MEDIUM: u64 = 1;
const THINKING_LEVEL_HIGH: u64 = 2;

pub fn is_encrypted_cursor_secret(value: Option<&str>) -> bool {
    value.is_some_and(|s| s.starts_with(CURSOR_SAFE_STORAGE_PREFIX))
}

pub fn cursor_access_token_expires_at_ms(token: &str) -> Option<i64> {
    let mut parts = token.split('.');
    let _hdr = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let payload: Value = serde_json::from_slice(&decoded).ok()?;
    payload.get("exp").and_then(Value::as_i64).map(|s| s * 1000)
}

fn cursor_dpop_jwk_from_value(raw: &Value) -> Option<Value> {
    let is_valid = |v: &Value| {
        v.get("kty").and_then(Value::as_str) == Some("EC")
            && v.get("crv").and_then(Value::as_str) == Some("P-256")
            && v.get("x").and_then(Value::as_str).is_some()
            && v.get("y").and_then(Value::as_str).is_some()
            && v.get("d").and_then(Value::as_str).is_some()
    };
    if is_valid(raw) {
        return Some(json!({
            "kty": raw.get("kty")?,
            "crv": raw.get("crv")?,
            "x": raw.get("x")?,
            "y": raw.get("y")?,
            "d": raw.get("d")?,
        }));
    }
    if raw.get("kind").and_then(Value::as_str) == Some("webcrypto-p256") {
        let pub_jwk = raw.get("publicJwk")?;
        let d = raw.get("privateKeyD")?.as_str()?;
        let merged = json!({
            "kty": pub_jwk.get("kty")?,
            "crv": pub_jwk.get("crv")?,
            "x": pub_jwk.get("x")?,
            "y": pub_jwk.get("y")?,
            "d": d,
        });
        if is_valid(&merged) {
            return Some(merged);
        }
    }
    None
}

pub fn cursor_session_needs_refresh(credentials: &Credentials, now_ms: i64) -> bool {
    let Some(rt) = credentials.refresh_token.as_ref().map(Secret::expose) else {
        return false;
    };
    if !rt.starts_with(CURSOR_SESSION_REFRESH_PREFIX) {
        return false;
    }
    let has_jwk = credentials
        .provider_specific_data
        .get("dpopJwk")
        .and_then(cursor_dpop_jwk_from_value)
        .is_some();
    if !has_jwk {
        return false;
    }
    let exp_ms = credentials
        .access_token_str()
        .and_then(cursor_access_token_expires_at_ms)
        .or_else(|| {
            credentials
                .expires_at
                .as_deref()
                .and_then(crate::util::parse_iso_ms)
        });
    exp_ms.is_some_and(|exp| exp - now_ms <= CURSOR_REFRESH_LEAD_MS)
}

/// SHA-256 hex digest of `input + salt` (`generateHashed64Hex`).
pub fn generate_hashed_64_hex(input: &str, salt: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hasher.update(salt.as_bytes());
    hex::encode(hasher.finalize())
}

/// RFC 4122 UUID v5 with DNS namespace (`uuidv5(authToken, uuidv5.DNS)`).
pub fn generate_cursor_session_id(auth_token: &str) -> String {
    const DNS_NS: [u8; 16] = [
        0x6b, 0xa7, 0xb8, 0x10, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30,
        0xc8,
    ];
    let mut buf = Vec::with_capacity(16 + auth_token.len());
    buf.extend_from_slice(&DNS_NS);
    buf.extend_from_slice(auth_token.as_bytes());
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &buf);
    let mut bytes = [0u8; 16];
    if let Some(first16) = digest.as_ref().get(0..16) {
        bytes.copy_from_slice(first16);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Generate `x-cursor-checksum` using the Jyh cipher (`generateCursorChecksum`).
pub fn generate_cursor_checksum(machine_id: &str) -> String {
    let ts = (chrono::Utc::now().timestamp_millis().max(0) / 1_000_000) as u64;
    let mut bytes = [
        ((ts >> 40) & 0xFF) as u8,
        ((ts >> 32) & 0xFF) as u8,
        ((ts >> 24) & 0xFF) as u8,
        ((ts >> 16) & 0xFF) as u8,
        ((ts >> 8) & 0xFF) as u8,
        (ts & 0xFF) as u8,
    ];
    let mut t: u8 = 165;
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (*b ^ t).wrapping_add((i % 256) as u8);
        t = *b;
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    format!("{encoded}{machine_id}")
}

/// Build full Cursor ConnectRPC/HTTP2 headers (`buildCursorHeaders`).
pub fn build_cursor_headers(
    access_token: &str,
    machine_id: Option<&str>,
    ghost_mode: bool,
) -> Result<IndexMap<String, String>, ExecutorError> {
    if is_encrypted_cursor_secret(Some(access_token)) {
        return Err(ExecutorError::Config(
            "Cursor access token is still encrypted at rest (cursor-safe-storage). Import the decrypted session."
                .into(),
        ));
    }
    let clean_token = access_token
        .split_once("::")
        .map(|(_, tok)| tok)
        .unwrap_or(access_token);
    let effective_machine_id = machine_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| generate_hashed_64_hex(clean_token, "machineId"));
    let session_id = generate_cursor_session_id(clean_token);
    let client_key = generate_hashed_64_hex(clean_token, "");
    let checksum = generate_cursor_checksum(&effective_machine_id);
    let os = match std::env::consts::OS {
        "windows" => "windows",
        "macos" => "macos",
        _ => "linux",
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "aarch64",
        _ => "x64",
    };

    let mut headers = IndexMap::new();
    headers.insert("authorization".into(), format!("Bearer {clean_token}"));
    headers.insert("connect-accept-encoding".into(), "gzip".into());
    headers.insert("connect-protocol-version".into(), "1".into());
    headers.insert("content-type".into(), "application/connect+proto".into());
    headers.insert("te".into(), "trailers".into());
    headers.insert("user-agent".into(), "connect-es/1.6.1".into());
    headers.insert(
        "x-amzn-trace-id".into(),
        format!("Root={}", uuid::Uuid::new_v4()),
    );
    headers.insert("x-client-key".into(), client_key);
    headers.insert("x-cursor-checksum".into(), checksum);
    headers.insert("x-cursor-client-version".into(), "3.12.17".into());
    headers.insert(
        "x-cursor-client-commit".into(),
        "0fb762053c34788bb7760d5673f8a6d4c8589d50".into(),
    );
    headers.insert("x-cursor-client-type".into(), "ide".into());
    headers.insert("x-cursor-client-os".into(), os.into());
    headers.insert("x-cursor-client-arch".into(), arch.into());
    headers.insert("x-cursor-client-device-type".into(), "desktop".into());
    headers.insert(
        "x-cursor-config-version".into(),
        uuid::Uuid::new_v4().to_string(),
    );
    headers.insert("x-cursor-timezone".into(), "UTC".into());
    headers.insert(
        "x-ghost-mode".into(),
        if ghost_mode { "true" } else { "false" }.into(),
    );
    headers.insert("x-request-id".into(), uuid::Uuid::new_v4().to_string());
    headers.insert("x-session-id".into(), session_id);
    Ok(headers)
}

// ─── Cursor 3.34 DPoP `session_rt_` refresh (`ring::signature::EcdsaKeyPair`) ───

fn decode_p256_coord_32(b64: &str) -> Result<[u8; 32], String> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(b64))
        .map_err(|e| format!("invalid base64url P-256 coordinate: {e}"))?;
    if raw.len() > 32 {
        return Err("P-256 coordinate exceeds 32 bytes".into());
    }
    let mut out = [0u8; 32];
    let offset = 32 - raw.len();
    if let Some(dst) = out.get_mut(offset..) {
        dst.copy_from_slice(&raw);
    }
    Ok(out)
}

/// Sign an RFC 9449 DPoP proof JWT (ES256 raw R||S) using `ring::signature::EcdsaKeyPair`.
pub fn sign_cursor_dpop_proof_es256(
    jwk: &Value,
    url: &str,
    jti: &str,
    iat: i64,
    nonce: Option<&str>,
) -> Result<String, String> {
    let norm = cursor_dpop_jwk_from_value(jwk)
        .ok_or_else(|| "DPoP key must be a valid EC P-256 private JWK".to_string())?;
    let x_str = norm
        .get("x")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing x".to_string())?;
    let y_str = norm
        .get("y")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing y".to_string())?;
    let d_str = norm
        .get("d")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing d".to_string())?;

    let x_bytes = decode_p256_coord_32(x_str)?;
    let y_bytes = decode_p256_coord_32(y_str)?;
    let d_bytes = decode_p256_coord_32(d_str)?;

    // RFC 5958 PKCS#8 v1 PrivateKeyInfo DER for EC P-256 (138 bytes)
    let mut pkcs8 = Vec::with_capacity(138);
    pkcs8.extend_from_slice(&[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D,
        0x02, 0x01, 0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07, 0x04, 0x6D, 0x30,
        0x6B, 0x02, 0x01, 0x01, 0x04, 0x20,
    ]);
    pkcs8.extend_from_slice(&d_bytes);
    pkcs8.extend_from_slice(&[0xA1, 0x44, 0x03, 0x42, 0x00, 0x04]);
    pkcs8.extend_from_slice(&x_bytes);
    pkcs8.extend_from_slice(&y_bytes);

    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        .map_err(|e| format!("ECDSA P-256 key parse failed: {e}"))?;

    let parsed = url::Url::parse(url).map_err(|e| format!("invalid DPoP url: {e}"))?;
    let htu = format!("{}{}", parsed.origin().ascii_serialization(), parsed.path());

    let header = json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": { "kty": "EC", "crv": "P-256", "x": x_str, "y": y_str },
    });
    let mut claims = Map::new();
    claims.insert("jti".into(), json!(jti));
    claims.insert("htm".into(), json!("POST"));
    claims.insert("htu".into(), json!(htu));
    claims.insert("iat".into(), json!(iat));
    if let Some(n) = nonce.filter(|s| !s.is_empty()) {
        claims.insert("nonce".into(), json!(n));
    }

    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let h_enc = b64.encode(serde_json::to_vec(&header).map_err(|e| e.to_string())?);
    let c_enc = b64.encode(serde_json::to_vec(&Value::Object(claims)).map_err(|e| e.to_string())?);
    let signing_input = format!("{h_enc}.{c_enc}");
    let sig = key_pair
        .sign(&rng, signing_input.as_bytes())
        .map_err(|_| "ES256 signing failed".to_string())?;
    let sig_enc = b64.encode(sig.as_ref());
    Ok(format!("{signing_input}.{sig_enc}"))
}

fn random_jti() -> String {
    let mut buf = [0u8; 24];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// Cursor 3.34 DPoP `session_rt_` token refresh (`refreshCursorSession` in `cursorSession.js` + `cursor.js`).
pub async fn refresh_cursor_dpop(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Option<RefreshedCredentials> {
    let refresh_token = credentials
        .refresh_token
        .as_ref()
        .map(Secret::expose)
        .filter(|s| s.starts_with(CURSOR_SESSION_REFRESH_PREFIX))?;

    let Some(raw_jwk) = credentials.provider_specific_data.get("dpopJwk") else {
        tracing::warn!("cursor: session refresh failed: cursor_dpop_key_missing");
        return None;
    };
    let Some(jwk) = cursor_dpop_jwk_from_value(raw_jwk) else {
        tracing::warn!("cursor: session refresh failed: invalid dpopJwk");
        return None;
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let proof = match sign_cursor_dpop_proof_es256(
        &jwk,
        CURSOR_TOKEN_URL,
        &random_jti(),
        now_ms / 1000,
        None,
    ) {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(error = %e, "cursor: DPoP proof signing failed");
            return None;
        }
    };

    let client = clients
        .client_for(CURSOR_TOKEN_URL, Some(credentials))
        .ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(20),
        client
            .post(CURSOR_TOKEN_URL)
            .header("content-type", "application/json")
            .header("DPoP", proof)
            .json(&json!({
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
            }))
            .send(),
    )
    .await
    .ok()?
    .ok()?;

    if !resp.status().is_success() {
        tracing::warn!(
            status = resp.status().as_u16(),
            "cursor: session refresh HTTP error"
        );
        return None;
    }

    let body: Value = resp.json().await.ok()?;
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let next_refresh = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(refresh_token);
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .or_else(|| {
            cursor_access_token_expires_at_ms(access_token)
                .map(|exp_ms| ((exp_ms - now_ms) / 1000).max(1))
        })
        .unwrap_or(3600);

    // Leave providerSpecificData untouched (keeps dpopJwk and avoids persisting runtime proxy fields).
    Some(RefreshedCredentials {
        access_token: Some(Secret::new(access_token)),
        refresh_token: Some(Secret::new(next_refresh)),
        expires_in: Some(expires_in),
        ..Default::default()
    })
}

// ─── Cursor ChatService Protobuf Encoding/Decoding (`cursorProtobuf.js`) ─────

fn format_cursor_tool_name(name: &str) -> String {
    let base = if name.is_empty() { "tool" } else { name };
    if let Some(rest) = base.strip_prefix("mcp__") {
        if let Some((server, tool_name)) = rest.split_once("__") {
            let s = if server.is_empty() { "custom" } else { server };
            let t = if tool_name.is_empty() {
                "tool"
            } else {
                tool_name
            };
            return format!("mcp_{s}_{t}");
        }
        let t = if rest.is_empty() { "tool" } else { rest };
        return format!("mcp_custom_{t}");
    }
    if base.starts_with("mcp_") {
        return base.to_string();
    }
    format!("mcp_custom_{base}")
}

fn parse_cursor_tool_name(formatted: &str) -> (&str, &str) {
    let Some(tail) = formatted.strip_prefix("mcp_") else {
        return (
            "custom",
            if formatted.is_empty() {
                "tool"
            } else {
                formatted
            },
        );
    };
    match tail.split_once('_') {
        Some((s, t)) => (
            if s.is_empty() { "custom" } else { s },
            if t.is_empty() { "tool" } else { t },
        ),
        None => ("custom", if tail.is_empty() { "tool" } else { tail }),
    }
}

fn parse_cursor_tool_id(id: &str) -> (&str, Option<&str>) {
    match id.split_once("\nmc_") {
        Some((tc, mc)) => (tc, if mc.is_empty() { None } else { Some(mc) }),
        None => (id, None),
    }
}

fn encode_mcp_result(selected_tool: &str, result_content: &str) -> Vec<u8> {
    let mut out = encode_field_str(1, selected_tool);
    out.extend_from_slice(&encode_field_str(2, result_content));
    out
}

fn encode_client_side_tool_v2_result(
    tool_call_id: &str,
    model_call_id: Option<&str>,
    selected_tool: &str,
    result_content: &str,
    tool_index: Option<u64>,
) -> Vec<u8> {
    let mut out = encode_field_varint(1, CLIENT_SIDE_TOOL_V2_MCP);
    out.extend_from_slice(&encode_field_bytes(
        28,
        &encode_mcp_result(selected_tool, result_content),
    ));
    out.extend_from_slice(&encode_field_str(35, tool_call_id));
    if let Some(mc) = model_call_id {
        out.extend_from_slice(&encode_field_str(48, mc));
    }
    if let Some(idx) = tool_index {
        out.extend_from_slice(&encode_field_varint(49, idx.max(1)));
    }
    out
}

fn encode_mcp_params_for_call(tool_name: &str, raw_args: &str, server_name: &str) -> Vec<u8> {
    let mut tool = encode_field_str(1, tool_name);
    tool.extend_from_slice(&encode_field_str(3, raw_args));
    tool.extend_from_slice(&encode_field_str(4, server_name));
    encode_field_bytes(1, &tool)
}

fn encode_client_side_tool_v2_call(
    tool_call_id: &str,
    tool_name: &str,
    selected_tool: &str,
    server_name: &str,
    raw_args: &str,
    model_call_id: Option<&str>,
    tool_index: u64,
) -> Vec<u8> {
    let mut out = encode_field_varint(1, CLIENT_SIDE_TOOL_V2_MCP);
    out.extend_from_slice(&encode_field_bytes(
        27,
        &encode_mcp_params_for_call(selected_tool, raw_args, server_name),
    ));
    out.extend_from_slice(&encode_field_str(3, tool_call_id));
    out.extend_from_slice(&encode_field_str(9, tool_name));
    out.extend_from_slice(&encode_field_str(10, raw_args));
    out.extend_from_slice(&encode_field_varint(48, tool_index.max(1)));
    if let Some(mc) = model_call_id {
        out.extend_from_slice(&encode_field_str(49, mc));
    }
    out
}

/// Encode `ConversationMessage.ToolResult` (`encodeToolResult`).
pub fn encode_cursor_tool_result(tr: &Value) -> Vec<u8> {
    let orig_name = tr
        .get("tool_name")
        .or_else(|| tr.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let tool_name = format_cursor_tool_name(orig_name);
    let raw_args = tr.get("raw_args").and_then(Value::as_str).unwrap_or("{}");
    let result_content = tr
        .get("result_content")
        .or_else(|| tr.get("result"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let raw_id = tr.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
    let (tool_call_id, model_call_id) = parse_cursor_tool_id(raw_id);
    let tool_index = tr
        .get("tool_index")
        .or_else(|| tr.get("index"))
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1);
    let (server_name, selected_tool) = parse_cursor_tool_name(&tool_name);

    let mut out = encode_field_str(1, tool_call_id);
    out.extend_from_slice(&encode_field_str(2, &tool_name));
    out.extend_from_slice(&encode_field_varint(3, tool_index));
    if let Some(mc) = model_call_id {
        out.extend_from_slice(&encode_field_str(12, mc));
    }
    out.extend_from_slice(&encode_field_str(5, raw_args));
    out.extend_from_slice(&encode_field_bytes(
        8,
        &encode_client_side_tool_v2_result(
            tool_call_id,
            model_call_id,
            selected_tool,
            result_content,
            Some(tool_index),
        ),
    ));
    out.extend_from_slice(&encode_field_bytes(
        11,
        &encode_client_side_tool_v2_call(
            tool_call_id,
            &tool_name,
            selected_tool,
            server_name,
            raw_args,
            model_call_id,
            tool_index,
        ),
    ));
    out
}

/// Encode `StreamUnifiedChatRequestWithTools.client_side_tool_v2_result` (field 2).
pub fn build_cursor_tool_result_request(tr: &Value) -> Vec<u8> {
    let raw_id = tr.get("tool_call_id").and_then(Value::as_str).unwrap_or("");
    let (tool_call_id, model_call_id) = parse_cursor_tool_id(raw_id);
    let raw_name = tr.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let result_content = tr
        .get("result_content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let selected_tool = raw_name
        .strip_prefix("mcp_custom_")
        .or_else(|| raw_name.strip_prefix("mcp_"))
        .unwrap_or(raw_name);
    let cv2 = encode_client_side_tool_v2_result(
        tool_call_id,
        model_call_id,
        selected_tool,
        result_content,
        None,
    );
    encode_field_bytes(2, &cv2)
}

fn encode_cursor_message(
    content: &str,
    role: u64,
    message_id: &str,
    is_last: bool,
    has_tools: bool,
    tool_results: &[Value],
) -> Vec<u8> {
    let mut out = encode_field_str(1, content);
    out.extend_from_slice(&encode_field_varint(2, role));
    out.extend_from_slice(&encode_field_str(13, message_id));
    for tr in tool_results {
        out.extend_from_slice(&encode_field_bytes(18, &encode_cursor_tool_result(tr)));
    }
    out.extend_from_slice(&encode_field_varint(29, u64::from(has_tools)));
    out.extend_from_slice(&encode_field_varint(
        47,
        if has_tools {
            UNIFIED_MODE_AGENT
        } else {
            UNIFIED_MODE_CHAT
        },
    ));
    if is_last && has_tools {
        out.extend_from_slice(&encode_field_bytes(51, &encode_varint(1)));
    }
    out
}

fn encode_cursor_model(model_name: &str) -> Vec<u8> {
    let mut out = encode_field_str(1, model_name);
    out.extend_from_slice(&encode_field_bytes(4, &[]));
    out
}

fn encode_cursor_setting() -> Vec<u8> {
    let mut unknown6 = encode_field_bytes(1, &[]);
    unknown6.extend_from_slice(&encode_field_bytes(2, &[]));
    let mut out = encode_field_str(1, "cursor\\aisettings");
    out.extend_from_slice(&encode_field_bytes(3, &[]));
    out.extend_from_slice(&encode_field_bytes(6, &unknown6));
    out.extend_from_slice(&encode_field_varint(8, 1));
    out.extend_from_slice(&encode_field_varint(9, 1));
    out
}

fn encode_cursor_metadata() -> Vec<u8> {
    let platform = match std::env::consts::OS {
        "windows" => "win32",
        "macos" => "darwin",
        _ => "linux",
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    };
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "/".to_string());
    let ts = chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let mut out = encode_field_str(1, platform);
    out.extend_from_slice(&encode_field_str(2, arch));
    out.extend_from_slice(&encode_field_str(3, "v20.0.0"));
    out.extend_from_slice(&encode_field_str(4, &cwd));
    out.extend_from_slice(&encode_field_str(5, &ts));
    out
}

fn encode_cursor_message_id(message_id: &str, role: u64) -> Vec<u8> {
    let mut out = encode_field_str(1, message_id);
    out.extend_from_slice(&encode_field_varint(3, role));
    out
}

fn encode_cursor_mcp_tool(tool: &Value) -> Vec<u8> {
    let name = tool
        .pointer("/function/name")
        .or_else(|| tool.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let desc = tool
        .pointer("/function/description")
        .or_else(|| tool.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let schema = tool
        .pointer("/function/parameters")
        .or_else(|| tool.get("input_schema"))
        .and_then(Value::as_object);
    let mut out = Vec::new();
    if !name.is_empty() {
        out.extend_from_slice(&encode_field_str(1, name));
    }
    if !desc.is_empty() {
        out.extend_from_slice(&encode_field_str(2, desc));
    }
    if let Some(s) = schema.filter(|m| !m.is_empty()) {
        if let Ok(json_s) = serde_json::to_string(&Value::Object(s.clone())) {
            out.extend_from_slice(&encode_field_str(3, &json_s));
        }
    }
    out.extend_from_slice(&encode_field_str(4, "custom"));
    out
}

fn text_from_message_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|p| {
                if let Some(s) = p.as_str() {
                    return Some(s.to_string());
                }
                if p.get("type").and_then(Value::as_str) == Some("text") {
                    return p.get("text").and_then(Value::as_str).map(str::to_string);
                }
                None
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Encode `StreamUnifiedChatRequestWithTools` wrapped in an uncompressed ConnectRPC frame
/// (`generateCursorBody` in `cursorProtobuf.js:655-663`).
pub fn generate_cursor_chat_body(
    messages: &[Value],
    model_name: &str,
    tools: &[Value],
    reasoning_effort: Option<&str>,
    force_agent_mode: bool,
) -> Vec<u8> {
    let has_tools = !tools.is_empty();
    let is_agentic = has_tools || force_agent_mode;

    // Normalize mixed assistant messages carrying both tool_calls and tool_results.
    let mut normalized: Vec<Value> = Vec::with_capacity(messages.len());
    for (i, msg) in messages.iter().enumerate() {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        let has_calls = msg
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let results = msg
            .get("tool_results")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty());
        if role == "assistant" && has_calls {
            if let Some(tr_arr) = results {
                let mut split_call = msg.clone();
                if let Some(obj) = split_call.as_object_mut() {
                    obj.insert("tool_results".into(), Value::Array(Vec::new()));
                }
                normalized.push(split_call);

                let cur_ids: HashSet<&str> = tr_arr
                    .iter()
                    .filter_map(|r| r.get("tool_call_id").and_then(Value::as_str))
                    .collect();
                let next_matches = messages.get(i + 1).is_some_and(|nm| {
                    nm.get("role").and_then(Value::as_str) == Some("assistant")
                        && nm
                            .get("tool_results")
                            .and_then(Value::as_array)
                            .is_some_and(|na| {
                                let n_ids: HashSet<&str> = na
                                    .iter()
                                    .filter_map(|r| r.get("tool_call_id").and_then(Value::as_str))
                                    .collect();
                                !cur_ids.is_empty() && cur_ids == n_ids
                            })
                });
                if !next_matches {
                    normalized.push(json!({
                        "role": "assistant",
                        "content": "",
                        "tool_results": tr_arr,
                    }));
                }
                continue;
            }
        }
        normalized.push(msg.clone());
    }

    let mut req = Vec::new();
    let mut msg_ids: Vec<(String, u64)> = Vec::with_capacity(normalized.len());
    let total = normalized.len();
    for (i, msg) in normalized.iter().enumerate() {
        let role = if msg.get("role").and_then(Value::as_str) == Some("user") {
            CURSOR_ROLE_USER
        } else {
            CURSOR_ROLE_ASSISTANT
        };
        let msg_id = uuid::Uuid::new_v4().to_string();
        let is_last = i + 1 == total;
        let content = text_from_message_content(msg.get("content"));
        let trs = msg
            .get("tool_results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let encoded_msg = encode_cursor_message(&content, role, &msg_id, is_last, has_tools, &trs);
        req.extend_from_slice(&encode_field_bytes(1, &encoded_msg));
        msg_ids.push((msg_id, role));
    }

    let thinking_level = match reasoning_effort {
        Some("medium") => THINKING_LEVEL_MEDIUM,
        Some("high") => THINKING_LEVEL_HIGH,
        _ => THINKING_LEVEL_UNSPECIFIED,
    };

    req.extend_from_slice(&encode_field_varint(2, 1));
    req.extend_from_slice(&encode_field_bytes(3, &[]));
    req.extend_from_slice(&encode_field_varint(4, 1));
    req.extend_from_slice(&encode_field_bytes(5, &encode_cursor_model(model_name)));
    req.extend_from_slice(&encode_field_str(8, ""));
    req.extend_from_slice(&encode_field_varint(13, 1));
    req.extend_from_slice(&encode_field_bytes(15, &encode_cursor_setting()));
    req.extend_from_slice(&encode_field_varint(19, 1));
    req.extend_from_slice(&encode_field_str(23, &uuid::Uuid::new_v4().to_string()));
    req.extend_from_slice(&encode_field_bytes(26, &encode_cursor_metadata()));
    req.extend_from_slice(&encode_field_varint(27, u64::from(is_agentic)));
    if is_agentic {
        req.extend_from_slice(&encode_field_bytes(29, &encode_varint(1)));
    }
    for (mid, role) in &msg_ids {
        req.extend_from_slice(&encode_field_bytes(
            30,
            &encode_cursor_message_id(mid, *role),
        ));
    }
    for tool in tools {
        req.extend_from_slice(&encode_field_bytes(34, &encode_cursor_mcp_tool(tool)));
    }
    req.extend_from_slice(&encode_field_varint(35, 0));
    req.extend_from_slice(&encode_field_varint(38, 0));
    req.extend_from_slice(&encode_field_varint(
        46,
        if is_agentic {
            UNIFIED_MODE_AGENT
        } else {
            UNIFIED_MODE_CHAT
        },
    ));
    req.extend_from_slice(&encode_field_str(47, ""));
    req.extend_from_slice(&encode_field_varint(48, u64::from(!is_agentic)));
    req.extend_from_slice(&encode_field_varint(49, thinking_level));
    req.extend_from_slice(&encode_field_varint(51, 0));
    req.extend_from_slice(&encode_field_varint(53, 1));
    req.extend_from_slice(&encode_field_str(
        54,
        if is_agentic { "Agent" } else { "Ask" },
    ));

    let wrapped = encode_field_bytes(1, &req);
    wrap_connect_rpc_frame(&wrapped, false)
}

/// Decoded tool call from Cursor `ClientSideToolV2Call`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub is_last: bool,
}

/// Decoded Cursor `StreamUnifiedChatResponseWithTools` payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorDecodedResponse {
    pub text: Option<String>,
    pub thinking: Option<String>,
    pub tool_call: Option<CursorToolCall>,
    pub error: Option<String>,
    pub prompt_tokens: Option<i64>,
    pub completion_tokens: Option<i64>,
}

fn extract_cursor_tool_call(data: &[u8]) -> Option<CursorToolCall> {
    let tc = decode_message(data);
    let mut tool_call_id = tc
        .get(&3)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_str)
        .map(|s| s.split('\n').next().unwrap_or("").to_string())
        .unwrap_or_default();
    let mut tool_name = tc
        .get(&9)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_str)
        .unwrap_or_default();
    let mut raw_args = String::new();
    let is_last = tc
        .get(&11)
        .or_else(|| tc.get(&15))
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_varint)
        .is_some_and(|v| v != 0);

    if let Some(mcp_bytes) = tc
        .get(&27)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        let mcp_params = decode_message(mcp_bytes);
        if let Some(tool_bytes) = mcp_params
            .get(&1)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_bytes)
        {
            let nested = decode_message(tool_bytes);
            if let Some(n) = nested
                .get(&1)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_str)
            {
                if !n.is_empty() {
                    tool_name = n;
                }
            }
            if let Some(p) = nested
                .get(&3)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_str)
            {
                raw_args = p;
            }
        }
    }

    if raw_args.is_empty() {
        if let Some(a) = tc
            .get(&10)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_str)
        {
            raw_args = a;
        }
    }
    if tool_call_id.is_empty() || tool_name.is_empty() {
        return None;
    }
    if raw_args.is_empty() {
        raw_args = "{}".to_string();
    }
    let _ = &mut tool_call_id;
    Some(CursorToolCall {
        id: tool_call_id,
        name: tool_name,
        arguments: raw_args,
        is_last,
    })
}

/// Decode one `StreamUnifiedChatResponseWithTools` protobuf frame (`extractTextFromResponse`).
pub fn extract_cursor_response(payload: &[u8]) -> CursorDecodedResponse {
    let fields = decode_message(payload);
    let mut out = CursorDecodedResponse::default();

    // Field 1: ClientSideToolV2Call
    if let Some(tc_bytes) = fields
        .get(&1)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        if let Some(tc) = extract_cursor_tool_call(tc_bytes) {
            out.tool_call = Some(tc);
            return out;
        }
    }

    // Field 2: StreamUnifiedChatResponse
    if let Some(resp_bytes) = fields
        .get(&2)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        let nested = decode_message(resp_bytes);
        if let Some(t) = nested
            .get(&1)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_str)
            .filter(|s| !s.is_empty())
        {
            out.text = Some(t);
        }
        if let Some(think_bytes) = nested
            .get(&25)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_bytes)
        {
            let think_msg = decode_message(think_bytes);
            if let Some(th) = think_msg
                .get(&1)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_str)
                .filter(|s| !s.is_empty())
            {
                out.thinking = Some(th);
            }
        }
    }

    out
}

fn is_composer_model(model: &str) -> bool {
    let id = model.rsplit('/').next().unwrap_or(model);
    let lower = id.to_ascii_lowercase();
    lower == "composer" || lower.starts_with("composer-")
}

fn visible_composer_content_from_thinking(thinking: &str) -> &str {
    const END_TAG: &str = "</think>";
    match thinking.rfind(END_TAG) {
        Some(idx) => thinking
            .get(idx + END_TAG.len()..)
            .unwrap_or("")
            .trim_start(),
        None => "",
    }
}

fn cursor_json_error_response(json_err: &Value) -> reqwest::Response {
    let err = json_err.get("error");
    let msg = err
        .and_then(|e| e.pointer("/details/0/debug/details/title"))
        .or_else(|| err.and_then(|e| e.pointer("/details/0/debug/details/detail")))
        .or_else(|| err.and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .unwrap_or("API Error");
    let is_rate_limit = err
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .is_some_and(|c| c == "resource_exhausted");
    let code = err
        .and_then(|e| e.pointer("/details/0/debug/error"))
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let status = if is_rate_limit { 429 } else { 400 };
    build_synthetic_json_response(
        status,
        &json!({
            "error": {
                "message": msg,
                "type": if is_rate_limit { "rate_limit_error" } else { "api_error" },
                "code": code,
            }
        }),
    )
}

/// Convert a complete Cursor ConnectRPC binary response buffer into an OpenAI SSE `reqwest::Response`.
pub fn transform_cursor_protobuf_to_sse(
    buffer: &[u8],
    model: &str,
    req_body: &Value,
) -> reqwest::Response {
    let response_id = format!("chatcmpl-cursor-{}", chrono::Utc::now().timestamp_millis());
    let created = chrono::Utc::now().timestamp();
    let composer = is_composer_model(model);

    let mut chunks: Vec<String> = Vec::new();
    let mut offset = 0usize;
    let mut total_content = String::new();
    let mut total_thinking = String::new();
    let mut emitted_composer_len = 0usize;
    let mut tool_calls_order: Vec<String> = Vec::new();
    let mut tool_calls_map: HashMap<String, (usize, CursorToolCall)> = HashMap::new();

    while let Some(slice) = buffer.get(offset..) {
        let Some(frame) = parse_connect_rpc_frame(slice) else {
            break;
        };
        offset = offset.saturating_add(frame.consumed);
        let payload = &frame.payload;

        if payload.first() == Some(&0x7b) {
            if let Ok(text) = std::str::from_utf8(payload) {
                if text.contains("\"error\"") {
                    let has_content = !chunks.is_empty()
                        || !total_content.is_empty()
                        || !tool_calls_map.is_empty();
                    if has_content {
                        break;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(text) {
                        return cursor_json_error_response(&val);
                    }
                }
            }
        }

        if (frame.flags & COMPRESS_FLAG_TRAILER) != 0 {
            if let Some(trailer) = cursor_connect_trailer_error(payload) {
                let has_content =
                    !chunks.is_empty() || !total_content.is_empty() || !tool_calls_map.is_empty();
                if has_content {
                    break;
                }
                return build_synthetic_json_response(
                    if trailer.auth { 401 } else { 400 },
                    &json!({ "error": { "message": trailer.message, "type": "api_error" } }),
                );
            }
            continue;
        }

        let decoded = extract_cursor_response(payload);
        if let Some(err_msg) = decoded.error {
            let has_content =
                !chunks.is_empty() || !total_content.is_empty() || !tool_calls_map.is_empty();
            if has_content {
                break;
            }
            return build_synthetic_json_response(
                429,
                &json!({
                    "error": { "message": err_msg, "type": "rate_limit_error", "code": "rate_limited" }
                }),
            );
        }

        if let Some(tc) = decoded.tool_call {
            if chunks.is_empty() {
                chunks.push(format_openai_sse_chunk(
                    &response_id,
                    created,
                    model,
                    json!({ "role": "assistant", "content": "" }),
                    None,
                    None,
                ));
            }
            if let Some((idx, existing)) = tool_calls_map.get_mut(&tc.id) {
                existing.arguments.push_str(&tc.arguments);
                existing.is_last = tc.is_last;
                if !tc.arguments.is_empty() {
                    chunks.push(format_openai_sse_chunk(
                        &response_id,
                        created,
                        model,
                        json!({
                            "tool_calls": [{
                                "index": *idx,
                                "id": tc.id,
                                "type": "function",
                                "function": { "name": tc.name, "arguments": tc.arguments }
                            }]
                        }),
                        None,
                        None,
                    ));
                }
            } else {
                let idx = tool_calls_order.len();
                tool_calls_order.push(tc.id.clone());
                chunks.push(format_openai_sse_chunk(
                    &response_id,
                    created,
                    model,
                    json!({
                        "tool_calls": [{
                            "index": idx,
                            "id": tc.id,
                            "type": "function",
                            "function": { "name": tc.name, "arguments": tc.arguments }
                        }]
                    }),
                    None,
                    None,
                ));
                tool_calls_map.insert(tc.id.clone(), (idx, tc));
            }
        }

        if let Some(text) = decoded.text {
            total_content.push_str(&text);
            let delta = if chunks.is_empty() && tool_calls_order.is_empty() {
                json!({ "role": "assistant", "content": text })
            } else {
                json!({ "content": text })
            };
            chunks.push(format_openai_sse_chunk(
                &response_id,
                created,
                model,
                delta,
                None,
                None,
            ));
        }

        if let Some(thinking) = decoded.thinking {
            total_thinking.push_str(&thinking);
            if composer {
                let visible = visible_composer_content_from_thinking(&total_thinking);
                if visible.len() > emitted_composer_len {
                    if let Some(delta_text) = visible.get(emitted_composer_len..) {
                        emitted_composer_len = visible.len();
                        total_content.push_str(delta_text);
                        let delta = if chunks.is_empty() && tool_calls_order.is_empty() {
                            json!({ "role": "assistant", "content": delta_text })
                        } else {
                            json!({ "content": delta_text })
                        };
                        chunks.push(format_openai_sse_chunk(
                            &response_id,
                            created,
                            model,
                            delta,
                            None,
                            None,
                        ));
                    }
                }
            }
        }
    }

    if chunks.is_empty() && tool_calls_order.is_empty() {
        chunks.push(format_openai_sse_chunk(
            &response_id,
            created,
            model,
            json!({ "role": "assistant", "content": "" }),
            None,
            None,
        ));
    }

    let usage = estimate_usage(req_body, total_content.chars().count(), Format::OpenAi);
    let finish = if !tool_calls_order.is_empty() {
        "tool_calls"
    } else {
        "stop"
    };
    chunks.push(format_openai_sse_chunk(
        &response_id,
        created,
        model,
        json!({}),
        Some(finish),
        Some(&usage),
    ));
    chunks.push("data: [DONE]\n\n".to_string());

    build_synthetic_response(
        200,
        &sse_response_headers(),
        reqwest::Body::from(chunks.concat()),
    )
}

/// Convert a complete Cursor ConnectRPC binary response buffer into an OpenAI JSON `reqwest::Response`.
pub fn transform_cursor_protobuf_to_json(
    buffer: &[u8],
    model: &str,
    req_body: &Value,
) -> reqwest::Response {
    let response_id = format!("chatcmpl-cursor-{}", chrono::Utc::now().timestamp_millis());
    let created = chrono::Utc::now().timestamp();
    let composer = is_composer_model(model);

    let mut offset = 0usize;
    let mut total_content = String::new();
    let mut total_thinking = String::new();
    let mut tool_calls_order: Vec<String> = Vec::new();
    let mut tool_calls_map: HashMap<String, CursorToolCall> = HashMap::new();

    while let Some(slice) = buffer.get(offset..) {
        let Some(frame) = parse_connect_rpc_frame(slice) else {
            break;
        };
        offset = offset.saturating_add(frame.consumed);
        let payload = &frame.payload;

        if payload.first() == Some(&0x7b) {
            if let Ok(text) = std::str::from_utf8(payload) {
                if text.contains("\"error\"") {
                    if !total_content.is_empty() || !tool_calls_map.is_empty() {
                        break;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(text) {
                        return cursor_json_error_response(&val);
                    }
                }
            }
        }

        if (frame.flags & COMPRESS_FLAG_TRAILER) != 0 {
            if let Some(trailer) = cursor_connect_trailer_error(payload) {
                if !total_content.is_empty() || !tool_calls_map.is_empty() {
                    break;
                }
                return build_synthetic_json_response(
                    if trailer.auth { 401 } else { 400 },
                    &json!({ "error": { "message": trailer.message, "type": "api_error" } }),
                );
            }
            continue;
        }

        let decoded = extract_cursor_response(payload);
        if let Some(err_msg) = decoded.error {
            if !total_content.is_empty() || !tool_calls_map.is_empty() {
                break;
            }
            return build_synthetic_json_response(
                429,
                &json!({
                    "error": { "message": err_msg, "type": "rate_limit_error", "code": "rate_limited" }
                }),
            );
        }

        if let Some(tc) = decoded.tool_call {
            if let Some(existing) = tool_calls_map.get_mut(&tc.id) {
                existing.arguments.push_str(&tc.arguments);
                existing.is_last = tc.is_last;
            } else {
                tool_calls_order.push(tc.id.clone());
                tool_calls_map.insert(tc.id.clone(), tc);
            }
        }
        if let Some(text) = decoded.text {
            total_content.push_str(&text);
        }
        if let Some(th) = decoded.thinking {
            total_thinking.push_str(&th);
        }
    }

    let final_content = if !total_content.is_empty() {
        total_content
    } else if composer {
        visible_composer_content_from_thinking(&total_thinking).to_string()
    } else {
        String::new()
    };

    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    message.insert(
        "content".into(),
        if final_content.is_empty() {
            Value::Null
        } else {
            json!(final_content)
        },
    );
    let mut tool_calls_json: Vec<Value> = Vec::new();
    for id in &tool_calls_order {
        if let Some(tc) = tool_calls_map.get(id) {
            tool_calls_json.push(json!({
                "id": tc.id,
                "type": "function",
                "function": { "name": tc.name, "arguments": tc.arguments }
            }));
        }
    }
    let finish_reason = if !tool_calls_json.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls_json));
        "tool_calls"
    } else {
        "stop"
    };
    let usage = estimate_usage(req_body, final_content.chars().count(), Format::OpenAi);

    build_synthetic_json_response(
        200,
        &json!({
            "id": response_id,
            "object": "chat.completion",
            "created": created,
            "model": model,
            "choices": [{
                "index": 0,
                "message": Value::Object(message),
                "finish_reason": finish_reason,
            }],
            "usage": usage,
        }),
    )
}

// ─── Cursor AgentService Protobuf (`google.protobuf.Value` + MCP + Run) ──────

const PB_VALUE_NULL: u32 = 1;
const PB_VALUE_NUMBER: u32 = 2;
const PB_VALUE_STRING: u32 = 3;
const PB_VALUE_BOOL: u32 = 4;
const PB_VALUE_STRUCT: u32 = 5;
const PB_VALUE_LIST: u32 = 6;

/// Encode a JSON value as `google.protobuf.Value` (`encodeAgentValue`).
pub fn encode_agent_value(value: &Value) -> Vec<u8> {
    match value {
        Value::Null => encode_field_varint(PB_VALUE_NULL, 0),
        Value::Bool(b) => encode_field_varint(PB_VALUE_BOOL, u64::from(*b)),
        Value::Number(n) => encode_field_fixed64_f64(PB_VALUE_NUMBER, n.as_f64().unwrap_or(0.0)),
        Value::String(s) => encode_field_str(PB_VALUE_STRING, s),
        Value::Array(items) => {
            let mut inner = Vec::new();
            for item in items {
                inner.extend_from_slice(&encode_field_bytes(1, &encode_agent_value(item)));
            }
            encode_field_bytes(PB_VALUE_LIST, &inner)
        }
        Value::Object(map) => {
            let mut inner = Vec::new();
            for (k, v) in map {
                let mut pair = encode_field_str(1, k);
                pair.extend_from_slice(&encode_field_bytes(2, &encode_agent_value(v)));
                inner.extend_from_slice(&encode_field_bytes(1, &pair));
            }
            encode_field_bytes(PB_VALUE_STRUCT, &inner)
        }
    }
}

/// Decode `google.protobuf.Value` bytes back into `serde_json::Value` (`decodeAgentValue`).
pub fn decode_agent_value(bytes: &[u8]) -> Value {
    let fields = decode_message(bytes);
    if fields.contains_key(&PB_VALUE_NULL) {
        return Value::Null;
    }
    if let Some(v) = fields
        .get(&PB_VALUE_BOOL)
        .and_then(|vals| vals.first())
        .and_then(ProtoValue::as_varint)
    {
        return Value::Bool(v != 0);
    }
    if let Some(f) = fields
        .get(&PB_VALUE_NUMBER)
        .and_then(|vals| vals.first())
        .and_then(ProtoValue::as_f64)
    {
        return json!(f);
    }
    if let Some(s) = fields
        .get(&PB_VALUE_STRING)
        .and_then(|vals| vals.first())
        .and_then(ProtoValue::as_str)
    {
        return Value::String(s);
    }
    if let Some(sb) = fields
        .get(&PB_VALUE_STRUCT)
        .and_then(|vals| vals.first())
        .and_then(ProtoValue::as_bytes)
    {
        let mut out = Map::new();
        let st = decode_message(sb);
        if let Some(entries) = st.get(&1) {
            for entry in entries {
                if let Some(eb) = entry.as_bytes() {
                    let pair = decode_message(eb);
                    if let Some(k) = pair
                        .get(&1)
                        .and_then(|v| v.first())
                        .and_then(ProtoValue::as_str)
                    {
                        if !k.is_empty() {
                            let val_bytes = pair
                                .get(&2)
                                .and_then(|v| v.first())
                                .and_then(ProtoValue::as_bytes)
                                .unwrap_or(&[]);
                            out.insert(k, decode_agent_value(val_bytes));
                        }
                    }
                }
            }
        }
        return Value::Object(out);
    }
    if let Some(lb) = fields
        .get(&PB_VALUE_LIST)
        .and_then(|vals| vals.first())
        .and_then(ProtoValue::as_bytes)
    {
        let lt = decode_message(lb);
        let items = lt
            .get(&1)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e.as_bytes().map(decode_agent_value))
                    .collect()
            })
            .unwrap_or_default();
        return Value::Array(items);
    }
    Value::Null
}

pub fn encode_agent_mcp_tools(tools: &[Value]) -> Vec<u8> {
    if tools.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for tool in tools {
        let fn_obj = tool.get("function").unwrap_or(tool);
        let name = fn_obj
            .get("name")
            .or_else(|| tool.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let desc = fn_obj
            .get("description")
            .or_else(|| tool.get("description"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let schema = fn_obj
            .get("parameters")
            .or_else(|| tool.get("parameters"))
            .or_else(|| tool.get("inputSchema"))
            .or_else(|| tool.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut def = encode_field_str(1, name);
        def.extend_from_slice(&encode_field_str(2, desc));
        def.extend_from_slice(&encode_field_bytes(3, &encode_agent_value(&schema)));
        def.extend_from_slice(&encode_field_str(4, "9router"));
        def.extend_from_slice(&encode_field_str(5, name));
        out.extend_from_slice(&encode_field_bytes(1, &def));
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgentMcpArgs {
    pub name: String,
    pub tool_call_id: String,
    pub tool_name: String,
    pub args: Map<String, Value>,
}

pub fn decode_agent_mcp_args(bytes: &[u8]) -> AgentMcpArgs {
    let msg = decode_message(bytes);
    let mut args = Map::new();
    if let Some(entries) = msg.get(&2) {
        for e in entries {
            if let Some(eb) = e.as_bytes() {
                let pair = decode_message(eb);
                if let Some(k) = pair
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_str)
                {
                    if !k.is_empty() {
                        let vb = pair
                            .get(&2)
                            .and_then(|v| v.first())
                            .and_then(ProtoValue::as_bytes)
                            .unwrap_or(&[]);
                        args.insert(k, decode_agent_value(vb));
                    }
                }
            }
        }
    }
    let read_str = |f: u32| {
        msg.get(&f)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_str)
            .unwrap_or_default()
    };
    AgentMcpArgs {
        name: read_str(1),
        tool_call_id: read_str(3),
        tool_name: read_str(5),
        args,
    }
}

pub fn is_cursor_agent_capable_request(body: &Value) -> bool {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return false;
    };
    if messages.is_empty() {
        return false;
    }
    messages.iter().all(|m| match m.get("content") {
        None | Some(Value::Null) | Some(Value::String(_)) => true,
        Some(Value::Array(parts)) => parts
            .iter()
            .all(|p| p.is_string() || p.get("type").and_then(Value::as_str) == Some("text")),
        _ => false,
    })
}

fn encode_agent_history_message(message: &Value) -> Option<Vec<u8>> {
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let content = text_from_message_content(message.get("content"));
    let mut parts: Vec<String> = Vec::new();
    if !content.is_empty() {
        parts.push(content);
    }
    if role == "assistant" {
        if let Some(tcs) = message.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
                let name = tc
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let args = tc
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .unwrap_or("{}");
                parts.push(format!("[tool_call id={id} name={name} args={args}]"));
            }
        }
    }
    if role == "tool" {
        let id = message
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        parts.push(format!("[tool_result id={id}]"));
    }
    if parts.is_empty() {
        return None;
    }
    let text_body = parts.join("\n");
    let text = encode_field_str(1, &text_body);
    let inner = encode_field_bytes(1, &encode_field_bytes(1, &text));
    if role == "assistant" {
        Some(encode_field_bytes(2, &inner))
    } else {
        Some(encode_field_bytes(1, &inner))
    }
}

/// Build ConnectRPC-framed `agent.v1.AgentClientMessage.run_request` (`buildAgentRunFrame`).
pub fn build_agent_run_frame(
    messages: &[Value],
    model: &str,
    tools: &[Value],
    reasoning_effort: Option<&str>,
) -> Vec<u8> {
    let system_text = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        .map(|m| text_from_message_content(m.get("content")))
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let chat_msgs: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
        .collect();
    let current_idx = chat_msgs
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    let current = current_idx
        .and_then(|idx| chat_msgs.get(idx).copied())
        .or_else(|| chat_msgs.last().copied());
    let history_end = current_idx.unwrap_or_else(|| chat_msgs.len().saturating_sub(1));
    let history: Vec<Vec<u8>> = chat_msgs
        .get(..history_end)
        .unwrap_or(&[])
        .iter()
        .filter_map(|m| encode_agent_history_message(m))
        .collect();

    let raw_user = current
        .map(|m| text_from_message_content(m.get("content")))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Continue.".to_string());
    let user_text = if system_text.is_empty() {
        raw_user
    } else {
        format!("{system_text}\n\n{raw_user}")
    };

    let mut user_msg = encode_field_str(1, &user_text);
    user_msg.extend_from_slice(&encode_field_str(2, &uuid::Uuid::new_v4().to_string()));
    user_msg.extend_from_slice(&encode_field_bytes(3, &[]));
    user_msg.extend_from_slice(&encode_field_varint(4, 1));

    let mut user_action = encode_field_bytes(1, &user_msg);
    if !history.is_empty() {
        let mut hist_bytes = Vec::new();
        for h in &history {
            hist_bytes.extend_from_slice(&encode_field_bytes(1, h));
        }
        user_action.extend_from_slice(&encode_field_bytes(7, &hist_bytes));
    }
    let conversation_action = encode_field_bytes(1, &user_action);

    let effort_lower = reasoning_effort.unwrap_or("").to_ascii_lowercase();
    let effort_val = match effort_lower.as_str() {
        "ultra" => "max",
        "minimal" => "low",
        other => other,
    };
    let mut requested_model = encode_field_str(1, model);
    requested_model.extend_from_slice(&encode_field_varint(7, 1));
    if !effort_val.is_empty() && effort_val != "none" {
        let param_key = if model.to_ascii_lowercase().contains("gpt-") {
            "reasoning"
        } else {
            "effort"
        };
        let mut param = encode_field_str(1, param_key);
        param.extend_from_slice(&encode_field_str(2, effort_val));
        requested_model.extend_from_slice(&encode_field_bytes(3, &param));
    }

    let mut model_details = encode_field_str(1, model);
    model_details.extend_from_slice(&encode_field_str(3, model));
    model_details.extend_from_slice(&encode_field_str(4, model));

    let mcp_tools = encode_agent_mcp_tools(tools);

    let mut run_req = encode_field_bytes(1, &[]);
    run_req.extend_from_slice(&encode_field_bytes(2, &conversation_action));
    run_req.extend_from_slice(&encode_field_bytes(3, &model_details));
    if !mcp_tools.is_empty() {
        run_req.extend_from_slice(&encode_field_bytes(4, &mcp_tools));
    }
    run_req.extend_from_slice(&encode_field_bytes(9, &requested_model));

    wrap_connect_rpc_frame(&encode_field_bytes(1, &run_req), false)
}

fn wrap_exec_client_message(
    exec_msg_id: u64,
    exec_id: &str,
    result_field: u32,
    result_payload: &[u8],
) -> Vec<u8> {
    let mut parts = Vec::new();
    if exec_msg_id != 0 {
        parts.extend_from_slice(&encode_field_varint(1, exec_msg_id));
    }
    parts.extend_from_slice(&encode_field_str(15, exec_id));
    parts.extend_from_slice(&encode_field_bytes(result_field, result_payload));
    wrap_connect_rpc_frame(&encode_field_bytes(2, &parts), false)
}

fn create_request_context_response(exec_req: &BTreeMap<u32, Vec<ProtoValue>>) -> Vec<u8> {
    let id = exec_req
        .get(&1)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_varint)
        .unwrap_or(0);
    let exec_id = exec_req
        .get(&15)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_str)
        .unwrap_or_default();
    let success = encode_field_bytes(1, &[]);
    let res = encode_field_bytes(1, &success);
    wrap_exec_client_message(id, &exec_id, 10, &res)
}

fn reject_exec_request(exec_req: &BTreeMap<u32, Vec<ProtoValue>>) -> Option<Vec<u8>> {
    let id = exec_req
        .get(&1)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_varint)
        .unwrap_or(0);
    let exec_id = exec_req
        .get(&15)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_str)
        .unwrap_or_default();
    let variant = exec_req.keys().copied().find(|&k| k != 1 && k != 15)?;
    if !matches!(variant, 2 | 3 | 4 | 5 | 7 | 8 | 9 | 16 | 20 | 23) {
        return None;
    }
    if variant == 9 {
        return Some(wrap_exec_client_message(id, &exec_id, 9, &[]));
    }
    let rejected = encode_field_bytes(
        2,
        &encode_field_str(
            2,
            "Tool not available in this environment. Use the MCP tools provided instead.",
        ),
    );
    Some(wrap_exec_client_message(id, &exec_id, variant, &rejected))
}

fn encode_kv_client_message(
    kv_id: u64,
    result_field: u32,
    result_payload: &[u8],
    metadata: Option<&[u8]>,
) -> Vec<u8> {
    let mut parts = Vec::new();
    if kv_id != 0 {
        parts.extend_from_slice(&encode_field_varint(1, kv_id));
    }
    parts.extend_from_slice(&encode_field_bytes(result_field, result_payload));
    if let Some(m) = metadata.filter(|m| !m.is_empty()) {
        parts.extend_from_slice(&encode_field_bytes(4, m));
    }
    wrap_connect_rpc_frame(&encode_field_bytes(3, &parts), false)
}

/// Trim long wedged Cursor sessions down to system prompts + latest turn (`tailOnlyCursorMessages`).
pub fn tail_only_cursor_messages(messages: &[Value]) -> Vec<Value> {
    if messages.is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Value> = messages
        .iter()
        .filter(|m| {
            m.get("role").and_then(Value::as_str) == Some("system")
                && !text_from_message_content(m.get("content")).contains("[9router]")
        })
        .cloned()
        .collect();
    let chat: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) != Some("system"))
        .collect();
    let anchor = chat
        .iter()
        .rposition(|m| matches!(m.get("role").and_then(Value::as_str), Some("user" | "tool")))
        .unwrap_or_else(|| chat.len().saturating_sub(1));
    let tail_start = if anchor > 0
        && chat
            .get(anchor - 1)
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("assistant")
    {
        anchor - 1
    } else {
        anchor
    };
    out.push(json!({
        "role": "system",
        "content": format!(
            "[9router] Long session: {} messages trimmed to the latest turn. Answer the current request; re-read files if needed.",
            messages.len()
        ),
    }));
    if let Some(tail) = chat.get(tail_start..) {
        for m in tail {
            out.push((*m).clone());
        }
    }
    out
}

#[derive(Debug, Clone)]
struct CursorCatalogModel {
    id: String,
    default_on: bool,
    is_chat_only: bool,
    supports_agent: bool,
    is_hidden: bool,
}

type CursorModelsCacheMap = HashMap<String, (i64, Vec<CursorCatalogModel>)>;

static CURSOR_MODELS_CACHE: LazyLock<Mutex<CursorModelsCacheMap>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn parse_cursor_available_models(payload: &[u8]) -> Vec<CursorCatalogModel> {
    let resp = decode_message(payload);
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(entries) = resp.get(&2) {
        for entry in entries {
            let Some(eb) = entry.as_bytes() else {
                continue;
            };
            let fields = decode_message(eb);
            let id = fields
                .get(&1)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            if id.is_empty() || !seen.insert(id.clone()) {
                continue;
            }
            let flag = |f: u32| {
                fields
                    .get(&f)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_varint)
                    == Some(1)
            };
            out.push(CursorCatalogModel {
                id,
                default_on: flag(2),
                is_chat_only: flag(4),
                supports_agent: flag(5),
                is_hidden: flag(35),
            });
        }
    }
    out
}

async fn resolve_cursor_auto_model(
    clients: &HttpClients,
    credentials: &Credentials,
) -> Option<String> {
    let token = credentials.access_token_str()?;
    let machine_id = credentials.psd_str("machineId")?;
    let cache_key = generate_hashed_64_hex(&format!("cursor:{machine_id}:{token}"), "");
    let now_ms = chrono::Utc::now().timestamp_millis();

    if let Ok(cache) = CURSOR_MODELS_CACHE.lock() {
        if let Some((exp, models)) = cache.get(&cache_key) {
            if *exp > now_ms {
                return pick_auto_model(models);
            }
        }
    }

    let agent_ep = registry::oauth_config("cursor")
        .and_then(|o| o.get("agentEndpoint"))
        .and_then(Value::as_str)
        .unwrap_or(CURSOR_AGENT_ENDPOINT);
    let models_path = registry::oauth_config("cursor")
        .and_then(|o| o.get("modelsEndpoint"))
        .and_then(Value::as_str)
        .unwrap_or(CURSOR_MODELS_PATH);
    let url = format!("{}{}", agent_ep.trim_end_matches('/'), models_path);
    let ghost_mode = credentials
        .provider_specific_data
        .get("ghostMode")
        .and_then(Value::as_bool)
        != Some(false);
    let mut headers = build_cursor_headers(token, Some(machine_id), ghost_mode).ok()?;
    headers.shift_remove("connect-accept-encoding");
    headers.shift_remove("connect-protocol-version");
    headers.insert("accept".into(), "application/proto".into());
    headers.insert("content-type".into(), "application/proto".into());

    let client = clients.client_for(&url, Some(credentials)).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client
            .post(&url)
            .headers(header_map_from_index(&headers))
            .body(Vec::<u8>::new())
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.bytes().await.ok()?;
    let models = parse_cursor_available_models(&body);
    let picked = pick_auto_model(&models);
    if !models.is_empty() {
        if let Ok(mut cache) = CURSOR_MODELS_CACHE.lock() {
            cache.insert(cache_key, (now_ms + CURSOR_MODELS_CACHE_TTL_MS, models));
        }
    }
    picked
}

fn pick_auto_model(models: &[CursorCatalogModel]) -> Option<String> {
    let usable: Vec<&CursorCatalogModel> = models
        .iter()
        .filter(|m| m.supports_agent && !m.is_chat_only && !m.is_hidden)
        .collect();
    usable
        .iter()
        .find(|m| m.default_on)
        .or_else(|| usable.first())
        .map(|m| m.id.clone())
}

#[derive(Debug, Clone)]
enum AgentEvent {
    Text(String),
    ToolCall {
        id: String,
        name: String,
        arguments: String,
    },
    Done {
        finish_reason: &'static str,
    },
    Error {
        message: String,
        auth: bool,
    },
}

struct AgentTurnParams<'a> {
    clients: &'a HttpClients,
    timeout: Duration,
    url: &'a str,
    headers: &'a IndexMap<String, String>,
    credentials: &'a Credentials,
    model: &'a str,
    messages: &'a [Value],
    tools: &'a [Value],
    reasoning_effort: Option<&'a str>,
}

async fn run_cursor_agent_turn(
    params: AgentTurnParams<'_>,
    mut on_event: impl FnMut(AgentEvent),
) -> Result<(u16, bool), ExecutorError> {
    let client = params
        .clients
        .client_for(params.url, Some(params.credentials))
        .map_err(ExecutorError::Proxy)?;

    let (req_tx, req_rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    let initial_frame = build_agent_run_frame(
        params.messages,
        params.model,
        params.tools,
        params.reasoning_effort,
    );
    let _ = req_tx.send(Ok(Bytes::from(initial_frame))).await;

    let req_body = reqwest::Body::wrap_stream(ReceiverStream::new(req_rx));
    let response = tokio::time::timeout(
        params.timeout,
        client
            .post(params.url)
            .headers(header_map_from_index(params.headers))
            .body(req_body)
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("Cursor AgentService timed out".into()))?
    .map_err(|e| ExecutorError::Transport(e.to_string()))?;

    let status = response.status().as_u16();
    if status != 200 {
        let err_text = response.text().await.unwrap_or_default();
        on_event(AgentEvent::Error {
            message: format!(
                "Cursor AgentService {status}: {}",
                if err_text.is_empty() {
                    "request failed"
                } else {
                    &err_text
                }
            ),
            auth: status == 401,
        });
        return Ok((status, false));
    }

    let composer = is_composer_model(params.model);
    let mut pending: Vec<u8> = Vec::new();
    let mut protocol_error: Option<CursorTrailerError> = None;
    let mut finished = false;
    let mut thinking_acc = String::new();
    let mut emitted_visible = 0usize;
    let mut emitted_text = false;
    let mut emitted_tool = false;
    let mut byte_stream = response.bytes_stream();

    while !finished {
        let Some(chunk_res) = byte_stream.next().await else {
            break;
        };
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                protocol_error = Some(CursorTrailerError {
                    message: format!("Cursor stream read error: {e}"),
                    auth: false,
                });
                break;
            }
        };
        pending.extend_from_slice(&chunk);

        while !finished {
            let Some(frame) = parse_connect_rpc_frame(&pending) else {
                break;
            };
            pending.drain(..frame.consumed);

            if (frame.flags & COMPRESS_FLAG_TRAILER) != 0 {
                if let Some(t) = cursor_connect_trailer_error(&frame.payload) {
                    protocol_error = Some(t);
                }
                continue;
            }

            let server_msg = decode_message(&frame.payload);

            // Field 1: interaction_update
            if let Some(upd_bytes) = server_msg
                .get(&1)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_bytes)
            {
                let upd = decode_message(upd_bytes);
                if let Some(tb) = upd
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_bytes)
                {
                    let tm = decode_message(tb);
                    if let Some(delta) = tm
                        .get(&1)
                        .and_then(|v| v.first())
                        .and_then(ProtoValue::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        emitted_text = true;
                        on_event(AgentEvent::Text(delta));
                    }
                }
                if let Some(thb) = upd
                    .get(&4)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_bytes)
                {
                    let thm = decode_message(thb);
                    if let Some(tdelta) = thm
                        .get(&1)
                        .and_then(|v| v.first())
                        .and_then(ProtoValue::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        thinking_acc.push_str(&tdelta);
                        if composer {
                            let visible = visible_composer_content_from_thinking(&thinking_acc);
                            if visible.len() > emitted_visible {
                                if let Some(delta) = visible.get(emitted_visible..) {
                                    emitted_visible = visible.len();
                                    emitted_text = true;
                                    on_event(AgentEvent::Text(delta.to_string()));
                                }
                            }
                        }
                    }
                }
                if upd.contains_key(&14) {
                    finished = true;
                }
            }

            // Field 4: KvServerMessage (get/set blob ack)
            if let Some(kv_bytes) = server_msg
                .get(&4)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_bytes)
            {
                let kv = decode_message(kv_bytes);
                let kv_id = kv
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_varint)
                    .unwrap_or(0);
                let meta = kv
                    .get(&4)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_bytes);
                if kv.contains_key(&2) {
                    let ack = encode_kv_client_message(kv_id, 2, &encode_field_bytes(1, &[]), meta);
                    let _ = req_tx.send(Ok(Bytes::from(ack))).await;
                } else if kv.contains_key(&3) {
                    let ack = encode_kv_client_message(kv_id, 3, &[], meta);
                    let _ = req_tx.send(Ok(Bytes::from(ack))).await;
                }
            }

            // Field 2: ExecServerMessage (request_context / MCP tool call / reject IDE builtins)
            if let Some(exec_bytes) = server_msg
                .get(&2)
                .and_then(|v| v.first())
                .and_then(ProtoValue::as_bytes)
            {
                let exec_req = decode_message(exec_bytes);
                if exec_req.contains_key(&10) {
                    let ack = create_request_context_response(&exec_req);
                    let _ = req_tx.send(Ok(Bytes::from(ack))).await;
                } else if let Some(mcp_bytes) = exec_req
                    .get(&11)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_bytes)
                {
                    let mcp = decode_agent_mcp_args(mcp_bytes);
                    let name = if !mcp.tool_name.is_empty() {
                        mcp.tool_name
                    } else {
                        mcp.name
                    };
                    if !name.is_empty() {
                        let id = if mcp.tool_call_id.is_empty() {
                            format!("call_{}", uuid::Uuid::new_v4())
                        } else {
                            mcp.tool_call_id
                        };
                        let arguments = serde_json::to_string(&Value::Object(mcp.args))
                            .unwrap_or_else(|_| "{}".into());
                        emitted_tool = true;
                        finished = true;
                        on_event(AgentEvent::ToolCall {
                            id,
                            name,
                            arguments,
                        });
                        on_event(AgentEvent::Done {
                            finish_reason: "tool_calls",
                        });
                    } else {
                        finished = true;
                        on_event(AgentEvent::Error {
                            message: "Cursor AgentService requested an unsupported IDE tool".into(),
                            auth: false,
                        });
                    }
                } else if let Some(rej) = reject_exec_request(&exec_req) {
                    let _ = req_tx.send(Ok(Bytes::from(rej))).await;
                } else {
                    finished = true;
                    on_event(AgentEvent::Error {
                        message: "Cursor AgentService requested an unsupported IDE tool".into(),
                        auth: false,
                    });
                }
            }
        }
    }

    drop(req_tx);

    if !emitted_tool {
        if !emitted_text && !thinking_acc.is_empty() {
            let fallback = if composer {
                visible_composer_content_from_thinking(&thinking_acc).to_string()
            } else {
                thinking_acc.trim().to_string()
            };
            if !fallback.is_empty() {
                emitted_text = true;
                on_event(AgentEvent::Text(fallback));
            }
        }
        if emitted_text {
            on_event(AgentEvent::Done {
                finish_reason: "stop",
            });
        } else if let Some(err) = protocol_error {
            on_event(AgentEvent::Error {
                message: err.message,
                auth: err.auth,
            });
        } else {
            on_event(AgentEvent::Error {
                message: "Cursor AgentService returned an empty turn".into(),
                auth: false,
            });
        }
    }

    Ok((200, emitted_text || emitted_tool))
}

async fn execute_cursor(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let token = req.credentials.access_token_str().unwrap_or("");
    let agent_ep = registry::oauth_config("cursor")
        .and_then(|o| o.get("agentEndpoint"))
        .and_then(Value::as_str)
        .unwrap_or(CURSOR_AGENT_ENDPOINT);
    let agent_url = format!(
        "{}{}",
        agent_ep.trim_end_matches('/'),
        CURSOR_AGENT_RUN_PATH
    );

    if is_encrypted_cursor_secret(Some(token)) {
        let resp = build_synthetic_json_response(
            400,
            &json!({
                "error": {
                    "message": "Cursor access token is still encrypted at rest (cursor-safe-storage). Import the decrypted session.",
                    "type": "invalid_request_error",
                    "code": ""
                }
            }),
        );
        return Ok(ExecuteResponse {
            response: resp,
            url: agent_url,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    if cursor_session_needs_refresh(req.credentials, chrono::Utc::now().timestamp_millis()) {
        let resp = build_synthetic_json_response(
            401,
            &json!({
                "error": {
                    "message": "Cursor session expired",
                    "type": "auth_error",
                    "code": ""
                }
            }),
        );
        return Ok(ExecuteResponse {
            response: resp,
            url: agent_url,
            headers: IndexMap::new(),
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let Some(machine_id) = req
        .credentials
        .psd_str("machineId")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Err(ExecutorError::Config(
            "Machine ID is required for Cursor API".into(),
        ));
    };
    let ghost_mode = req
        .credentials
        .provider_specific_data
        .get("ghostMode")
        .and_then(Value::as_bool)
        != Some(false);
    let mut headers = build_cursor_headers(token, Some(machine_id), ghost_mode)?;
    apply_override_headers(&mut headers, req.provider_overrides);

    let timeout = req
        .provider_overrides
        .and_then(|o| o.get("connectTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(cfg.fetch_connect_timeout);

    // Path 1: HTTP/2 duplex AgentService/Run for text/tool turns (`cursor.js:1154-1167`)
    if is_cursor_agent_capable_request(&req.body) {
        let original_messages = req
            .body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tools = req
            .body
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let reasoning_effort = req
            .body
            .get("reasoning_effort")
            .or_else(|| req.body.pointer("/reasoning/effort"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let mut run_model = req.model.to_string();
        if run_model == "default" || run_model == "auto" {
            if let Some(resolved) = resolve_cursor_auto_model(clients, req.credentials).await {
                run_model = resolved;
            }
        }

        let response_id = format!("chatcmpl-msg_{}", chrono::Utc::now().timestamp_millis());
        let created = chrono::Utc::now().timestamp();
        let model_out = req.model.to_string();
        let tail_threshold = std::env::var("CURSOR_TAIL_ONLY_THRESHOLD")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(CURSOR_TAIL_ONLY_THRESHOLD_DEFAULT);
        let max_empty_retries = std::env::var("CURSOR_EMPTY_TURN_MAX_RETRIES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(CURSOR_EMPTY_TURN_MAX_RETRIES_DEFAULT);

        let run_with_retry_collect = || async {
            let mut working_messages = original_messages.clone();
            let mut attempt = 0usize;
            loop {
                let mut events = Vec::new();
                let mut turn_err: Option<(String, bool)> = None;
                let (status, saw_content) = run_cursor_agent_turn(
                    AgentTurnParams {
                        clients,
                        timeout,
                        url: &agent_url,
                        headers: &headers,
                        credentials: req.credentials,
                        model: &run_model,
                        messages: &working_messages,
                        tools: &tools,
                        reasoning_effort: reasoning_effort.as_deref(),
                    },
                    |ev| match ev {
                        AgentEvent::Error { message, auth } => turn_err = Some((message, auth)),
                        other => events.push(other),
                    },
                )
                .await?;
                if status != 200 {
                    let msg = turn_err
                        .map(|(m, _)| m)
                        .unwrap_or_else(|| format!("Cursor AgentService {status}"));
                    return Ok::<_, ExecutorError>((
                        status,
                        Vec::new(),
                        Some((msg, status == 401)),
                    ));
                }
                if let Some((ref _msg, auth)) = turn_err {
                    if !auth
                        && !saw_content
                        && original_messages.len() >= tail_threshold
                        && attempt < max_empty_retries
                    {
                        attempt += 1;
                        working_messages = tail_only_cursor_messages(&original_messages);
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        continue;
                    }
                }
                return Ok::<_, ExecutorError>((200, events, turn_err));
            }
        };

        if !req.stream {
            let (status, events, err) = run_with_retry_collect().await?;
            if let Some((msg, auth)) = err {
                let st = if status != 200 {
                    status
                } else if auth {
                    401
                } else {
                    400
                };
                return Ok(ExecuteResponse {
                    response: build_synthetic_json_response(
                        st,
                        &json!({ "error": { "message": msg, "type": "api_error" } }),
                    ),
                    url: agent_url,
                    headers,
                    transformed_body: req.body.clone(),
                    response_format: Some(Format::OpenAi),
                    renamed_tool_names: None,
                });
            }
            let mut content = String::new();
            let mut tool_calls = Vec::new();
            let mut finish_reason = "stop";
            for ev in events {
                match ev {
                    AgentEvent::Text(t) => content.push_str(&t),
                    AgentEvent::ToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        tool_calls.push(json!({
                            "id": id,
                            "type": "function",
                            "function": { "name": name, "arguments": arguments }
                        }));
                        finish_reason = "tool_calls";
                    }
                    AgentEvent::Done { finish_reason: fr } => finish_reason = fr,
                    AgentEvent::Error { .. } => {}
                }
            }
            let mut msg_obj = Map::new();
            msg_obj.insert("role".into(), json!("assistant"));
            msg_obj.insert(
                "content".into(),
                if content.is_empty() {
                    Value::Null
                } else {
                    json!(content)
                },
            );
            if !tool_calls.is_empty() {
                msg_obj.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            let usage = estimate_usage(&req.body, content.chars().count(), Format::OpenAi);
            return Ok(ExecuteResponse {
                response: build_synthetic_json_response(
                    200,
                    &json!({
                        "id": response_id,
                        "object": "chat.completion",
                        "created": created,
                        "model": model_out,
                        "choices": [{
                            "index": 0,
                            "message": Value::Object(msg_obj),
                            "finish_reason": finish_reason
                        }],
                        "usage": usage,
                    }),
                ),
                url: agent_url,
                headers,
                transformed_body: req.body.clone(),
                response_format: Some(Format::OpenAi),
                renamed_tool_names: None,
            });
        }

        // Streaming SSE via background task driving HTTP/2 duplex turn
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        let clients_c = clients.clone();
        let headers_c = headers.clone();
        let creds_c = req.credentials.clone();
        let url_c = agent_url.clone();
        let run_model_c = run_model.clone();
        let model_c = model_out.clone();

        tokio::spawn(async move {
            let mut working_messages = original_messages.clone();
            let mut attempt = 0usize;
            let mut output_started = false;

            loop {
                let mut turn_err: Option<(String, bool)> = None;
                let mut collected_after_start: Vec<Bytes> = Vec::new();
                let mut saw_content = false;
                let mut tool_idx = 0usize;
                let tx_ref = &tx;
                let turn_res = run_cursor_agent_turn(
                    AgentTurnParams {
                        clients: &clients_c,
                        timeout,
                        url: &url_c,
                        headers: &headers_c,
                        credentials: &creds_c,
                        model: &run_model_c,
                        messages: &working_messages,
                        tools: &tools,
                        reasoning_effort: reasoning_effort.as_deref(),
                    },
                    |ev| match ev {
                        AgentEvent::Text(t) => {
                            saw_content = true;
                            output_started = true;
                            let sse = format_openai_sse_chunk(
                                &response_id,
                                created,
                                &model_c,
                                json!({ "content": t }),
                                None,
                                None,
                            );
                            collected_after_start.push(Bytes::from(sse));
                        }
                        AgentEvent::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            saw_content = true;
                            output_started = true;
                            let idx = tool_idx;
                            tool_idx += 1;
                            let sse = format_openai_sse_chunk(
                                &response_id,
                                created,
                                &model_c,
                                json!({
                                    "tool_calls": [{
                                        "index": idx,
                                        "id": id,
                                        "type": "function",
                                        "function": { "name": name, "arguments": arguments }
                                    }]
                                }),
                                None,
                                None,
                            );
                            collected_after_start.push(Bytes::from(sse));
                        }
                        AgentEvent::Done { finish_reason } => {
                            let sse = format_openai_sse_chunk(
                                &response_id,
                                created,
                                &model_c,
                                json!({}),
                                Some(finish_reason),
                                None,
                            );
                            collected_after_start.push(Bytes::from(sse));
                            collected_after_start.push(Bytes::from_static(b"data: [DONE]\n\n"));
                        }
                        AgentEvent::Error { message, auth } => {
                            turn_err = Some((message, auth));
                        }
                    },
                )
                .await;

                for frame in collected_after_start {
                    if tx_ref.send(Ok(frame)).await.is_err() {
                        return;
                    }
                }

                match turn_res {
                    Ok((200, _)) => {
                        if let Some((msg, auth)) = turn_err {
                            if !auth
                                && !output_started
                                && !saw_content
                                && original_messages.len() >= tail_threshold
                                && attempt < max_empty_retries
                            {
                                attempt += 1;
                                working_messages = tail_only_cursor_messages(&original_messages);
                                tokio::time::sleep(Duration::from_millis(400)).await;
                                continue;
                            }
                            let err_chunk = format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({ "error": { "message": msg, "type": "api_error" } })
                            );
                            let _ = tx_ref.send(Ok(Bytes::from(err_chunk))).await;
                        }
                        return;
                    }
                    Ok((_, _)) => {
                        let msg = turn_err
                            .map(|(m, _)| m)
                            .unwrap_or_else(|| "Cursor AgentService request failed".into());
                        let err_chunk = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({ "error": { "message": msg, "type": "api_error" } })
                        );
                        let _ = tx_ref.send(Ok(Bytes::from(err_chunk))).await;
                        return;
                    }
                    Err(e) => {
                        let err_chunk = format!(
                            "data: {}\n\ndata: [DONE]\n\n",
                            json!({ "error": { "message": e.to_string(), "type": "api_error" } })
                        );
                        let _ = tx_ref.send(Ok(Bytes::from(err_chunk))).await;
                        return;
                    }
                }
            }
        });

        let resp = build_synthetic_response(
            200,
            &sse_response_headers(),
            reqwest::Body::wrap_stream(ReceiverStream::new(rx)),
        );
        return Ok(ExecuteResponse {
            response: resp,
            url: agent_url,
            headers,
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Path 2: Legacy ChatService/StreamUnifiedChatWithTools (`cursor.js:1169-1211`)
    let chat_url = registry::transport("cursor")
        .and_then(|t| {
            let base = t.base_url.as_deref()?;
            let path = t
                .extra
                .get("chatPath")
                .and_then(Value::as_str)
                .unwrap_or("/aiserver.v1.ChatService/StreamUnifiedChatWithTools");
            Some(format!("{base}{path}"))
        })
        .unwrap_or_else(|| CURSOR_CHAT_URL.to_string());

    let messages = req
        .body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tools = req
        .body
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let reasoning_effort = req.body.get("reasoning_effort").and_then(Value::as_str);
    let ua = req
        .credentials
        .raw_headers
        .get("user-agent")
        .map(String::as_str)
        .unwrap_or("");
    let force_agent_mode =
        ua.contains("claude-cli") || ua.contains("claude-code") || ua.contains("Claude Code");
    let wire_body = generate_cursor_chat_body(
        &messages,
        req.model,
        &tools,
        reasoning_effort,
        force_agent_mode,
    );

    let client = clients
        .client_for(&chat_url, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;
    let resp = tokio::time::timeout(
        timeout,
        client
            .post(&chat_url)
            .headers(header_map_from_index(&headers))
            .body(wire_body)
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("Cursor ChatService timed out".into()))?
    .map_err(|e| ExecutorError::Transport(e.to_string()))?;

    let status = resp.status().as_u16();
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ExecutorError::Transport(e.to_string()))?;
    if status != 200 {
        let err_text = String::from_utf8_lossy(&bytes);
        return Ok(ExecuteResponse {
            response: build_synthetic_json_response(
                status,
                &json!({
                    "error": {
                        "message": format!("[{status}]: {err_text}"),
                        "type": "invalid_request_error",
                        "code": ""
                    }
                }),
            ),
            url: chat_url,
            headers,
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let translated = if req.stream {
        transform_cursor_protobuf_to_sse(&bytes, req.model, &req.body)
    } else {
        transform_cursor_protobuf_to_json(&bytes, req.model, &req.body)
    };
    Ok(ExecuteResponse {
        response: translated,
        url: chat_url,
        headers,
        transformed_body: req.body.clone(),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. WINDSURF EXECUTOR (`open-sse/executors/windsurf.js`)
// ═════════════════════════════════════════════════════════════════════════════

const WS_CHAT_URL: &str =
    "https://server.codeium.com/exa.language_server_pb.LanguageServerService/GetChatMessage";
const WS_IDE_NAME: &str = "windsurf";
const WS_IDE_VERSION: &str = "3.14.0";
const WS_EXT_VERSION: &str = "3.14.0";
const WS_LOCALE: &str = "en-US";

/// Full 77-entry Windsurf catalog-id → wire-name table (`MODEL_ALIAS_MAP` in `windsurf.js:26-119`).
pub const WINDSURF_MODEL_ALIAS_MAP: &[(&str, &str)] = &[
    // Cognition SWE
    ("swe-1.6-fast", "swe-1-6-fast"),
    ("swe-1.6", "swe-1-6"),
    ("swe-1.5-fast", "swe-1-5-fast"),
    ("swe-1.5", "swe-1-5"),
    // Claude Opus 4.7 — effort-tiered
    ("claude-opus-4.7-max", "claude-opus-4-7-max"),
    ("claude-opus-4.7-xhigh", "claude-opus-4-7-xhigh"),
    ("claude-opus-4.7-high", "claude-opus-4-7-high"),
    ("claude-opus-4.7-medium", "claude-opus-4-7-medium"),
    ("claude-opus-4.7-low", "claude-opus-4-7-low"),
    ("claude-opus-4.7-review", "opus-4-7-review"),
    // Claude Opus/Sonnet 4.6
    (
        "claude-sonnet-4.6-thinking-1m",
        "claude-sonnet-4-6-thinking-1m",
    ),
    ("claude-sonnet-4.6-1m", "claude-sonnet-4-6-1m"),
    ("claude-sonnet-4.6-thinking", "claude-sonnet-4-6-thinking"),
    ("claude-sonnet-4.6", "claude-sonnet-4-6"),
    ("claude-opus-4.6-thinking", "claude-opus-4-6-thinking"),
    ("claude-opus-4.6", "claude-opus-4-6"),
    // Claude 4.5
    ("claude-opus-4.5-thinking", "MODEL_CLAUDE_4_5_OPUS_THINKING"),
    ("claude-opus-4.5", "MODEL_CLAUDE_4_5_OPUS"),
    ("claude-sonnet-4.5-thinking", "MODEL_PRIVATE_3"),
    ("claude-sonnet-4.5", "MODEL_PRIVATE_2"),
    ("claude-haiku-4.5", "MODEL_PRIVATE_11"),
    // GPT-5.5
    ("gpt-5.5-xhigh-fast", "gpt-5-5-xhigh-priority"),
    ("gpt-5.5-high-fast", "gpt-5-5-high-priority"),
    ("gpt-5.5-medium-fast", "gpt-5-5-medium-priority"),
    ("gpt-5.5-low-fast", "gpt-5-5-low-priority"),
    ("gpt-5.5-none-fast", "gpt-5-5-none-priority"),
    ("gpt-5.5-xhigh", "gpt-5-5-xhigh"),
    ("gpt-5.5-high", "gpt-5-5-high"),
    ("gpt-5.5-medium", "gpt-5-5-medium"),
    ("gpt-5.5-low", "gpt-5-5-low"),
    ("gpt-5.5-none", "gpt-5-5-none"),
    ("gpt-5.5-review", "gpt-5-5-review"),
    ("gpt-5.5", "gpt-5-5-medium"),
    // GPT-5.4
    ("gpt-5.4-xhigh-fast", "gpt-5-4-xhigh-priority"),
    ("gpt-5.4-high-fast", "gpt-5-4-high-priority"),
    ("gpt-5.4-medium-fast", "gpt-5-4-medium-priority"),
    ("gpt-5.4-low-fast", "gpt-5-4-low-priority"),
    ("gpt-5.4-none-fast", "gpt-5-4-none-priority"),
    ("gpt-5.4-xhigh", "gpt-5-4-xhigh"),
    ("gpt-5.4-high", "gpt-5-4-high"),
    ("gpt-5.4-medium", "gpt-5-4-medium"),
    ("gpt-5.4-low", "gpt-5-4-low"),
    ("gpt-5.4-none", "gpt-5-4-none"),
    ("gpt-5.4-mini-xhigh", "gpt-5-4-mini-xhigh"),
    ("gpt-5.4-mini-high", "gpt-5-4-mini-high"),
    ("gpt-5.4-mini-medium", "gpt-5-4-mini-medium"),
    ("gpt-5.4-mini-low", "gpt-5-4-mini-low"),
    ("gpt-5.4", "gpt-5-4-medium"),
    // GPT-5.3-Codex
    ("gpt-5.3-codex-xhigh-fast", "gpt-5-3-codex-xhigh-priority"),
    ("gpt-5.3-codex-high-fast", "gpt-5-3-codex-high-priority"),
    ("gpt-5.3-codex-medium-fast", "gpt-5-3-codex-medium-priority"),
    ("gpt-5.3-codex-low-fast", "gpt-5-3-codex-low-priority"),
    ("gpt-5.3-codex-xhigh", "gpt-5-3-codex-xhigh"),
    ("gpt-5.3-codex-high", "gpt-5-3-codex-high"),
    ("gpt-5.3-codex-medium", "gpt-5-3-codex-medium"),
    ("gpt-5.3-codex-low", "gpt-5-3-codex-low"),
    ("gpt-5.3-codex", "gpt-5-3-codex-medium"),
    // GPT-5.2
    ("gpt-5.2-xhigh", "MODEL_GPT_5_2_XHIGH"),
    ("gpt-5.2-high", "MODEL_GPT_5_2_HIGH"),
    ("gpt-5.2-medium", "MODEL_GPT_5_2_MEDIUM"),
    ("gpt-5.2-low", "MODEL_GPT_5_2_LOW"),
    ("gpt-5.2-none", "MODEL_GPT_5_2_NONE"),
    ("gpt-5.2", "MODEL_GPT_5_2_MEDIUM"),
    // GPT-5
    ("gpt-5", "gpt-5"),
    // GPT-4.1 / 4o
    ("gpt-4.1", "MODEL_CHAT_GPT_4_1_2025_04_14"),
    ("gpt-4.1-mini", "gpt-4.1-mini"),
    ("gpt-4o", "MODEL_CHAT_GPT_4O_2024_08_06"),
    // Gemini
    ("gemini-3.1-pro-high", "gemini-3-1-pro-high"),
    ("gemini-3.1-pro-low", "gemini-3-1-pro-low"),
    ("gemini-3.1-pro", "gemini-3-1-pro-high"),
    (
        "gemini-3.0-flash-high",
        "MODEL_GOOGLE_GEMINI_3_0_FLASH_HIGH",
    ),
    (
        "gemini-3.0-flash-medium",
        "MODEL_GOOGLE_GEMINI_3_0_FLASH_MEDIUM",
    ),
    ("gemini-3.0-flash-low", "MODEL_GOOGLE_GEMINI_3_0_FLASH_LOW"),
    (
        "gemini-3.0-flash-minimal",
        "MODEL_GOOGLE_GEMINI_3_0_FLASH_MINIMAL",
    ),
    ("gemini-3.0-flash", "MODEL_GOOGLE_GEMINI_3_0_FLASH_HIGH"),
    ("gemini-2.5-pro", "MODEL_GOOGLE_GEMINI_2_5_PRO"),
    // Others
    ("deepseek-v4", "deepseek-v4"),
    ("kimi-k2.6", "kimi-k2-6"),
    ("kimi-k2.5", "kimi-k2-5"),
    ("glm-5.1", "glm-5-1"),
];

/// Map a catalog Windsurf model id to its Codeium wire alias (`resolveWsModelId`).
pub fn resolve_windsurf_model_id(model: &str) -> &str {
    WINDSURF_MODEL_ALIAS_MAP
        .iter()
        .find(|(k, _)| *k == model)
        .map(|(_, v)| *v)
        .unwrap_or(model)
}

/// One Windsurf chat turn for `GetChatMessage`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindsurfMessage {
    pub role: String,
    pub content: String,
    pub tool_call_id: Option<String>,
}

/// Encode `GetChatMessageRequest` protobuf body (`buildGetChatMessageRequest`).
pub fn build_windsurf_get_chat_message_request(
    api_key: &str,
    model: &str,
    messages: &[WindsurfMessage],
) -> Vec<u8> {
    let session_id = uuid::Uuid::new_v4().to_string();
    let cascade_id = uuid::Uuid::new_v4().to_string();

    let mut metadata = encode_field_str(1, api_key);
    metadata.extend_from_slice(&encode_field_str(2, WS_IDE_NAME));
    metadata.extend_from_slice(&encode_field_str(3, WS_IDE_VERSION));
    metadata.extend_from_slice(&encode_field_str(4, WS_EXT_VERSION));
    metadata.extend_from_slice(&encode_field_str(5, &session_id));
    metadata.extend_from_slice(&encode_field_str(6, WS_LOCALE));

    let model_or_alias = encode_field_str(1, model);

    let mut out = encode_field_bytes(1, &metadata);
    out.extend_from_slice(&encode_field_str(2, &cascade_id));
    out.extend_from_slice(&encode_field_bytes(3, &model_or_alias));
    for m in messages {
        let mut cm = encode_field_str(1, &m.role);
        cm.extend_from_slice(&encode_field_str(2, &m.content));
        if let Some(tcid) = m.tool_call_id.as_deref().filter(|s| !s.is_empty()) {
            cm.extend_from_slice(&encode_field_str(3, tcid));
        }
        out.extend_from_slice(&encode_field_bytes(4, &cm));
    }
    out
}

/// Wrap a protobuf payload in a 5-byte gRPC-web data frame (`[0x00, u32be len, payload]`).
pub fn grpc_web_frame(payload: &[u8]) -> Vec<u8> {
    wrap_connect_rpc_frame(payload, false)
}

/// Decoded Windsurf `CompletionChunk` (`decodeCompletionChunk`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindsurfChunk {
    Content(String),
    Done {
        prompt_tokens: u64,
        completion_tokens: u64,
    },
    Error(String),
    Unknown,
}

/// Decode a Windsurf `CompletionChunk` protobuf payload (`windsurf.js:311-348`).
pub fn decode_windsurf_completion_chunk(buf: &[u8]) -> WindsurfChunk {
    let fields = decode_message(buf);
    if let Some(content_bytes) = fields
        .get(&1)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        let inner = decode_message(content_bytes);
        if let Some(text) = inner
            .get(&1)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_str)
        {
            return WindsurfChunk::Content(text);
        }
    }
    if let Some(done_bytes) = fields
        .get(&3)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        let done = decode_message(done_bytes);
        let (prompt_tokens, completion_tokens) = done
            .get(&1)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_bytes)
            .map(|ub| {
                let u = decode_message(ub);
                let p = u
                    .get(&1)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_varint)
                    .unwrap_or(0);
                let c = u
                    .get(&2)
                    .and_then(|v| v.first())
                    .and_then(ProtoValue::as_varint)
                    .unwrap_or(0);
                (p, c)
            })
            .unwrap_or((0, 0));
        return WindsurfChunk::Done {
            prompt_tokens,
            completion_tokens,
        };
    }
    if let Some(err_bytes) = fields
        .get(&4)
        .and_then(|v| v.first())
        .and_then(ProtoValue::as_bytes)
    {
        let inner = decode_message(err_bytes);
        let msg = inner
            .get(&1)
            .and_then(|v| v.first())
            .and_then(ProtoValue::as_str)
            .unwrap_or_else(|| "unknown windsurf error".to_string());
        return WindsurfChunk::Error(msg);
    }
    WindsurfChunk::Unknown
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%' {
            if let (Some(&h1), Some(&h2)) = (bytes.get(i + 1), bytes.get(i + 2)) {
                let hex_pair = [h1, h2];
                if let Ok(s) = std::str::from_utf8(&hex_pair) {
                    if let Ok(val) = u8::from_str_radix(s, 16) {
                        out.push(val);
                        i += 3;
                        continue;
                    }
                }
            }
        }
        out.push(b);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse a gRPC-web trailer frame (`flag == 0x80`), returning `Some(error_message)` on non-zero `grpc-status`.
pub fn parse_grpc_web_trailer(payload: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(payload).ok()?;
    let mut status: Option<&str> = None;
    let mut msg: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((k, v)) = trimmed.split_once(':') {
            let k_lower = k.trim().to_ascii_lowercase();
            let v_trim = v.trim();
            if k_lower == "grpc-status" {
                status = Some(v_trim);
            } else if k_lower == "grpc-message" {
                msg = Some(v_trim);
            }
        }
    }
    let st = status?;
    if st == "0" {
        return None;
    }
    Some(match msg {
        Some(m) if !m.is_empty() => percent_decode_utf8(m),
        _ => format!("gRPC status {st}"),
    })
}

fn openai_messages_to_windsurf(messages: &[Value]) -> Vec<WindsurfMessage> {
    let mut out = Vec::with_capacity(messages.len().max(1));
    for m in messages {
        let role = m
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .to_string();
        let content = match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|p| {
                    if p.get("type").and_then(Value::as_str) == Some("text") {
                        p.get("text").and_then(Value::as_str)
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        let tool_call_id = m
            .get("tool_call_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        out.push(WindsurfMessage {
            role,
            content,
            tool_call_id,
        });
    }
    if out.is_empty() {
        out.push(WindsurfMessage {
            role: "user".into(),
            content: String::new(),
            tool_call_id: None,
        });
    }
    out
}

async fn execute_windsurf(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let api_key = req.credentials.token().unwrap_or("");
    let ws_model = resolve_windsurf_model_id(req.model);
    let raw_msgs = req
        .body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let ws_msgs = openai_messages_to_windsurf(raw_msgs);
    let proto_payload = build_windsurf_get_chat_message_request(api_key, ws_model, &ws_msgs);
    let framed = grpc_web_frame(&proto_payload);

    let url = registry::transport("windsurf")
        .and_then(|t| t.base_url.clone())
        .unwrap_or_else(|| WS_CHAT_URL.to_string());
    let mut headers = IndexMap::new();
    headers.insert("Content-Type".into(), "application/grpc-web+proto".into());
    headers.insert("Accept".into(), "application/grpc-web+proto".into());
    if !api_key.is_empty() {
        headers.insert("Authorization".into(), format!("Bearer {api_key}"));
    }
    headers.insert("User-Agent".into(), format!("windsurf/{WS_IDE_VERSION}"));
    headers.insert("X-Grpc-Web".into(), "1".into());
    apply_override_headers(&mut headers, req.provider_overrides);

    let timeout = req
        .provider_overrides
        .and_then(|o| o.get("connectTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(cfg.fetch_connect_timeout);

    let client = clients
        .client_for(&url, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;
    let upstream = tokio::time::timeout(
        timeout,
        client
            .post(&url)
            .headers(header_map_from_index(&headers))
            .body(framed)
            .send(),
    )
    .await
    .map_err(|_| ExecutorError::Timeout("Windsurf gRPC-web request timed out".into()))?
    .map_err(|e| ExecutorError::Transport(e.to_string()))?;

    if !upstream.status().is_success() {
        return Ok(ExecuteResponse {
            response: upstream,
            url,
            headers,
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    let response_id = format!("chatcmpl-ws-{}", chrono::Utc::now().timestamp_millis());
    let created = chrono::Utc::now().timestamp();
    let model_owned = req.model.to_string();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

    tokio::spawn(async move {
        let mut upstream_stream = upstream.bytes_stream();
        let mut pending: Vec<u8> = Vec::new();
        let mut role_emitted = false;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut had_error: Option<String> = None;

        while let Some(item) = upstream_stream.next().await {
            let chunk = match item {
                Ok(b) => b,
                Err(e) => {
                    had_error = Some(format!("Windsurf stream error: {e}"));
                    break;
                }
            };
            pending.extend_from_slice(&chunk);

            while let Some(hdr) = pending.get(0..5) {
                let Some(&flag) = hdr.first() else {
                    break;
                };
                let Some(len_slice) = hdr.get(1..5) else {
                    break;
                };
                let Ok(len_arr): Result<[u8; 4], _> = len_slice.try_into() else {
                    break;
                };
                let len = u32::from_be_bytes(len_arr) as usize;
                let Some(end) = 5usize.checked_add(len) else {
                    break;
                };
                if pending.len() < end {
                    break;
                }
                let payload: Vec<u8> = pending.get(5..end).unwrap_or(&[]).to_vec();
                pending.drain(..end);

                if flag == 0x80 {
                    if let Some(err) = parse_grpc_web_trailer(&payload) {
                        had_error = Some(err);
                    }
                    continue;
                }
                if flag != 0x00 {
                    continue;
                }
                match decode_windsurf_completion_chunk(&payload) {
                    WindsurfChunk::Content(text) if !text.is_empty() => {
                        if !role_emitted {
                            let role_sse = format_openai_sse_chunk(
                                &response_id,
                                created,
                                &model_owned,
                                json!({ "role": "assistant", "content": "" }),
                                None,
                                None,
                            );
                            if tx.send(Ok(Bytes::from(role_sse))).await.is_err() {
                                return;
                            }
                            role_emitted = true;
                        }
                        let delta_sse = format_openai_sse_chunk(
                            &response_id,
                            created,
                            &model_owned,
                            json!({ "content": text }),
                            None,
                            None,
                        );
                        if tx.send(Ok(Bytes::from(delta_sse))).await.is_err() {
                            return;
                        }
                    }
                    WindsurfChunk::Done {
                        prompt_tokens: p,
                        completion_tokens: c,
                    } => {
                        prompt_tokens = p;
                        completion_tokens = c;
                    }
                    WindsurfChunk::Error(msg) => {
                        had_error = Some(msg);
                    }
                    _ => {}
                }
            }
        }

        if let Some(err) = had_error {
            let err_sse = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({ "error": { "message": err, "type": "windsurf_error", "code": "upstream_error" } })
            );
            let _ = tx.send(Ok(Bytes::from(err_sse))).await;
            return;
        }

        let usage = if prompt_tokens > 0 || completion_tokens > 0 {
            Some(json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens.saturating_add(completion_tokens),
            }))
        } else {
            None
        };
        let finish = format_openai_sse_chunk(
            &response_id,
            created,
            &model_owned,
            json!({}),
            Some("stop"),
            usage.as_ref(),
        );
        let _ = tx.send(Ok(Bytes::from(finish))).await;
        let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
    });

    let sse_resp = build_synthetic_response(
        200,
        &sse_response_headers(),
        reqwest::Body::wrap_stream(ReceiverStream::new(rx)),
    );
    Ok(ExecuteResponse {
        response: sse_resp,
        url,
        headers,
        transformed_body: req.body.clone(),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ═════════════════════════════════════════════════════════════════════════════
// 4. TRAE EXECUTOR — 2-STEP SOLO PROTOCOL (`open-sse/executors/trae.js`)
// ═════════════════════════════════════════════════════════════════════════════

const TRAE_DEFAULT_BASE: &str = "https://core-normal.trae.ai/api/remote/v1";
const TRAE_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 \
                       (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";

/// Flatten OpenAI chat messages into Trae SOLO's JSON-encoded content-block query string.
pub fn flatten_trae_query(messages: &[Value]) -> String {
    let mut parts = Vec::with_capacity(messages.len());
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let content = match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|p| p.as_str().or_else(|| p.get("text").and_then(Value::as_str)))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        };
        match role {
            "system" => parts.push(format!("[System]\n{content}")),
            "assistant" => parts.push(format!("[Assistant]\n{content}")),
            _ => parts.push(content),
        }
    }
    json!([{ "type": "text", "data": { "content": parts.join("\n\n") } }]).to_string()
}

/// Resolve Trae SOLO session mode & model selection strategy (`resolveMode`).
pub fn resolve_trae_mode(model: &str) -> (&'static str, &'static str, String) {
    let lower = model.trim().to_ascii_lowercase();
    if matches!(lower.as_str(), "work" | "auto-work" | "solo-work") {
        return ("work", "auto", String::new());
    }
    if lower.is_empty() || lower == "auto" {
        return ("code", "auto", String::new());
    }
    ("code", "manual", model.to_string())
}

fn psd_str_or<'a>(psd: &'a Map<String, Value>, key: &str, default: &'a str) -> &'a str {
    psd.get(key)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .unwrap_or(default)
}

fn build_trae_common_params(
    psd: &Map<String, Value>,
    mode: &str,
    session_id: Option<&str>,
) -> String {
    let region = psd_str_or(psd, "region", "US-East");
    let mut cp = json!({
        "language": "en-us",
        "app_language": psd_str_or(psd, "appLanguage", "en"),
        "quality": "stable",
        "app_version": psd_str_or(psd, "appVersion", "1.0.0.1229"),
        "web_id": psd_str_or(psd, "webId", ""),
        "user_identity": psd_str_or(psd, "userIdentity", "Free"),
        "is_freshman": "0",
        "biz_user_id": psd_str_or(psd, "bizUserId", ""),
        "user_unique_id": psd_str_or(psd, "userUniqueId", ""),
        "scope": psd_str_or(psd, "scope", "marscode-us"),
        "tenant": psd_str_or(psd, "tenant", "marscode"),
        "region": region,
        "aiRegion": psd_str_or(psd, "aiRegion", region),
        "is_privacy_mode": 0,
        "privacy_mode": "off",
        "solo_chat_mode": mode,
    });
    if let (Some(sid), Some(obj)) = (session_id, cp.as_object_mut()) {
        obj.insert("biz_session_id".into(), json!(sid));
    }
    cp.to_string()
}

/// Stateful Trae SOLO SSE event accumulator (`plan_item`, `token_usage`, `done`, `error`).
#[derive(Debug, Default)]
pub struct TraeEventAccumulator {
    order: Vec<String>,
    thoughts: HashMap<String, String>,
    sent_chars: usize,
    pub usage: Option<Value>,
    pub error: Option<String>,
    pub done: bool,
}

impl TraeEventAccumulator {
    /// Process one `(event_type, data_json)` SOLO SSE frame.
    /// Returns any newly appended assistant text delta and sets `self.done = true` on `done`/`error`.
    pub fn push(&mut self, event: Option<&str>, data: &Value) -> Option<String> {
        match event {
            Some("error") => {
                let code = data
                    .get("code")
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                let message = data.get("message").and_then(Value::as_str).unwrap_or("");
                self.error = Some(format!("trae {code}: {message}"));
                self.done = true;
                None
            }
            Some("token_usage") => {
                self.usage = Some(json!({
                    "prompt_tokens": data.get("prompt_tokens").and_then(Value::as_i64).unwrap_or(0),
                    "completion_tokens": data.get("completion_tokens").and_then(Value::as_i64).unwrap_or(0),
                    "total_tokens": data.get("total_tokens").and_then(Value::as_i64).unwrap_or(0),
                }));
                None
            }
            Some("plan_item") => {
                let pid = data
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())?;
                if !self.thoughts.contains_key(pid) {
                    self.order.push(pid.to_string());
                    self.thoughts.insert(pid.to_string(), String::new());
                }
                let thought = data.get("thought").and_then(Value::as_str).unwrap_or("");
                if let Some(existing) = self.thoughts.get_mut(pid) {
                    if thought.len() >= existing.len() {
                        *existing = thought.to_string();
                    }
                }
                let full = self.full_text();
                let total_chars = full.chars().count();
                if total_chars > self.sent_chars {
                    let piece: String = full.chars().skip(self.sent_chars).collect();
                    self.sent_chars = total_chars;
                    if !piece.is_empty() {
                        return Some(piece);
                    }
                }
                None
            }
            Some("done") => {
                self.done = true;
                None
            }
            _ => None,
        }
    }

    pub fn full_text(&self) -> String {
        let mut out = String::new();
        for id in &self.order {
            if let Some(t) = self.thoughts.get(id) {
                out.push_str(t);
            }
        }
        out
    }
}

/// Translate raw Trae SOLO SSE text into OpenAI SSE chunks (pure helper for unit tests & streaming).
pub fn translate_trae_sse_to_openai_chunks(
    sse_text: &str,
    response_id: &str,
    created: i64,
    model: &str,
) -> Vec<String> {
    let mut out = vec![format_openai_sse_chunk(
        response_id,
        created,
        model,
        json!({ "role": "assistant" }),
        None,
        None,
    )];
    let mut acc = TraeEventAccumulator::default();
    let mut current_ev: Option<String> = None;

    for raw_line in sse_text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if let Some(ev) = line.strip_prefix("event:") {
            current_ev = Some(ev.trim().to_string());
        } else if let Some(payload) = line.strip_prefix("data:") {
            let trimmed = payload.trim();
            let data = serde_json::from_str::<Value>(trimmed)
                .unwrap_or_else(|_| json!({ "_raw": trimmed }));
            if let Some(piece) = acc.push(current_ev.as_deref(), &data) {
                out.push(format_openai_sse_chunk(
                    response_id,
                    created,
                    model,
                    json!({ "content": piece }),
                    None,
                    None,
                ));
            }
            if acc.done {
                break;
            }
        } else if line.is_empty() {
            current_ev = None;
        }
    }

    if let Some(err) = acc.error {
        let err_chunk = json!({
            "id": response_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
            "choices": [],
            "error": { "message": err, "type": "api_error" },
        });
        out.push(format!("data: {err_chunk}\n\n"));
    } else {
        out.push(format_openai_sse_chunk(
            response_id,
            created,
            model,
            json!({}),
            Some("stop"),
            None,
        ));
        if let Some(usage) = acc.usage {
            let usage_chunk = json!({
                "id": response_id,
                "object": "chat.completion.chunk",
                "created": created,
                "model": model,
                "choices": [],
                "usage": usage,
            });
            out.push(format!("data: {usage_chunk}\n\n"));
        }
    }
    out.push("data: [DONE]\n\n".to_string());
    out
}

async fn execute_trae(
    clients: &HttpClients,
    cfg: &RuntimeConfig,
    req: &ExecuteRequest<'_>,
) -> Result<ExecuteResponse, ExecutorError> {
    let base = registry::transport("trae")
        .and_then(|t| t.base_url.clone())
        .unwrap_or_else(|| TRAE_DEFAULT_BASE.to_string())
        .trim_end_matches('/')
        .to_string();
    let token = req.credentials.access_token_str().unwrap_or("");
    let psd = &req.credentials.provider_specific_data;

    let mut headers = IndexMap::new();
    headers.insert("Authorization".into(), format!("Cloud-IDE-JWT {token}"));
    headers.insert("Content-Type".into(), "application/json".into());
    headers.insert("X-Trae-Client-Type".into(), "web".into());
    headers.insert(
        "X-Preferenced-Language".into(),
        psd.get("appLanguage")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("en")
            .to_string(),
    );
    headers.insert(
        "x-user-region".into(),
        psd.get("userRegion")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("US")
            .to_string(),
    );
    headers.insert("Referer".into(), "https://solo.trae.ai/".into());
    headers.insert("User-Agent".into(), TRAE_UA.into());
    headers.insert(
        "Accept".into(),
        if req.stream {
            "text/event-stream"
        } else {
            "application/json"
        }
        .into(),
    );
    apply_override_headers(&mut headers, req.provider_overrides);

    let messages = req
        .body
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let query = flatten_trae_query(messages);
    let (mode, strategy, model_name) = resolve_trae_mode(req.model);

    let create_url = format!("{base}/chat_sessions");
    let create_body = json!({
        "mode": mode,
        "environment_id": "default",
        "initial_message": {
            "chat_session_id": "",
            "content": [],
            "query": query,
            "model_name": model_name,
            "agent_type": "solo_agent_remote",
            "model_selection_strategy": strategy,
            "common_params": build_trae_common_params(psd, mode, None),
        },
        "env": "remote",
        "auto_create_project": false,
        "origin": "web",
    });

    let timeout = req
        .provider_overrides
        .and_then(|o| o.get("connectTimeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .unwrap_or(cfg.fetch_connect_timeout);

    let client = clients
        .client_for(&create_url, Some(req.credentials))
        .map_err(ExecutorError::Proxy)?;

    let err_exec = |message: String, hdrs: IndexMap<String, String>| ExecuteResponse {
        response: build_synthetic_json_response(
            502,
            &json!({ "error": { "message": message, "type": "api_error", "code": "" } }),
        ),
        url: base.clone(),
        headers: hdrs,
        transformed_body: req.body.clone(),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    };

    // Step 1: POST /chat_sessions
    let create_resp = match tokio::time::timeout(
        timeout,
        client
            .post(&create_url)
            .headers(header_map_from_index(&headers))
            .json(&create_body)
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return Ok(err_exec(e.to_string(), headers)),
        Err(_) => {
            return Ok(err_exec(
                "Trae create_session timed out".to_string(),
                headers,
            ))
        }
    };
    let create_status = create_resp.status();
    let create_text = create_resp.text().await.unwrap_or_default();
    if !create_status.is_success() {
        return Ok(err_exec(
            format!("[{}] {}", create_status.as_u16(), create_text),
            headers,
        ));
    }
    let create_json: Value = match serde_json::from_str(&create_text) {
        Ok(v) => v,
        Err(e) => return Ok(err_exec(format!("Trae create_session JSON: {e}"), headers)),
    };
    if create_json.get("code").and_then(Value::as_i64) != Some(0) {
        return Ok(err_exec(
            format!("Trae create_session: {create_text}"),
            headers,
        ));
    }
    let session_id = create_json
        .pointer("/data/chat_session_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let message_id = create_json
        .pointer("/data/message_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if session_id.is_empty() || message_id.is_empty() {
        return Ok(err_exec(
            "Trae create_session missing chat_session_id or message_id".to_string(),
            headers,
        ));
    }

    // Step 2: GET /chat_sessions/{id}/events?reply_to_message_id={message_id}
    let encoded_reply: String =
        url::form_urlencoded::byte_serialize(message_id.as_bytes()).collect();
    let events_url =
        format!("{base}/chat_sessions/{session_id}/events?reply_to_message_id={encoded_reply}");
    let stream_timeout = std::env::var("TRAE_STREAM_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&n| n > 0)
        .map(Duration::from_millis)
        .unwrap_or_else(|| Duration::from_millis(300_000));

    let events_resp = match tokio::time::timeout(
        timeout,
        client
            .get(&events_url)
            .headers(header_map_from_index(&headers))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) if r.status().is_success() => r,
        Ok(Ok(r)) => {
            return Ok(err_exec(
                format!("[{}] events stream failed", r.status().as_u16()),
                headers,
            ))
        }
        Ok(Err(e)) => return Ok(err_exec(e.to_string(), headers)),
        Err(_) => return Ok(err_exec("Trae events stream timed out".into(), headers)),
    };

    let response_id = format!("chatcmpl-trae-{}", chrono::Utc::now().timestamp_millis());
    let created = chrono::Utc::now().timestamp();
    let model_owned = req.model.to_string();

    if req.stream {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        tokio::spawn(async move {
            let role_chunk = format_openai_sse_chunk(
                &response_id,
                created,
                &model_owned,
                json!({ "role": "assistant" }),
                None,
                None,
            );
            if tx.send(Ok(Bytes::from(role_chunk))).await.is_err() {
                return;
            }
            let mut acc = TraeEventAccumulator::default();
            let mut buf = String::new();
            let mut current_ev: Option<String> = None;
            let mut byte_stream = events_resp.bytes_stream();
            let deadline = tokio::time::Instant::now() + stream_timeout;

            loop {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    acc.error = Some("trae stream timeout".to_string());
                    break;
                }
                let next_item = tokio::time::timeout(remaining, byte_stream.next()).await;
                let Ok(Some(chunk_res)) = next_item else {
                    break;
                };
                let Ok(bytes) = chunk_res else {
                    break;
                };
                buf.push_str(&String::from_utf8_lossy(&bytes));
                while let Some(nl) = buf.find('\n') {
                    let line = buf
                        .get(..nl)
                        .unwrap_or("")
                        .trim_end_matches('\r')
                        .to_string();
                    buf.drain(..=nl);
                    if let Some(ev) = line.strip_prefix("event:") {
                        current_ev = Some(ev.trim().to_string());
                    } else if let Some(payload) = line.strip_prefix("data:") {
                        let trimmed = payload.trim();
                        let data = serde_json::from_str::<Value>(trimmed)
                            .unwrap_or_else(|_| json!({ "_raw": trimmed }));
                        if let Some(piece) = acc.push(current_ev.as_deref(), &data) {
                            let sse = format_openai_sse_chunk(
                                &response_id,
                                created,
                                &model_owned,
                                json!({ "content": piece }),
                                None,
                                None,
                            );
                            if tx.send(Ok(Bytes::from(sse))).await.is_err() {
                                return;
                            }
                        }
                        if acc.done {
                            break;
                        }
                    } else if line.is_empty() {
                        current_ev = None;
                    }
                }
                if acc.done {
                    break;
                }
            }

            if let Some(err) = acc.error {
                let err_chunk = json!({
                    "id": response_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model_owned,
                    "choices": [],
                    "error": { "message": err, "type": "api_error" },
                });
                let _ = tx
                    .send(Ok(Bytes::from(format!("data: {err_chunk}\n\n"))))
                    .await;
            } else {
                let finish = format_openai_sse_chunk(
                    &response_id,
                    created,
                    &model_owned,
                    json!({}),
                    Some("stop"),
                    None,
                );
                let _ = tx.send(Ok(Bytes::from(finish))).await;
                if let Some(usage) = acc.usage {
                    let usage_chunk = json!({
                        "id": response_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model_owned,
                        "choices": [],
                        "usage": usage,
                    });
                    let _ = tx
                        .send(Ok(Bytes::from(format!("data: {usage_chunk}\n\n"))))
                        .await;
                }
            }
            let _ = tx.send(Ok(Bytes::from_static(b"data: [DONE]\n\n"))).await;
        });

        return Ok(ExecuteResponse {
            response: build_synthetic_response(
                200,
                &sse_response_headers(),
                reqwest::Body::wrap_stream(ReceiverStream::new(rx)),
            ),
            url: base,
            headers,
            transformed_body: req.body.clone(),
            response_format: Some(Format::OpenAi),
            renamed_tool_names: None,
        });
    }

    // Non-streaming: collect events to completion
    let mut acc = TraeEventAccumulator::default();
    let mut buf = String::new();
    let mut current_ev: Option<String> = None;
    let mut byte_stream = events_resp.bytes_stream();
    let deadline = tokio::time::Instant::now() + stream_timeout;

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(err_exec("trae stream timeout".to_string(), headers));
        }
        let Ok(Some(chunk_res)) = tokio::time::timeout(remaining, byte_stream.next()).await else {
            break;
        };
        let Ok(bytes) = chunk_res else {
            break;
        };
        buf.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(nl) = buf.find('\n') {
            let line = buf
                .get(..nl)
                .unwrap_or("")
                .trim_end_matches('\r')
                .to_string();
            buf.drain(..=nl);
            if let Some(ev) = line.strip_prefix("event:") {
                current_ev = Some(ev.trim().to_string());
            } else if let Some(payload) = line.strip_prefix("data:") {
                let trimmed = payload.trim();
                let data = serde_json::from_str::<Value>(trimmed)
                    .unwrap_or_else(|_| json!({ "_raw": trimmed }));
                let _ = acc.push(current_ev.as_deref(), &data);
                if acc.done {
                    break;
                }
            } else if line.is_empty() {
                current_ev = None;
            }
        }
        if acc.done {
            break;
        }
    }

    if let Some(err) = acc.error {
        return Ok(err_exec(err, headers));
    }
    let mut out = json!({
        "id": response_id,
        "object": "chat.completion",
        "created": created,
        "model": model_owned,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": acc.full_text() },
            "finish_reason": "stop",
        }],
    });
    if let (Some(usage), Some(obj)) = (acc.usage, out.as_object_mut()) {
        obj.insert("usage".into(), usage);
    }
    Ok(ExecuteResponse {
        response: build_synthetic_json_response(200, &out),
        url: base,
        headers,
        transformed_body: req.body.clone(),
        response_format: Some(Format::OpenAi),
        renamed_tool_names: None,
    })
}

// ═════════════════════════════════════════════════════════════════════════════
// 5. GEMINI 4 LONG DECODE MULTI-HOP CONTINUATION (`geminiLongDecode.js`)
// ═════════════════════════════════════════════════════════════════════════════

pub const GEMINI_HOP_OUTPUT_TOKENS: i64 = 65_536;
pub const GEMINI_LONG_DECODE_MAX_OUTPUT: i64 = 1_048_576;
pub const GEMINI_FINISH_CONTINUATION: &str = "CONTINUATION";
pub const GEMINI_FINISH_MAX_TOKENS: &str = "MAX_TOKENS";
pub const MAX_CONTINUATION_HOPS: usize = 20;

/// Whether the model supports Gemini 4 multi-hop long decode (`supportsGeminiLongDecode`).
pub fn supports_gemini_long_decode(provider: &str, model: &str) -> bool {
    registry::capabilities::get_capabilities_for_model(provider, model).long_decode
}

/// Long decode runs only when the caller asked for more than a single hop can return
/// (`wantsGeminiLongDecode(provider, model, generationConfig, stream = false)`).
///
/// The non-streaming hop budget is `caps.nonStreamingHopTokens` when set (Gemini 4 Carbon
/// publishes 32768), otherwise the streaming 64K constant.
pub fn wants_gemini_long_decode(
    provider: &str,
    model: &str,
    generation_config: Option<&Value>,
) -> bool {
    let max_out = generation_config
        .and_then(|gc| {
            gc.get("maxOutputTokens")
                .or_else(|| gc.get("max_output_tokens"))
        })
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(0);
    let caps = registry::capabilities::get_capabilities_for_model(provider, model);
    if !caps.long_decode {
        return false;
    }
    let limit = caps
        .non_streaming_hop_tokens
        .unwrap_or(GEMINI_HOP_OUTPUT_TOKENS);
    max_out > limit
}

/// Sum numeric `usageMetadata` fields across hops (`addGeminiUsage`).
pub fn add_gemini_usage(
    total: &Map<String, Value>,
    usage: Option<&Map<String, Value>>,
) -> Map<String, Value> {
    let mut out = total.clone();
    let Some(u) = usage else {
        return out;
    };
    for (k, v) in u {
        if let Some(n) = v.as_i64() {
            let prev = out.get(k).and_then(Value::as_i64).unwrap_or(0);
            out.insert(k.clone(), json!(prev.saturating_add(n)));
        } else if let Some(f) = v.as_f64().filter(|f| f.is_finite()) {
            let prev = out.get(k).and_then(Value::as_f64).unwrap_or(0.0);
            out.insert(k.clone(), json!(prev + f));
        } else {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

fn unwrap_gemini_envelope(root: &Value) -> (&Value, bool) {
    if let Some(obj) = root.as_object() {
        if !obj.contains_key("candidates") {
            if let Some(inner) = obj.get("response").filter(|v| v.is_object()) {
                return (inner, true);
            }
        }
    }
    (root, false)
}

/// Detect `finishReason == "CONTINUATION"` and extract its `continuationToken`.
pub fn read_gemini_continuation(resp: &Value) -> (Option<&Value>, Option<String>) {
    let (inner, _) = unwrap_gemini_envelope(resp);
    let cand = inner
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let is_cont = cand
        .and_then(|c| c.get("finishReason"))
        .and_then(Value::as_str)
        == Some(GEMINI_FINISH_CONTINUATION);
    let token = if is_cont {
        cand.and_then(|c| c.get("continuationToken"))
            .or_else(|| inner.get("continuationToken"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };
    (cand, token)
}

/// Build the identical request body carrying only the latest `continuationToken`.
pub fn build_gemini_continuation_body(
    provider: &str,
    base_body: &Value,
    continuation_token: &str,
) -> Value {
    let mut next = base_body.clone();
    if let Some(obj) = next.as_object_mut() {
        let uses_envelope = matches!(provider, "antigravity" | "gemini-cli")
            || obj.get("request").is_some_and(Value::is_object);
        if uses_envelope {
            let mut req_map = obj
                .get("request")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            req_map.insert("continuationToken".into(), json!(continuation_token));
            obj.insert("request".into(), Value::Object(req_map));
        } else {
            obj.insert("continuationToken".into(), json!(continuation_token));
        }
    }
    next
}

/// Pure SSE line transformer for Gemini long decode streaming (`transformLine` in `geminiLongDecode.js:137-160`).
#[derive(Debug, Default)]
pub struct GeminiLongDecodeSseState {
    pub pending_token: Option<String>,
    pub usage_base: Map<String, Value>,
    pub hop_usage: Option<Map<String, Value>>,
    pub wrapped: bool,
}

impl GeminiLongDecodeSseState {
    pub fn transform_line(&mut self, raw_line: &str) -> String {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let Some(rest) = line.strip_prefix("data:") else {
            return format!("{line}\n");
        };
        let Ok(mut obj) = serde_json::from_str::<Value>(rest.trim_start()) else {
            return format!("{line}\n");
        };
        if !obj.is_object() {
            return format!("{line}\n");
        }

        let is_wrapped =
            obj.get("candidates").is_none() && obj.get("response").is_some_and(Value::is_object);
        if is_wrapped {
            self.wrapped = true;
        }
        let target = if is_wrapped {
            obj.get_mut("response")
        } else {
            Some(&mut obj)
        };

        if let Some(resp_obj) = target.and_then(Value::as_object_mut) {
            let top_token = resp_obj
                .get("continuationToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);

            if let Some(cand) = resp_obj
                .get_mut("candidates")
                .and_then(Value::as_array_mut)
                .and_then(|a| a.first_mut())
                .and_then(Value::as_object_mut)
            {
                let is_cont = cand.get("finishReason").and_then(Value::as_str)
                    == Some(GEMINI_FINISH_CONTINUATION);
                let cand_token = cand
                    .get("continuationToken")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if is_cont {
                    if let Some(tok) = cand_token.or(top_token) {
                        self.pending_token = Some(tok);
                        cand.remove("finishReason");
                    } else {
                        cand.insert("finishReason".into(), json!(GEMINI_FINISH_MAX_TOKENS));
                    }
                }
                cand.remove("continuationToken");
            }
            resp_obj.remove("continuationToken");

            if let Some(um) = resp_obj
                .get("usageMetadata")
                .and_then(Value::as_object)
                .cloned()
            {
                self.hop_usage = Some(um.clone());
                let summed = add_gemini_usage(&self.usage_base, Some(&um));
                resp_obj.insert("usageMetadata".into(), Value::Object(summed));
            }
        }

        let serialized = serde_json::to_string(&obj).unwrap_or_else(|_| "{}".into());
        format!("data: {serialized}\n")
    }

    pub fn advance_hop(&mut self) {
        self.usage_base = add_gemini_usage(&self.usage_base, self.hop_usage.as_ref());
        self.hop_usage = None;
    }

    pub fn truncated_finish_event(&self) -> String {
        let mut resp = Map::new();
        resp.insert(
            "candidates".into(),
            json!([{ "finishReason": GEMINI_FINISH_MAX_TOKENS, "index": 0 }]),
        );
        let usage = add_gemini_usage(&self.usage_base, self.hop_usage.as_ref());
        if !usage.is_empty() {
            resp.insert("usageMetadata".into(), Value::Object(usage));
        }
        let payload = if self.wrapped {
            json!({ "response": Value::Object(resp) })
        } else {
            Value::Object(resp)
        };
        format!("data: {payload}\n\n")
    }
}

fn rebuilt_gemini_headers(source: &HeaderMap) -> HeaderMap {
    let mut headers = source.clone();
    headers.remove(reqwest::header::CONTENT_LENGTH);
    headers.remove(reqwest::header::CONTENT_ENCODING);
    headers
}

/// Non-streaming multi-hop Gemini 4 long decode (`continueGeminiJson`).
pub async fn continue_gemini_json<F, Fut>(
    first_response: reqwest::Response,
    mut next_hop: F,
) -> reqwest::Response
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Option<reqwest::Response>>,
{
    let status = first_response.status().as_u16();
    let headers = rebuilt_gemini_headers(first_response.headers());
    let text = first_response.text().await.unwrap_or_default();
    let Ok(root) = serde_json::from_str::<Value>(&text) else {
        return build_synthetic_response(status, &headers, reqwest::Body::from(text));
    };

    let (first, was_wrapped) = unwrap_gemini_envelope(&root);
    let (first_cand, mut token) = read_gemini_continuation(first);
    let mut parts: Vec<Value> = first_cand
        .and_then(|c| c.pointer("/content/parts"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let role = first_cand
        .and_then(|c| c.pointer("/content/role"))
        .and_then(Value::as_str)
        .unwrap_or("model")
        .to_string();
    let mut usage = add_gemini_usage(
        &Map::new(),
        first.get("usageMetadata").and_then(Value::as_object),
    );
    let mut last = first.clone();
    let mut hops = 1usize;

    while let Some(tok) = token {
        if hops >= MAX_CONTINUATION_HOPS {
            break;
        }
        let Some(resp) = next_hop(tok).await else {
            break;
        };
        if !resp.status().is_success() {
            tracing::warn!(
                status = resp.status().as_u16(),
                "LONG_DECODE continuation hop failed"
            );
            break;
        }
        let Ok(next_root) = resp.json::<Value>().await else {
            tracing::warn!("LONG_DECODE continuation hop returned invalid JSON");
            break;
        };
        let (next_val, _) = unwrap_gemini_envelope(&next_root);
        hops += 1;
        let (next_cand, next_tok) = read_gemini_continuation(next_val);
        token = next_tok;
        if let Some(np) = next_cand
            .and_then(|c| c.pointer("/content/parts"))
            .and_then(Value::as_array)
        {
            parts.extend(np.iter().cloned());
        }
        usage = add_gemini_usage(
            &usage,
            next_val.get("usageMetadata").and_then(Value::as_object),
        );
        last = next_val.clone();
    }

    if hops > 1 {
        tracing::info!(hops, "LONG_DECODE joined Gemini continuation hops");
    }

    let mut final_cand = last
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut content_obj = final_cand
        .get("content")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    content_obj.insert("role".into(), json!(role));
    content_obj.insert("parts".into(), Value::Array(parts));
    final_cand.insert("content".into(), Value::Object(content_obj));
    if final_cand.get("finishReason").and_then(Value::as_str) == Some(GEMINI_FINISH_CONTINUATION) {
        final_cand.insert("finishReason".into(), json!(GEMINI_FINISH_MAX_TOKENS));
    }
    final_cand.remove("continuationToken");

    let mut merged = last.as_object().cloned().unwrap_or_default();
    let mut new_cands = vec![Value::Object(final_cand)];
    if let Some(existing_cands) = last.get("candidates").and_then(Value::as_array) {
        if let Some(rest) = existing_cands.get(1..) {
            new_cands.extend(rest.iter().cloned());
        }
    }
    merged.insert("candidates".into(), Value::Array(new_cands));
    merged.remove("continuationToken");
    if !usage.is_empty() {
        merged.insert("usageMetadata".into(), Value::Object(usage));
    }

    let final_body = if was_wrapped {
        let mut outer = root.as_object().cloned().unwrap_or_default();
        outer.insert("response".into(), Value::Object(merged));
        Value::Object(outer)
    } else {
        Value::Object(merged)
    };
    let serialized = serde_json::to_string(&final_body).unwrap_or_else(|_| "{}".into());
    build_synthetic_response(status, &headers, reqwest::Body::from(serialized))
}

/// Streaming multi-hop Gemini 4 long decode (`continueGeminiStream`).
pub fn continue_gemini_stream<F, Fut>(
    first_response: reqwest::Response,
    mut next_hop: F,
) -> reqwest::Response
where
    F: FnMut(String) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Option<reqwest::Response>> + Send + 'static,
{
    let status = first_response.status().as_u16();
    let headers = rebuilt_gemini_headers(first_response.headers());
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);

    tokio::spawn(async move {
        let mut current_stream = first_response.bytes_stream();
        let mut state = GeminiLongDecodeSseState::default();
        let mut buffer = String::new();
        let mut hops = 1usize;

        loop {
            match current_stream.next().await {
                Some(Ok(bytes)) => {
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    let mut out_batch = String::new();
                    while let Some(nl) = buffer.find('\n') {
                        let line = buffer.get(..nl).unwrap_or("").to_string();
                        buffer.drain(..=nl);
                        out_batch.push_str(&state.transform_line(&line));
                    }
                    if !out_batch.is_empty() && tx.send(Ok(Bytes::from(out_batch))).await.is_err() {
                        return;
                    }
                }
                Some(Err(e)) => {
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    return;
                }
                None => {
                    if !buffer.is_empty() {
                        let tail = std::mem::take(&mut buffer);
                        let transformed = state.transform_line(&tail);
                        if tx.send(Ok(Bytes::from(transformed))).await.is_err() {
                            return;
                        }
                    }
                    let Some(tok) = state.pending_token.take() else {
                        if hops > 1 {
                            tracing::info!(hops, "LONG_DECODE streamed Gemini continuation hops");
                        }
                        return;
                    };
                    if hops >= MAX_CONTINUATION_HOPS {
                        let _ = tx
                            .send(Ok(Bytes::from(state.truncated_finish_event())))
                            .await;
                        return;
                    }
                    match next_hop(tok).await {
                        Some(next_resp) if next_resp.status().is_success() => {
                            state.advance_hop();
                            current_stream = next_resp.bytes_stream();
                            hops += 1;
                        }
                        _ => {
                            let _ = tx
                                .send(Ok(Bytes::from(state.truncated_finish_event())))
                                .await;
                            return;
                        }
                    }
                }
            }
        }
    });

    build_synthetic_response(
        status,
        &headers,
        reqwest::Body::wrap_stream(ReceiverStream::new(rx)),
    )
}

/// Inputs required for issuing Gemini 4 `CONTINUATION` follow-up hops.
pub struct GeminiLongDecodeContext {
    pub provider: String,
    pub model: String,
    pub stream: bool,
    pub base_body: Value,
    pub clients: HttpClients,
    pub cfg: Arc<RuntimeConfig>,
    pub credentials: Credentials,
    pub provider_overrides: Option<Map<String, Value>>,
}

/// Wire-up entry point called from `src/handlers/chat_core.rs`: if this Gemini/Antigravity/
/// Google-AI-Plan response is eligible for Gemini 4 multi-hop `CONTINUATION`, wrap it so up to
/// 20 continuation hops are transparently fetched, merged/streamed, and usage-summed.
pub async fn maybe_run_gemini_long_decode(
    mut exec_resp: ExecuteResponse,
    ctx: GeminiLongDecodeContext,
) -> ExecuteResponse {
    let GeminiLongDecodeContext {
        provider,
        model,
        stream,
        base_body,
        clients,
        cfg,
        credentials,
        provider_overrides,
    } = ctx;
    if !exec_resp.response.status().is_success() {
        return exec_resp;
    }
    let is_gemini_family = matches!(
        provider.as_str(),
        "gemini" | "antigravity" | "gemini-cli" | "google-ai-plan"
    ) || registry::transport(&provider).is_some_and(|t| {
        matches!(
            t.wire_format(),
            Format::Gemini | Format::Antigravity | Format::GeminiCli
        )
    });
    if !is_gemini_family {
        return exec_resp;
    }

    let gen_cfg = exec_resp
        .transformed_body
        .pointer("/request/generationConfig")
        .or_else(|| exec_resp.transformed_body.get("generationConfig"))
        .or_else(|| exec_resp.transformed_body.get("generation_config"))
        .or_else(|| base_body.pointer("/request/generationConfig"))
        .or_else(|| base_body.get("generationConfig"))
        .or_else(|| base_body.get("generation_config"));
    let effective_model = exec_resp
        .transformed_body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(&model);
    if !wants_gemini_long_decode(&provider, effective_model, gen_cfg)
        && !wants_gemini_long_decode(&provider, &model, gen_cfg)
    {
        return exec_resp;
    }

    let is_sse = stream
        || exec_resp
            .response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    let prov_owned = provider;
    let model_owned = model;
    let next_hop = move |continuation_token: String| {
        let p = prov_owned.clone();
        let m = model_owned.clone();
        let b = build_gemini_continuation_body(&p, &base_body, &continuation_token);
        let c = clients.clone();
        let rc = Arc::clone(&cfg);
        let cr = credentials.clone();
        let ov = provider_overrides.clone();
        async move {
            let ex = DefaultExecutor::new(&p);
            match ex
                .execute(
                    &c,
                    &rc,
                    ExecuteRequest {
                        model: &m,
                        body: b,
                        stream,
                        credentials: &cr,
                        provider_overrides: ov.as_ref(),
                    },
                )
                .await
            {
                Ok(r) => Some(r.response),
                Err(e) => {
                    tracing::warn!(error = %e, "LONG_DECODE continuation hop execute error");
                    None
                }
            }
        }
    };

    exec_resp.response = if is_sse {
        continue_gemini_stream(exec_resp.response, next_hop)
    } else {
        continue_gemini_json(exec_resp.response, next_hop).await
    };
    exec_resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::{DeflateEncoder, ZlibEncoder};
    use ring::signature::{KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

    #[test]
    fn handles_expected_providers() {
        assert!(handles_provider("cursor"));
        assert!(handles_provider("windsurf"));
        assert!(handles_provider("trae"));
        assert!(!handles_provider("openai"));
        assert!(!handles_provider("claude"));
    }

    #[test]
    fn cursor_protobuf_roundtrip_and_connectrpc_gzip_zlib_deflate_decoding() {
        // Varint + zigzag round-trip
        for v in [0i64, 1, -1, 42, -123456, i64::MAX / 2, i64::MIN / 2] {
            let zz = encode_zigzag_i64(v);
            let enc = encode_varint(zz);
            let (dec_zz, consumed) = decode_varint(&enc, 0).unwrap();
            assert_eq!(consumed, enc.len());
            assert_eq!(decode_zigzag_i64(dec_zz), v);
        }

        // BidiRequestId round-trip
        let bidi = encode_bidi_request_id("bidi-req-42");
        assert_eq!(
            decode_bidi_request_id(&bidi).as_deref(),
            Some("bidi-req-42")
        );

        // Chat request + AgentRunRequest encoding round-trip
        let msgs = vec![
            json!({ "role": "system", "content": "Be concise." }),
            json!({ "role": "user", "content": "Hello Cursor" }),
        ];
        let tools = vec![json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } } }
            }
        })];
        let framed =
            generate_cursor_chat_body(&msgs, "claude-4.5-sonnet", &tools, Some("high"), false);
        let parsed = parse_connect_rpc_frame(&framed).unwrap();
        assert_eq!(parsed.flags, COMPRESS_FLAG_NONE);
        let outer = decode_message(&parsed.payload);
        assert!(outer.contains_key(&1));

        let agent_frame = build_agent_run_frame(&msgs, "claude-4.5-sonnet", &tools, Some("high"));
        let parsed_agent = parse_connect_rpc_frame(&agent_frame).unwrap();
        let agent_outer = decode_message(&parsed_agent.payload);
        assert!(agent_outer.contains_key(&1));

        // Build a synthetic StreamUnifiedChatResponseWithTools payload (text + thinking)
        let think_msg = encode_field_str(1, "deep thought");
        let mut resp_msg = encode_field_str(1, "hello from cursor");
        resp_msg.extend_from_slice(&encode_field_bytes(25, &think_msg));
        let top_payload = encode_field_bytes(2, &resp_msg);

        // 1) Gzip ConnectRPC frame (0x1f 0x8b)
        let gz_frame = wrap_connect_rpc_frame(&top_payload, true);
        assert_eq!(gz_frame[0], COMPRESS_FLAG_GZIP);
        assert_eq!(&gz_frame[5..7], &[0x1f, 0x8b]);
        let gz_parsed = parse_connect_rpc_frame(&gz_frame).unwrap();
        let gz_decoded = extract_cursor_response(&gz_parsed.payload);
        assert_eq!(gz_decoded.text.as_deref(), Some("hello from cursor"));
        assert_eq!(gz_decoded.thinking.as_deref(), Some("deep thought"));

        // 2) Zlib ConnectRPC frame (0x78)
        let mut zenc = ZlibEncoder::new(Vec::new(), Compression::default());
        zenc.write_all(&top_payload).unwrap();
        let zbytes = zenc.finish().unwrap();
        assert_eq!(zbytes[0], 0x78);
        let mut zframe = vec![COMPRESS_FLAG_GZIP_TRAILER];
        zframe.extend_from_slice(&(zbytes.len() as u32).to_be_bytes());
        zframe.extend_from_slice(&zbytes);
        let zparsed = parse_connect_rpc_frame(&zframe).unwrap();
        assert_eq!(
            extract_cursor_response(&zparsed.payload).text.as_deref(),
            Some("hello from cursor")
        );

        // 3) Raw deflate ConnectRPC frame
        let mut denc = DeflateEncoder::new(Vec::new(), Compression::default());
        denc.write_all(&top_payload).unwrap();
        let dbytes = denc.finish().unwrap();
        let mut dframe = vec![COMPRESS_FLAG_TRAILER];
        dframe.extend_from_slice(&(dbytes.len() as u32).to_be_bytes());
        dframe.extend_from_slice(&dbytes);
        let dparsed = parse_connect_rpc_frame(&dframe).unwrap();
        assert_eq!(
            extract_cursor_response(&dparsed.payload).text.as_deref(),
            Some("hello from cursor")
        );

        // 4) ConnectRPC trailer error
        let trailer_err = cursor_connect_trailer_error(
            br#"{"error":{"code":"unauthenticated","details":[{"debug":{"error":"ERROR_NOT_LOGGED_IN","details":{"title":"Please log in"}}}]}}"#,
        )
        .unwrap();
        assert!(trailer_err.auth);
        assert!(trailer_err.message.contains("ERROR_NOT_LOGGED_IN"));
    }

    #[test]
    fn cursor_dpop_es256_proof_signs_and_verifies_with_ring() {
        // Generate an ephemeral P-256 keypair with ring, export (x, y, d) as JWK,
        // sign a DPoP proof, and verify the raw R||S signature with ring!
        let rng = SystemRandom::new();
        let pkcs8_doc =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let kp =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8_doc.as_ref(), &rng)
                .unwrap();
        let pub_bytes = kp.public_key().as_ref();
        assert_eq!(pub_bytes.len(), 65);
        assert_eq!(pub_bytes[0], 0x04);
        // Extract the 32-byte private scalar `d` from ring's generated PKCS#8 DER
        // (`04 20 <32-byte d>` inside ECPrivateKey).
        let der = pkcs8_doc.as_ref();
        let d_pos = der
            .windows(2)
            .position(|w| w == [0x04, 0x20])
            .expect("octet string header for 32-byte scalar");
        let d_bytes = &der[d_pos + 2..d_pos + 34];

        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": b64.encode(&pub_bytes[1..33]),
            "y": b64.encode(&pub_bytes[33..65]),
            "d": b64.encode(d_bytes),
        });
        let proof = sign_cursor_dpop_proof_es256(
            &jwk,
            "https://api2.cursor.sh/oauth/token?foo=bar",
            "jti-123",
            1_700_000_000,
            None,
        )
        .unwrap();
        let parts: Vec<&str> = proof.split('.').collect();
        assert_eq!(parts.len(), 3);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        let sig_bytes = b64.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64);

        let verifier = UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, pub_bytes);
        verifier
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("DPoP ES256 signature must verify");

        let claims: Value = serde_json::from_slice(&b64.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims["htm"], json!("POST"));
        assert_eq!(claims["htu"], json!("https://api2.cursor.sh/oauth/token"));
        assert_eq!(claims["jti"], json!("jti-123"));
    }

    #[test]
    fn windsurf_model_alias_map_and_grpc_web_frame_codec() {
        assert!(WINDSURF_MODEL_ALIAS_MAP.len() >= 70);
        assert_eq!(resolve_windsurf_model_id("swe-1.6-fast"), "swe-1-6-fast");
        assert_eq!(
            resolve_windsurf_model_id("claude-opus-4.5-thinking"),
            "MODEL_CLAUDE_4_5_OPUS_THINKING"
        );
        assert_eq!(
            resolve_windsurf_model_id("gpt-5.5-xhigh-fast"),
            "gpt-5-5-xhigh-priority"
        );
        assert_eq!(
            resolve_windsurf_model_id("gemini-2.5-pro"),
            "MODEL_GOOGLE_GEMINI_2_5_PRO"
        );
        assert_eq!(resolve_windsurf_model_id("custom-model"), "custom-model");

        // Request encoder + gRPC-web frame
        let req = build_windsurf_get_chat_message_request(
            "sk-ws-test",
            "swe-1-6",
            &[WindsurfMessage {
                role: "user".into(),
                content: "ping".into(),
                tool_call_id: None,
            }],
        );
        let framed = grpc_web_frame(&req);
        assert_eq!(framed[0], 0x00);
        let len = u32::from_be_bytes([framed[1], framed[2], framed[3], framed[4]]) as usize;
        assert_eq!(len, req.len());

        // Response decoders: ContentChunk, DoneChunk, ErrorChunk, Trailer
        let content_chunk = encode_field_bytes(1, &encode_field_str(1, "hello windsurf"));
        assert_eq!(
            decode_windsurf_completion_chunk(&content_chunk),
            WindsurfChunk::Content("hello windsurf".into())
        );

        let mut usage = encode_field_varint(1, 120);
        usage.extend_from_slice(&encode_field_varint(2, 45));
        let done_chunk = encode_field_bytes(3, &encode_field_bytes(1, &usage));
        assert_eq!(
            decode_windsurf_completion_chunk(&done_chunk),
            WindsurfChunk::Done {
                prompt_tokens: 120,
                completion_tokens: 45
            }
        );

        let err_chunk = encode_field_bytes(4, &encode_field_str(1, "quota exceeded"));
        assert_eq!(
            decode_windsurf_completion_chunk(&err_chunk),
            WindsurfChunk::Error("quota exceeded".into())
        );

        assert_eq!(parse_grpc_web_trailer(b"grpc-status: 0\r\n"), None);
        assert_eq!(
            parse_grpc_web_trailer(b"grpc-status: 16\r\ngrpc-message: auth%20failed\r\n"),
            Some("auth failed".into())
        );
    }

    #[test]
    fn trae_solo_event_to_openai_sse_translation() {
        assert_eq!(resolve_trae_mode("work"), ("work", "auto", String::new()));
        assert_eq!(resolve_trae_mode("auto"), ("code", "auto", String::new()));
        assert_eq!(
            resolve_trae_mode("minimax-m3"),
            ("code", "manual", "minimax-m3".to_string())
        );

        let solo_sse = concat!(
            "event: plan_item\n",
            "data: {\"id\":\"p1\",\"thought\":\"Hello \"}\n\n",
            "event: plan_item\n",
            "data: {\"id\":\"p1\",\"thought\":\"Hello world\"}\n\n",
            "event: plan_item\n",
            "data: {\"id\":\"p2\",\"thought\":\"!\"}\n\n",
            "event: token_usage\n",
            "data: {\"prompt_tokens\":10,\"completion_tokens\":3,\"total_tokens\":13}\n\n",
            "event: done\n",
            "data: {}\n\n"
        );
        let chunks = translate_trae_sse_to_openai_chunks(solo_sse, "chatcmpl-t1", 1000, "auto");
        let joined = chunks.concat();
        assert!(joined.contains("\"role\":\"assistant\""));
        assert!(joined.contains("\"content\":\"Hello \""));
        assert!(joined.contains("\"content\":\"world\""));
        assert!(joined.contains("\"content\":\"!\""));
        assert!(joined.contains("\"finish_reason\":\"stop\""));
        assert!(joined.contains("\"total_tokens\":13"));
        assert!(joined.ends_with("data: [DONE]\n\n"));
    }

    #[tokio::test]
    async fn gemini_long_decode_continuation_detection_and_multihop_usage_summation() {
        assert!(supports_gemini_long_decode(
            "antigravity",
            "gemini-4-hydrogen-high"
        ));
        assert!(wants_gemini_long_decode(
            "antigravity",
            "gemini-4-hydrogen-high",
            Some(&json!({ "maxOutputTokens": 200_000 }))
        ));
        assert!(!wants_gemini_long_decode(
            "antigravity",
            "gemini-4-hydrogen-high",
            Some(&json!({ "maxOutputTokens": 32_000 }))
        ));

        // 1) Non-streaming 3-hop CONTINUATION merge & usage summation
        let hop1 = build_synthetic_json_response(
            200,
            &json!({
                "response": {
                    "candidates": [{
                        "content": { "role": "model", "parts": [{ "text": "Part1-" }] },
                        "finishReason": "CONTINUATION",
                        "continuationToken": "tok-2"
                    }],
                    "usageMetadata": {
                        "promptTokenCount": 100,
                        "candidatesTokenCount": 60000,
                        "totalTokenCount": 60100
                    }
                }
            }),
        );
        let hop2 = json!({
            "response": {
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "Part2-" }] },
                    "finishReason": "CONTINUATION",
                    "continuationToken": "tok-3"
                }],
                "usageMetadata": {
                    "promptTokenCount": 100,
                    "candidatesTokenCount": 60000,
                    "totalTokenCount": 60100
                }
            }
        });
        let hop3 = json!({
            "response": {
                "candidates": [{
                    "content": { "role": "model", "parts": [{ "text": "Part3" }] },
                    "finishReason": "STOP"
                }],
                "usageMetadata": {
                    "promptTokenCount": 100,
                    "candidatesTokenCount": 5000,
                    "totalTokenCount": 5100
                }
            }
        });

        let combined = continue_gemini_json(hop1, move |tok| {
            let h2 = hop2.clone();
            let h3 = hop3.clone();
            async move {
                match tok.as_str() {
                    "tok-2" => Some(build_synthetic_json_response(200, &h2)),
                    "tok-3" => Some(build_synthetic_json_response(200, &h3)),
                    _ => None,
                }
            }
        })
        .await;
        let body: Value = combined.json().await.unwrap();
        let parts = body["response"]["candidates"][0]["content"]["parts"]
            .as_array()
            .unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], json!("Part1-"));
        assert_eq!(parts[1]["text"], json!("Part2-"));
        assert_eq!(parts[2]["text"], json!("Part3"));
        assert_eq!(
            body["response"]["candidates"][0]["finishReason"],
            json!("STOP")
        );
        assert_eq!(
            body["response"]["usageMetadata"]["candidatesTokenCount"],
            json!(125_000)
        );
        assert_eq!(
            body["response"]["usageMetadata"]["totalTokenCount"],
            json!(125_300)
        );

        // 2) Streaming SSE line transform hides intermediate CONTINUATION and offsets hop 2 usage
        let mut sse_state = GeminiLongDecodeSseState::default();
        let line1 = sse_state.transform_line(
            r#"data: {"candidates":[{"content":{"parts":[{"text":"A"}]},"finishReason":"CONTINUATION","continuationToken":"t2"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":50,"totalTokenCount":60}}"#,
        );
        assert_eq!(sse_state.pending_token.as_deref(), Some("t2"));
        assert!(!line1.contains("CONTINUATION"));
        assert!(!line1.contains("continuationToken"));
        sse_state.pending_token = None;
        sse_state.advance_hop();
        let line2 = sse_state.transform_line(
            r#"data: {"candidates":[{"content":{"parts":[{"text":"B"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":25,"totalTokenCount":35}}"#,
        );
        assert!(line2.contains("\"finishReason\":\"STOP\""));
        assert!(line2.contains("\"candidatesTokenCount\":75"));
        assert!(line2.contains("\"totalTokenCount\":95"));
    }
}

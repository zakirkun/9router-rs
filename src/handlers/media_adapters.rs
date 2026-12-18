//! Multi-provider media adapters for Image Generation, TTS + Voices, STT,
//! Web Search (15+ dedicated providers + 8 chatSearch providers), and Web Fetch
//! (6 providers + SSRF HTTP fallback)
//! (reference: `open-sse/handlers/{imageGenerationCore,ttsCore,sttCore}.js`,
//! `open-sse/handlers/{imageProviders,ttsProviders,search,fetch}/*`,
//! `src/app/api/media-providers/tts/*`, `src/app/api/v1/audio/voices/route.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::db::usage::UsageEntry;
use crate::db::Settings;
use crate::error::{error_response, json_response, unavailable_response};
use crate::executor::web_http::{
    execute_chatgpt_web_image, execute_uc_web_media_with_opts,
    execute_veoaifree_web_media_with_size, UcMediaOpts,
};
use crate::executor::{
    check_and_refresh_token, persist_refreshed_credentials_to_db, refresh_with_retry,
    DefaultExecutor, ExecuteRequest, ExecutorError, RefreshedCredentials,
};
use crate::registry;
use crate::routing::combo::{handle_combo_chat, normalize_sticky_limit};
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::{get_combo_models, get_model_info};
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use rand::Rng;
use rustls::pki_types::ServerName;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

const IMAGE_POLL_INTERVAL_MS: u64 = 1_500;
const IMAGE_POLL_TIMEOUT_MS: u64 = 120_000;
const MAX_REMOTE_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const MAX_WS_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

// ─────────────────────────────────────────────────────────────────────────────
// Audio helpers (PCM → WAV 44-byte RIFF header for Gemini & OpenRouter TTS)
// ─────────────────────────────────────────────────────────────────────────────

/// Wrap raw 16-bit signed little-endian PCM bytes into a standard RIFF WAV container.
pub fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let data_len = pcm.len() as u32;
    let chunk_size = 36u32.saturating_add(data_len);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&chunk_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust RFC 6455 TLS WebSocket Client (shared by Edge TTS & Gemini Live STT)
// ─────────────────────────────────────────────────────────────────────────────

/// One decoded RFC 6455 WebSocket message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Close(Option<u16>, String),
}

/// Compute RFC 6455 `Sec-WebSocket-Accept` from `Sec-WebSocket-Key`.
pub fn ws_accept_key(client_key: &str) -> String {
    let mut combined = String::with_capacity(client_key.len() + WS_GUID.len());
    combined.push_str(client_key);
    combined.push_str(WS_GUID);
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, combined.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest.as_ref())
}

/// XOR-mask or unmask a WebSocket payload in place using a 4-byte RFC 6455 masking key.
pub fn apply_ws_mask(payload: &mut [u8], mask: [u8; 4]) {
    for (idx, byte) in payload.iter_mut().enumerate() {
        if let Some(&m) = mask.get(idx & 3) {
            *byte ^= m;
        }
    }
}

/// Encode a single masked client-to-server RFC 6455 WebSocket frame (`FIN=1, MASK=1`).
pub fn encode_ws_frame(opcode: u8, payload: &[u8], mask: [u8; 4]) -> Vec<u8> {
    let len = payload.len();
    let mut out = Vec::with_capacity(len + 14);
    out.push(0x80 | (opcode & 0x0f));
    if len < 126 {
        out.push(0x80 | (len as u8));
    } else if len <= u16::MAX as usize {
        out.push(0x80 | 126);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.push(0x80 | 127);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    out.extend_from_slice(&mask);
    let start = out.len();
    out.extend_from_slice(payload);
    if let Some(slice) = out.get_mut(start..) {
        apply_ws_mask(slice, mask);
    }
    out
}

/// Pure-Rust TLS WebSocket client (`wss://` via `tokio-rustls` + `webpki-roots`).
pub(crate) struct WsTlsClient {
    stream: BufReader<TlsStream<TcpStream>>,
}

impl WsTlsClient {
    pub(crate) async fn connect(
        raw_url: &str,
        extra_headers: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Self, String> {
        let parsed = url::Url::parse(raw_url).map_err(|e| format!("Invalid WebSocket URL: {e}"))?;
        if parsed.scheme() != "wss" {
            return Err("Only wss:// WebSocket URLs are supported".to_string());
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| "WebSocket URL missing host".to_string())?
            .to_string();
        let port = parsed.port().unwrap_or(443);
        let path_and_query = match parsed.query() {
            Some(q) if !q.is_empty() => format!("{}?{q}", parsed.path()),
            _ => parsed.path().to_string(),
        };
        let host_header = if port == 443 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };

        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        #[allow(deprecated)]
        // Cargo.toml enables only rustls `ring`; rustls 0.23.48+ deprecates ring::default_provider()
        let crypto_provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(crypto_provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS config error: {e}"))?
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(host.clone())
            .map_err(|_| format!("Invalid TLS SNI hostname: {host}"))?;

        let tcp = tokio::time::timeout(timeout, TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| "WebSocket TCP connect timed out".to_string())?
            .map_err(|e| format!("WebSocket TCP connect failed: {e}"))?;
        let tls = tokio::time::timeout(timeout, connector.connect(server_name, tcp))
            .await
            .map_err(|_| "WebSocket TLS handshake timed out".to_string())?
            .map_err(|e| format!("WebSocket TLS handshake failed: {e}"))?;

        let mut key_raw = [0u8; 16];
        rand::rng().fill(&mut key_raw);
        let ws_key = base64::engine::general_purpose::STANDARD.encode(key_raw);
        let expected_accept = ws_accept_key(&ws_key);

        let mut req = format!(
            "GET {path_and_query} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: {ws_key}\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        for (k, v) in extra_headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");

        let mut stream = BufReader::new(tls);
        tokio::time::timeout(timeout, stream.get_mut().write_all(req.as_bytes()))
            .await
            .map_err(|_| "WebSocket upgrade write timed out".to_string())?
            .map_err(|e| format!("WebSocket upgrade write failed: {e}"))?;
        tokio::time::timeout(timeout, stream.get_mut().flush())
            .await
            .map_err(|_| "WebSocket upgrade flush timed out".to_string())?
            .map_err(|e| format!("WebSocket upgrade flush failed: {e}"))?;

        // Read HTTP/1.1 101 Switching Protocols status line + headers.
        let mut status_line = String::new();
        tokio::time::timeout(timeout, stream.read_line(&mut status_line))
            .await
            .map_err(|_| "WebSocket upgrade response timed out".to_string())?
            .map_err(|e| format!("WebSocket upgrade read failed: {e}"))?;
        let status_code = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        if status_code != 101 {
            return Err(format!(
                "WebSocket upgrade rejected (HTTP {status_code}): {}",
                status_line.trim()
            ));
        }

        let mut got_accept = None;
        for _ in 0..128 {
            let mut line = String::new();
            let n = tokio::time::timeout(timeout, stream.read_line(&mut line))
                .await
                .map_err(|_| "WebSocket header read timed out".to_string())?
                .map_err(|e| format!("WebSocket header read failed: {e}"))?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, val)) = line.split_once(':') {
                if name.trim().eq_ignore_ascii_case("sec-websocket-accept") {
                    got_accept = Some(val.trim().to_string());
                }
            }
        }
        if got_accept.as_deref() != Some(expected_accept.as_str()) {
            return Err("WebSocket Sec-WebSocket-Accept mismatch".to_string());
        }

        Ok(Self { stream })
    }

    pub(crate) async fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.send_raw(0x1, text.as_bytes()).await
    }

    pub(crate) async fn send_close(&mut self, code: u16) -> Result<(), String> {
        let payload = code.to_be_bytes();
        self.send_raw(0x8, &payload).await
    }

    async fn send_raw(&mut self, opcode: u8, payload: &[u8]) -> Result<(), String> {
        let mut mask = [0u8; 4];
        rand::rng().fill(&mut mask);
        let frame = encode_ws_frame(opcode, payload, mask);
        self.stream
            .get_mut()
            .write_all(&frame)
            .await
            .map_err(|e| format!("WebSocket write error: {e}"))?;
        self.stream
            .get_mut()
            .flush()
            .await
            .map_err(|e| format!("WebSocket flush error: {e}"))
    }

    pub(crate) async fn recv_message(&mut self) -> Result<WsMessage, String> {
        let mut frag_opcode: Option<u8> = None;
        let mut frag_buf: Vec<u8> = Vec::new();

        loop {
            let (fin, opcode, payload) = read_single_ws_frame(&mut self.stream).await?;
            match opcode {
                0x8 => {
                    let code = if payload.len() >= 2 {
                        Some(u16::from_be_bytes([
                            *payload.first().unwrap_or(&0),
                            *payload.get(1).unwrap_or(&0),
                        ]))
                    } else {
                        None
                    };
                    let reason = payload
                        .get(2..)
                        .map(|s| String::from_utf8_lossy(s).into_owned())
                        .unwrap_or_default();
                    return Ok(WsMessage::Close(code, reason));
                }
                0x9 => {
                    // Ping → respond with Pong echoing payload
                    let _ = self.send_raw(0xA, &payload).await;
                }
                0xA => {
                    // Unsolicited Pong — ignore
                }
                0x1 | 0x2 => {
                    if fin && frag_opcode.is_none() {
                        return if opcode == 0x1 {
                            Ok(WsMessage::Text(
                                String::from_utf8_lossy(&payload).into_owned(),
                            ))
                        } else {
                            Ok(WsMessage::Binary(payload))
                        };
                    }
                    frag_opcode = Some(opcode);
                    frag_buf.clear();
                    frag_buf.extend_from_slice(&payload);
                }
                0x0 => {
                    if frag_buf.len().saturating_add(payload.len()) > MAX_WS_PAYLOAD_BYTES {
                        return Err("WebSocket fragmented message exceeded size limit".to_string());
                    }
                    frag_buf.extend_from_slice(&payload);
                    if fin {
                        let op = frag_opcode.take().unwrap_or(0x2);
                        let completed = std::mem::take(&mut frag_buf);
                        return if op == 0x1 {
                            Ok(WsMessage::Text(
                                String::from_utf8_lossy(&completed).into_owned(),
                            ))
                        } else {
                            Ok(WsMessage::Binary(completed))
                        };
                    }
                }
                other => {
                    return Err(format!("Unsupported WebSocket opcode: 0x{other:x}"));
                }
            }
        }
    }
}

async fn read_single_ws_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<(bool, u8, Vec<u8>), String> {
    let mut head = [0u8; 2];
    reader
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("WebSocket EOF/read error: {e}"))?;
    let fin = (head[0] & 0x80) != 0;
    let opcode = head[0] & 0x0f;
    let masked = (head[1] & 0x80) != 0;
    let len_code = head[1] & 0x7f;

    let payload_len: usize = match len_code {
        0..=125 => usize::from(len_code),
        126 => {
            let mut ext = [0u8; 2];
            reader
                .read_exact(&mut ext)
                .await
                .map_err(|e| format!("WebSocket length read error: {e}"))?;
            usize::from(u16::from_be_bytes(ext))
        }
        _ => {
            let mut ext = [0u8; 8];
            reader
                .read_exact(&mut ext)
                .await
                .map_err(|e| format!("WebSocket length64 read error: {e}"))?;
            let n = u64::from_be_bytes(ext);
            usize::try_from(n).map_err(|_| "WebSocket frame too large".to_string())?
        }
    };
    if payload_len > MAX_WS_PAYLOAD_BYTES {
        return Err(format!(
            "WebSocket frame payload too large ({payload_len} bytes)"
        ));
    }

    let mask = if masked {
        let mut m = [0u8; 4];
        reader
            .read_exact(&mut m)
            .await
            .map_err(|e| format!("WebSocket mask read error: {e}"))?;
        Some(m)
    } else {
        None
    };

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|e| format!("WebSocket payload read error: {e}"))?;
    }
    if let Some(m) = mask {
        apply_ws_mask(&mut payload, m);
    }
    Ok((fin, opcode, payload))
}

// ─────────────────────────────────────────────────────────────────────────────
// AWS SigV4 Signer (for AWS Polly TTS)
// ─────────────────────────────────────────────────────────────────────────────

type HmacSha256 = Hmac<Sha256>;

fn hmac_sha256_bytes(key: &[u8], msg: &[u8]) -> Result<Vec<u8>, String> {
    let mut mac =
        HmacSha256::new_from_slice(key).map_err(|_| "Invalid HMAC key length".to_string())?;
    mac.update(msg);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Compute AWS Signature Version 4 headers for an HTTP request (used by AWS Polly).
#[allow(clippy::too_many_arguments)] // AWS SigV4 signing requires explicit request + credential components
pub fn sign_aws_sigv4(
    method: &str,
    host: &str,
    canonical_uri: &str,
    canonical_query: &str,
    content_type: &str,
    payload: &[u8],
    region: &str,
    service: &str,
    access_key_id: &str,
    secret_access_key: &str,
    session_token: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<Vec<(String, String)>, String> {
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let payload_hash = hex::encode(Sha256::digest(payload));

    let mut header_pairs: Vec<(&str, String)> = vec![
        ("content-type", content_type.trim().to_string()),
        ("host", host.to_ascii_lowercase()),
        ("x-amz-content-sha256", payload_hash.clone()),
        ("x-amz-date", amz_date.clone()),
    ];
    if let Some(st) = session_token.filter(|s| !s.is_empty()) {
        header_pairs.push(("x-amz-security-token", st.trim().to_string()));
    }
    header_pairs.sort_by(|a, b| a.0.cmp(b.0));

    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(header_pairs.len());
    for (k, v) in &header_pairs {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_names.push(*k);
    }
    let signed_headers = signed_names.join(";");
    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
    );
    let canonical_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let credential_scope = format!("{date_stamp}/{region}/{service}/aws4_request");
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_hash}");

    let k_date = hmac_sha256_bytes(
        format!("AWS4{secret_access_key}").as_bytes(),
        date_stamp.as_bytes(),
    )?;
    let k_region = hmac_sha256_bytes(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256_bytes(&k_region, service.as_bytes())?;
    let k_signing = hmac_sha256_bytes(&k_service, b"aws4_request")?;
    let signature = hex::encode(hmac_sha256_bytes(&k_signing, string_to_sign.as_bytes())?);

    let auth_header = format!(
        "AWS4-HMAC-SHA256 Credential={access_key_id}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}"
    );
    let mut out = vec![
        ("Content-Type".to_string(), content_type.to_string()),
        ("Host".to_string(), host.to_string()),
        ("X-Amz-Date".to_string(), amz_date),
        ("X-Amz-Content-Sha256".to_string(), payload_hash),
        ("Authorization".to_string(), auth_header),
    ];
    if let Some(st) = session_token.filter(|s| !s.is_empty()) {
        out.push(("X-Amz-Security-Token".to_string(), st.to_string()));
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Shared Orchestration Helpers (combos, usage tracking, multipart, URL → b64)
// ─────────────────────────────────────────────────────────────────────────────

pub(crate) fn resolve_combo_strategy(settings: &Settings, combo_name: &str) -> (String, usize) {
    let strategy = settings
        .0
        .get("comboStrategies")
        .and_then(|cs| cs.get(combo_name))
        .and_then(|c| c.get("fallbackStrategy"))
        .and_then(Value::as_str)
        .or_else(|| settings.0.get("comboStrategy").and_then(Value::as_str))
        .unwrap_or("fallback")
        .to_string();
    let sticky_limit = normalize_sticky_limit(settings.0.get("comboStickyRoundRobinLimit"));
    (strategy, sticky_limit)
}

#[allow(clippy::too_many_arguments)] // Mirrors UsageEntry fields recorded across media endpoints
pub(crate) async fn record_media_usage(
    state: &AppState,
    provider: &str,
    model: &str,
    connection_id: Option<&str>,
    api_key: Option<&str>,
    endpoint: &str,
    tokens: Map<String, Value>,
    cost: f64,
) {
    let entry = UsageEntry {
        timestamp: None,
        provider: Some(provider.to_string()),
        model: Some(model.to_string()),
        connection_id: connection_id
            .filter(|s| !s.is_empty() && *s != "noauth")
            .map(str::to_string),
        api_key: api_key.filter(|s| !s.is_empty()).map(str::to_string),
        endpoint: Some(endpoint.to_string()),
        tokens,
        cost: if cost.is_finite() && cost >= 0.0 {
            cost
        } else {
            0.0
        },
        status: Some("success".to_string()),
    };
    let _ = state.db.save_request_usage(entry).await;
}

/// Map OpenAI image size (`WxH`) to aspect ratio string (`imageProviders/_base.js:sizeToAspectRatio`).
pub fn size_to_aspect_ratio(size: Option<&str>) -> &'static str {
    match size.unwrap_or("") {
        "1024x1792" => "9:16",
        "1792x1024" => "16:9",
        "1024x1536" => "2:3",
        "1536x1024" => "3:2",
        _ => "1:1",
    }
}

/// Download a remote public HTTP(S) image URL into raw base64 (SSRF-validated, bounded 25 MiB).
pub(crate) async fn url_to_base64(state: &AppState, raw_url: &str) -> Result<String, String> {
    let validated = crate::handlers::media::validate_public_http_url(raw_url).await?;
    let client = state
        .http
        .no_redirect_client_for(validated.as_str(), None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client.get(validated.as_str()).send(),
    )
    .await
    .map_err(|_| "Timed out fetching remote image URL".to_string())?
    .map_err(|e| format!("Failed to fetch remote image URL: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Failed to fetch image: HTTP {}",
            resp.status().as_u16()
        ));
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Image download error: {e}"))?;
        if buf.len().saturating_add(bytes.len()) > MAX_REMOTE_IMAGE_BYTES {
            return Err("Remote image exceeds 25 MiB limit".to_string());
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(&buf))
}

pub(crate) fn provider_media_config(provider: &str, key: &str) -> Option<Value> {
    let entry = registry::entry(provider)?;
    entry
        .extra
        .get("media")
        .and_then(|m| m.get(key))
        .or_else(|| entry.extra.get(key))
        .cloned()
}

fn parse_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
        if k == key {
            return Some(v.into_owned());
        }
    }
    None
}

pub(crate) fn build_simple_multipart_form(
    fields: &[(String, String)],
    files: &[(&str, &str, &str, &[u8])],
) -> (String, Vec<u8>) {
    let boundary = format!("----9rMedia{}", uuid::Uuid::new_v4().simple());
    let mut out = Vec::new();
    for (name, value) in fields {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    }
    for &(name, filename, mime, bytes) in files {
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{name}\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), out)
}

/// Parse `"modelId/voiceId"` against a list of known model ids (longest prefix wins)
/// (`open-sse/handlers/ttsProviders/_base.js:parseModelVoice`).
pub fn parse_model_voice(
    model: &str,
    default_model: &str,
    default_voice: &str,
    known_models: &[String],
) -> (String, String) {
    if model.is_empty() {
        return (default_model.to_string(), default_voice.to_string());
    }
    let mut sorted: Vec<&str> = known_models
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    sorted.sort_by_key(|b| std::cmp::Reverse(b.len()));
    for id in sorted {
        if model == id {
            return (id.to_string(), default_voice.to_string());
        }
        if let Some(rest) = model.strip_prefix(id).and_then(|r| r.strip_prefix('/')) {
            return (id.to_string(), rest.to_string());
        }
    }
    if let Some((left, right)) = model.rsplit_once('/') {
        if !left.is_empty() {
            return (left.to_string(), right.to_string());
        }
    }
    let m = if default_model.is_empty() {
        model
    } else {
        default_model
    };
    let v = if default_voice.is_empty() {
        model
    } else {
        default_voice
    };
    (m.to_string(), v.to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// Multi-Provider Image Generation (`POST /v1/images/generations` & `/edits`)
// ─────────────────────────────────────────────────────────────────────────────

type BuiltMediaRequest = (String, Vec<(String, String)>, Value);

const NO_AUTH_IMAGE_PROVIDERS: &[&str] = &["sdwebui", "sd-webui", "comfyui", "veoaifree-web"];

const CLOUDFLARE_MULTIPART_IMAGE_MODELS: &[&str] = &[
    "@cf/black-forest-labs/flux-2-dev",
    "@cf/black-forest-labs/flux-2-klein-4b",
    "@cf/black-forest-labs/flux-2-klein-9b",
];

const CODEX_TOOL_IMAGE_MODELS: &[&str] = &[
    "gpt-image-1.5",
    "gpt-image-2",
    "gpt-image-2.5",
    "gpt-image-2.5-flare",
    "gpt-image-2.5-sunburst",
    "gpt-image-2.6-flare",
    "gpt-image-2.6-sunburst",
];

const CODEX_IMAGES_MAIN_MODEL: &str = "gpt-6-sol";
const CODEX_IMAGES_FALLBACK_MAIN_MODEL: &str = "gpt-5.6-terra";

fn resolve_inline_image_part(input: &Value) -> Option<(String, String)> {
    let raw = input
        .as_str()
        .or_else(|| input.pointer("/image_url/url").and_then(Value::as_str))
        .or_else(|| input.get("url").and_then(Value::as_str))
        .or_else(|| input.get("data").and_then(Value::as_str))
        .or_else(|| input.get("b64_json").and_then(Value::as_str))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if let Some(rest) = raw.strip_prefix("data:") {
        if let Some((meta, b64)) = rest.split_once(";base64,") {
            if meta.to_ascii_lowercase().starts_with("image/") && !b64.is_empty() {
                return Some((meta.to_string(), b64.to_string()));
            }
        }
        return None;
    }
    if raw.len() > 100 && !raw.starts_with("http://") && !raw.starts_with("https://") {
        return Some(("image/png".to_string(), raw.to_string()));
    }
    None
}

async fn resolve_inline_image_part_async(
    state: &AppState,
    input: &Value,
) -> Option<(String, String)> {
    if let Some(inline) = resolve_inline_image_part(input) {
        return Some(inline);
    }
    let raw = input
        .as_str()
        .or_else(|| input.pointer("/image_url/url").and_then(Value::as_str))
        .or_else(|| input.get("url").and_then(Value::as_str))?
        .trim();
    if raw.starts_with("http://") || raw.starts_with("https://") {
        if let Ok(b64) = url_to_base64(state, raw).await {
            return Some(("image/png".to_string(), b64));
        }
    }
    None
}

fn collect_reference_images(body: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    for key in ["reference_images", "images"] {
        if let Some(arr) = body.get(key).and_then(Value::as_array) {
            for item in arr {
                out.push(item.clone());
            }
        }
    }
    for key in ["reference_image", "image"] {
        if let Some(val) = body.get(key).filter(|v| !v.is_null()) {
            if out.is_empty() {
                out.push(val.clone());
            }
        }
    }
    out
}

fn collect_image_ref_strings(body: &Value) -> Vec<String> {
    let mut refs = Vec::new();
    if let Some(arr) = body.get("images").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                refs.push(s.to_string());
            }
        }
    }
    if let Some(s) = body
        .get("image")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        refs.push(s.to_string());
    }
    refs
}

fn to_image_data_or_http_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("data:image/")
        || lower.starts_with("http://")
        || lower.starts_with("https://")
    {
        Some(trimmed.to_string())
    } else {
        Some(format!("data:image/png;base64,{trimmed}"))
    }
}

/// Parse SD WebUI width & height from `size` (`WxH`, default `1024x1024`) or explicit `width`/`height`
/// (`open-sse/handlers/imageProviders/sdwebui.js:11-15`).
pub fn parse_sdwebui_dimensions(body: &Value) -> (u64, u64) {
    let explicit_w = body.get("width").and_then(Value::as_u64).filter(|&v| v > 0);
    let explicit_h = body
        .get("height")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0);
    if let (Some(w), Some(h)) = (explicit_w, explicit_h) {
        return (w, h);
    }
    let size_str = body
        .get("size")
        .and_then(Value::as_str)
        .unwrap_or("1024x1024");
    let mut parts = size_str.split(['x', 'X']);
    let parsed_w = parts
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(512);
    let parsed_h = parts
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(512);
    (
        explicit_w.unwrap_or(parsed_w),
        explicit_h.unwrap_or(parsed_h),
    )
}

fn parse_wxh(size: &str) -> Option<(u64, u64)> {
    let mut parts = size.trim().split(['x', 'X']);
    let w = parts.next()?.trim().parse::<u64>().ok()?;
    let h = parts.next()?.trim().parse::<u64>().ok()?;
    if parts.next().is_some() || w == 0 || h == 0 {
        return None;
    }
    Some((w, h))
}

// ── Codex Image Helpers (`imageProviders/codex.js`) ──────────────────────────

fn decode_openai_auth_claims(token: Option<&str>) -> Option<Value> {
    let raw = token?;
    let mut parts = raw.split('.');
    let _hdr = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let std_b64 = payload_b64.replace('-', "+").replace('_', "/");
    let pad = (4 - (std_b64.len() % 4)) % 4;
    let padded = format!("{std_b64}{}", "=".repeat(pad));
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .ok()?;
    let payload: Value = serde_json::from_slice(&bytes).ok()?;
    payload.get("https://api.openai.com/auth").cloned()
}

fn resolve_codex_chatgpt_plan_type(creds: &Credentials) -> Option<String> {
    decode_openai_auth_claims(creds.access_token_str())
        .and_then(|c| {
            c.get("chatgpt_plan_type")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .or_else(|| {
            decode_openai_auth_claims(creds.psd_str("idToken")).and_then(|c| {
                c.get("chatgpt_plan_type")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })
        .or_else(|| creds.psd_str("chatgptPlanType").map(str::to_string))
}

pub(crate) fn resolve_codex_account_id(creds: &Credentials) -> String {
    creds
        .psd_str("chatgptAccountId")
        .or_else(|| creds.psd_str("workspaceId"))
        .or_else(|| creds.psd_str("accountId"))
        .map(str::to_string)
        .or_else(|| {
            decode_openai_auth_claims(creds.psd_str("idToken")).and_then(|c| {
                c.get("chatgpt_account_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })
        .or_else(|| {
            decode_openai_auth_claims(creds.access_token_str()).and_then(|c| {
                c.get("chatgpt_account_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
        })
        .unwrap_or_default()
}

pub(crate) fn codex_cli_version() -> String {
    registry::transport("codex")
        .and_then(|t| t.extra.get("cliVersion").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .unwrap_or("0.118.0")
        .to_string()
}

fn codex_has_native_output_controls(model: &str, body: &Value) -> bool {
    if !CODEX_TOOL_IMAGE_MODELS.contains(&model) {
        return false;
    }
    let n_ok = body
        .get("n")
        .is_none_or(|v| v.is_null() || v.as_u64() == Some(1));
    let size_ok = body
        .get("size")
        .and_then(Value::as_str)
        .is_none_or(|s| s.is_empty() || s == "auto");
    let fmt_ok = body
        .get("output_format")
        .and_then(Value::as_str)
        .is_none_or(|s| s.is_empty() || s.eq_ignore_ascii_case("png"));
    let bg_ok = body
        .get("background")
        .and_then(Value::as_str)
        .is_none_or(|s| s.is_empty() || matches!(s, "auto" | "opaque"));
    let qual_ok = body
        .get("quality")
        .and_then(Value::as_str)
        .is_none_or(|s| s.is_empty() || matches!(s, "auto" | "low" | "medium" | "high"));
    let comp_ok = body.get("output_compression").is_none_or(Value::is_null);
    n_ok && size_ok && fmt_ok && bg_ok && qual_ok && comp_ok
}

type CodexImageRequest = (String, Vec<(String, String)>, Value, bool);

fn build_codex_image_request(
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<CodexImageRequest, String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let refs: Vec<String> = collect_image_ref_strings(body)
        .iter()
        .filter_map(|r| to_image_data_or_http_url(r))
        .collect();
    let has_refs = !refs.is_empty();
    let native_controls = codex_has_native_output_controls(model, body);
    let gen_url = provider_media_config("codex", "imageConfig")
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex/images/generations".to_string());
    let responses_url = registry::transport("codex")
        .and_then(|t| t.base_url.clone())
        .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex/responses".to_string());

    let (url, req_body, is_native) = if !has_refs && native_controls {
        let payload = json!({
            "model": model,
            "prompt": prompt,
            "n": 1,
            "size": "auto",
            "quality": body.get("quality").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto"),
            "background": body.get("background").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto"),
            "output_format": "png",
        });
        (gen_url, payload, true)
    } else if has_refs && native_controls {
        let edits_url = if let Some(prefix) = gen_url.strip_suffix("/generations") {
            format!("{prefix}/edits")
        } else {
            format!("{}/edits", gen_url.trim_end_matches('/'))
        };
        let images: Vec<Value> = refs
            .into_iter()
            .map(|u| json!({ "image_url": u }))
            .collect();
        let payload = json!({
            "model": model,
            "prompt": prompt,
            "images": images,
            "n": 1,
            "size": "auto",
            "quality": body.get("quality").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto"),
            "background": body.get("background").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("auto"),
        });
        (edits_url, payload, true)
    } else {
        let (responses_model, tool_model) = if CODEX_TOOL_IMAGE_MODELS.contains(&model) {
            (CODEX_IMAGES_MAIN_MODEL.to_string(), Some(model.to_string()))
        } else {
            (
                model.strip_suffix("-image").unwrap_or(model).to_string(),
                None,
            )
        };
        let detail = body
            .get("image_detail")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("high");
        let mut content = Vec::new();
        for (idx, u) in refs.iter().enumerate() {
            content.push(
                json!({ "type": "input_text", "text": format!("<image name=image{}>", idx + 1) }),
            );
            content.push(json!({ "type": "input_image", "image_url": u, "detail": detail }));
            content.push(json!({ "type": "input_text", "text": "</image>" }));
        }
        content.push(json!({ "type": "input_text", "text": prompt }));

        let mut img_tool = Map::new();
        img_tool.insert("type".into(), json!("image_generation"));
        img_tool.insert(
            "output_format".into(),
            json!(body
                .get("output_format")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("png")
                .to_ascii_lowercase()),
        );
        if let Some(ref tm) = tool_model {
            img_tool.insert(
                "action".into(),
                json!(if has_refs { "edit" } else { "generate" }),
            );
            img_tool.insert("model".into(), json!(tm));
        }
        for k in ["size", "quality", "background"] {
            if let Some(v) = body
                .get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                img_tool.insert(k.into(), json!(v));
            }
        }
        let tool_choice = if tool_model.is_some() {
            json!({ "type": "image_generation" })
        } else {
            json!("auto")
        };
        let payload = json!({
            "model": responses_model,
            "instructions": "",
            "input": [{ "type": "message", "role": "user", "content": content }],
            "tools": [Value::Object(img_tool)],
            "tool_choice": tool_choice,
            "parallel_tool_calls": false,
            "prompt_cache_key": uuid::Uuid::new_v4().to_string(),
            "stream": true,
            "store": false,
            "reasoning": Value::Null,
        });
        (responses_url, payload, false)
    };

    let cli_ver = codex_cli_version();
    let tok = creds
        .access_token_str()
        .or_else(|| creds.token())
        .unwrap_or("");
    let headers = vec![
        (
            "accept".to_string(),
            if is_native {
                "application/json".to_string()
            } else {
                "text/event-stream, application/json".to_string()
            },
        ),
        ("authorization".to_string(), format!("Bearer {tok}")),
        (
            "chatgpt-account-id".to_string(),
            resolve_codex_account_id(creds),
        ),
        ("content-type".to_string(), "application/json".to_string()),
        ("originator".to_string(), "codex_cli_rs".to_string()),
        ("session_id".to_string(), uuid::Uuid::new_v4().to_string()),
        ("user-agent".to_string(), format!("codex_cli_rs/{cli_ver}")),
        ("version".to_string(), cli_ver),
        (
            "x-client-request-id".to_string(),
            uuid::Uuid::new_v4().to_string(),
        ),
    ];
    Ok((url, headers, req_body, is_native))
}

fn read_codex_image_usage(raw: Option<&Value>) -> Option<(Value, Map<String, Value>)> {
    let raw_val = raw?;
    let obj = raw_val.as_object()?;
    let input = obj
        .get("input_tokens")
        .or_else(|| obj.get("prompt_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)?;
    let output = obj
        .get("output_tokens")
        .or_else(|| obj.get("completion_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)?;
    let total = obj
        .get("total_tokens")
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)
        .unwrap_or(input + output);
    let mut tokens = Map::new();
    tokens.insert("prompt_tokens".into(), json!(input));
    tokens.insert("completion_tokens".into(), json!(output));
    tokens.insert("total_tokens".into(), json!(total));
    if let Some(cached) = raw_val
        .pointer("/input_tokens_details/cached_tokens")
        .or_else(|| raw_val.pointer("/prompt_tokens_details/cached_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)
    {
        tokens.insert("cached_tokens".into(), json!(cached));
    }
    if let Some(reasoning) = raw_val
        .pointer("/output_tokens_details/reasoning_tokens")
        .or_else(|| raw_val.pointer("/completion_tokens_details/reasoning_tokens"))
        .and_then(Value::as_i64)
        .filter(|&v| v >= 0)
    {
        tokens.insert("reasoning_tokens".into(), json!(reasoning));
    }
    Some((Value::Object(obj.clone()), tokens))
}

/// Parsed result of a Codex Responses image-generation SSE stream:
/// `(final_image_b64, partial_images, optional_usage)`.
pub type CodexImageSseResult = (
    String,
    Vec<(u64, String)>,
    Option<(Value, Map<String, Value>)>,
);

/// Parse a collected Codex Responses SSE payload to extract final image, partials, usage, or error.
pub fn parse_codex_image_sse_text(sse_text: &str) -> Result<CodexImageSseResult, String> {
    let normalized = sse_text.replace("\r\n", "\n");
    let mut image_b64: Option<String> = None;
    let mut partials: Vec<(u64, String)> = Vec::new();
    let mut upstream_error: Option<String> = None;
    let mut assistant_text = String::new();
    let mut usage: Option<(Value, Map<String, Value>)> = None;

    for block in normalized.split("\n\n") {
        let mut event_name = String::new();
        let mut data_str = String::new();
        for line in block.lines() {
            if let Some(rest) = line.strip_prefix("event:") {
                event_name = rest.trim().to_string();
            } else if let Some(rest) = line.strip_prefix("data:") {
                data_str.push_str(rest.trim());
            }
        }
        if event_name.is_empty() && !data_str.is_empty() {
            if let Ok(v) = serde_json::from_str::<Value>(&data_str) {
                if let Some(t) = v.get("type").and_then(Value::as_str) {
                    event_name = t.to_string();
                }
            }
        }
        if event_name.is_empty() || data_str.is_empty() {
            continue;
        }
        match event_name.as_str() {
            "error" | "response.failed" => {
                let parsed = serde_json::from_str::<Value>(&data_str).ok();
                let msg = parsed
                    .as_ref()
                    .and_then(|d| {
                        d.pointer("/error/message")
                            .or_else(|| d.pointer("/response/error/message"))
                            .or_else(|| d.get("message"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or("Codex upstream failed")
                    .to_string();
                return Err(msg);
            }
            "response.image_generation_call.partial_image" => {
                if let Ok(d) = serde_json::from_str::<Value>(&data_str) {
                    if let Some(pb64) = d.get("partial_image_b64").and_then(Value::as_str) {
                        let idx = d
                            .get("partial_image_index")
                            .and_then(Value::as_u64)
                            .unwrap_or(partials.len() as u64);
                        partials.push((idx, pb64.to_string()));
                    }
                }
            }
            "response.output_text.delta" => {
                if let Ok(d) = serde_json::from_str::<Value>(&data_str) {
                    if let Some(delta) = d.get("delta").and_then(Value::as_str) {
                        assistant_text.push_str(delta);
                    }
                }
            }
            "response.output_item.done" => {
                if let Ok(d) = serde_json::from_str::<Value>(&data_str) {
                    if let Some(item) = d.get("item") {
                        match item.get("type").and_then(Value::as_str) {
                            Some("image_generation_call") => {
                                if let Some(res) = item.get("result").and_then(Value::as_str) {
                                    image_b64 = Some(res.to_string());
                                } else if let Some(msg) = item
                                    .pointer("/error/message")
                                    .or_else(|| item.get("error"))
                                    .and_then(Value::as_str)
                                {
                                    upstream_error = Some(msg.to_string());
                                }
                            }
                            Some("message") => {
                                if let Some(arr) = item.get("content").and_then(Value::as_array) {
                                    let joined: Vec<&str> = arr
                                        .iter()
                                        .filter_map(|p| {
                                            p.as_str()
                                                .or_else(|| p.get("text").and_then(Value::as_str))
                                                .or_else(|| {
                                                    p.get("output_text").and_then(Value::as_str)
                                                })
                                        })
                                        .collect();
                                    if !joined.is_empty() {
                                        assistant_text = joined.join(" ");
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            "response.completed" | "response.done" => {
                if let Ok(d) = serde_json::from_str::<Value>(&data_str) {
                    if let Some(u) = read_codex_image_usage(
                        d.pointer("/response/usage").or_else(|| d.get("usage")),
                    ) {
                        usage = Some(u);
                    }
                    let output_arr = d
                        .pointer("/response/output")
                        .or_else(|| d.get("output"))
                        .and_then(Value::as_array);
                    if let Some(items) = output_arr {
                        for item in items {
                            if item.get("type").and_then(Value::as_str)
                                == Some("image_generation_call")
                            {
                                if let Some(res) = item.get("result").and_then(Value::as_str) {
                                    image_b64 = Some(res.to_string());
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(b64) = image_b64 {
        return Ok((b64, partials, usage));
    }
    if let Some(err) = upstream_error {
        return Err(err);
    }
    if !assistant_text.trim().is_empty() {
        let preview: String = assistant_text.trim().chars().take(300).collect();
        return Err(format!(
            "Codex returned text instead of an image: \"{preview}\""
        ));
    }
    Err("Codex completed without an image. No upstream image result was provided.".to_string())
}

// ── Async Poll Helpers (`blackForestLabs`, `falAi`, `runwayml`, `nanobanana`) ─

/// Parse a BFL poll response JSON into Ready(url), Pending, or Failed(msg).
pub fn parse_bfl_poll_status(val: &Value) -> Result<Option<String>, String> {
    match val.get("status").and_then(Value::as_str) {
        Some("Ready") => Ok(Some(
            val.pointer("/result/sample")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        )),
        Some("Error") | Some("Failed") => Err(val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("BFL generation failed")
            .to_string()),
        _ => Ok(None),
    }
}

/// Parse a Fal.ai queue poll response JSON into Completed, Pending, or Failed(msg).
pub fn parse_fal_poll_status(val: &Value) -> Result<bool, String> {
    match val.get("status").and_then(Value::as_str) {
        Some("COMPLETED") => Ok(true),
        Some("FAILED") => Err(val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("Fal generation failed")
            .to_string()),
        _ => Ok(false),
    }
}

async fn poll_bfl_image(
    client: &reqwest::Client,
    submit_json: &Value,
    x_key: &str,
) -> Result<Value, String> {
    if submit_json.pointer("/result/sample").is_some() {
        return Ok(submit_json.clone());
    }
    let polling_url = submit_json
        .get("polling_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "BFL: no polling_url returned".to_string())?;
    let deadline = Instant::now() + Duration::from_millis(IMAGE_POLL_TIMEOUT_MS);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(IMAGE_POLL_INTERVAL_MS)).await;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .get(polling_url)
                .header("x-key", x_key)
                .header("Accept", "application/json")
                .send(),
        )
        .await
        .map_err(|_| "BFL poll timed out".to_string())?
        .map_err(|e| format!("BFL poll failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("BFL status {}", resp.status().as_u16()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("BFL JSON error: {e}"))?;
        if parse_bfl_poll_status(&body)?.is_some() {
            return Ok(body);
        }
    }
    Err("BFL polling timeout".to_string())
}

async fn poll_fal_image(
    client: &reqwest::Client,
    submit_json: &Value,
    auth_header: &str,
) -> Result<Value, String> {
    if submit_json.get("images").is_some() || submit_json.get("image").is_some() {
        return Ok(submit_json.clone());
    }
    let status_url = submit_json
        .get("status_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Fal: no status_url returned".to_string())?;
    let response_url = submit_json
        .get("response_url")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Fal: no response_url returned".to_string())?;
    let deadline = Instant::now() + Duration::from_millis(IMAGE_POLL_TIMEOUT_MS);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(IMAGE_POLL_INTERVAL_MS)).await;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .get(status_url)
                .header("Authorization", auth_header)
                .send(),
        )
        .await
        .map_err(|_| "Fal status poll timed out".to_string())?
        .map_err(|e| format!("Fal status poll failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Fal status {}", resp.status().as_u16()));
        }
        let status_json: Value = resp
            .json()
            .await
            .map_err(|e| format!("Fal status JSON error: {e}"))?;
        if parse_fal_poll_status(&status_json)? {
            let final_resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .get(response_url)
                    .header("Authorization", auth_header)
                    .send(),
            )
            .await
            .map_err(|_| "Fal result fetch timed out".to_string())?
            .map_err(|e| format!("Fal result fetch failed: {e}"))?;
            if !final_resp.status().is_success() {
                return Err(format!("Fal result HTTP {}", final_resp.status().as_u16()));
            }
            return final_resp
                .json::<Value>()
                .await
                .map_err(|e| format!("Fal result JSON error: {e}"));
        }
    }
    Err("Fal polling timeout".to_string())
}

async fn poll_runway_image(
    client: &reqwest::Client,
    base_url: &str,
    submit_json: &Value,
    auth_header: &str,
) -> Result<Value, String> {
    if submit_json.get("output").is_some_and(Value::is_array) {
        return Ok(submit_json.clone());
    }
    let task_id = submit_json
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Runway: no task id returned".to_string())?;
    let task_url = format!("{}/tasks/{task_id}", base_url.trim_end_matches('/'));
    let deadline = Instant::now() + Duration::from_millis(IMAGE_POLL_TIMEOUT_MS);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(IMAGE_POLL_INTERVAL_MS)).await;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .get(&task_url)
                .header("Authorization", auth_header)
                .header("X-Runway-Version", "2024-11-06")
                .send(),
        )
        .await
        .map_err(|_| "Runway poll timed out".to_string())?
        .map_err(|e| format!("Runway poll failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("Runway status {}", resp.status().as_u16()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("Runway JSON error: {e}"))?;
        match body.get("status").and_then(Value::as_str) {
            Some("SUCCEEDED") => return Ok(body),
            Some("FAILED") | Some("CANCELLED") => {
                return Err(body
                    .get("failure")
                    .and_then(Value::as_str)
                    .unwrap_or("Runway task failed")
                    .to_string());
            }
            _ => {}
        }
    }
    Err("Runway polling timeout".to_string())
}

async fn poll_nanobanana_image(
    client: &reqwest::Client,
    poll_base: &str,
    submit_json: &Value,
    auth_header: Option<&str>,
) -> Result<Value, String> {
    let code = submit_json.get("code").and_then(Value::as_i64).unwrap_or(0);
    if code != 200 {
        let msg = submit_json
            .get("msg")
            .and_then(Value::as_str)
            .unwrap_or("NanoBanana submit failed");
        return Err(msg.to_string());
    }
    let task_id = submit_json
        .pointer("/data/taskId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "NanoBanana: no taskId returned".to_string())?;
    let encoded: String = url::form_urlencoded::byte_serialize(task_id.as_bytes()).collect();
    let poll_url = format!("{poll_base}?taskId={encoded}");
    let deadline = Instant::now() + Duration::from_millis(IMAGE_POLL_TIMEOUT_MS);
    while Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(IMAGE_POLL_INTERVAL_MS)).await;
        let mut req = client.get(&poll_url);
        if let Some(auth) = auth_header {
            req = req.header("Authorization", auth);
        }
        let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
            .await
            .map_err(|_| "NanoBanana poll timed out".to_string())?
            .map_err(|e| format!("NanoBanana poll failed: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("NanoBanana status {}", resp.status().as_u16()));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| format!("NanoBanana JSON error: {e}"))?;
        match body.pointer("/data/successFlag").and_then(Value::as_i64) {
            Some(1) => return Ok(body.get("data").cloned().unwrap_or(body)),
            Some(2) | Some(3) => {
                return Err(body
                    .pointer("/data/errorMessage")
                    .and_then(Value::as_str)
                    .unwrap_or("NanoBanana generation failed")
                    .to_string());
            }
            _ => {}
        }
    }
    Err("NanoBanana polling timeout".to_string())
}

// ── Stability AI & HuggingFace Helpers ───────────────────────────────────────

fn stability_model_segment(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("ultra") {
        "ultra"
    } else if lower.contains("sd3") {
        "sd3"
    } else {
        "core"
    }
}

fn build_stability_multipart(model: &str, body: &Value) -> Result<(String, Vec<u8>), String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let mut fields = vec![
        ("prompt".to_string(), prompt.to_string()),
        (
            "output_format".to_string(),
            body.get("output_format")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("png")
                .to_ascii_lowercase(),
        ),
    ];
    if let Some(size) = body
        .get("size")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        fields.push((
            "aspect_ratio".to_string(),
            size_to_aspect_ratio(Some(size)).to_string(),
        ));
    } else if let Some(ar) = body
        .get("aspect_ratio")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        fields.push(("aspect_ratio".to_string(), ar.to_string()));
    }
    if let Some(style) = body
        .get("style")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        fields.push(("style_preset".to_string(), style.to_string()));
    }
    if model.to_ascii_lowercase().contains("sd3") {
        fields.push(("model".to_string(), model.to_string()));
    }
    if let Some(np) = body
        .get("negative_prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        fields.push(("negative_prompt".to_string(), np.to_string()));
    }
    let mut image_bytes: Option<(String, Vec<u8>)> = None;
    if let Some(first_ref) = collect_reference_images(body).first() {
        if let Some((mime, b64)) = resolve_inline_image_part(first_ref) {
            if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                image_bytes = Some((mime, raw));
                fields.push(("mode".to_string(), "image-to-image".to_string()));
                let strength = body.get("strength").and_then(Value::as_f64).unwrap_or(0.7);
                fields.push(("strength".to_string(), strength.to_string()));
            }
        }
    }
    if let Some((ref mime, ref raw)) = image_bytes {
        Ok(build_simple_multipart_form(
            &fields,
            &[("image", "image.png", mime.as_str(), raw.as_slice())],
        ))
    } else {
        Ok(build_simple_multipart_form(&fields, &[]))
    }
}

fn build_cloudflare_flux2_multipart(body: &Value) -> Result<(String, Vec<u8>), String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let mut fields = vec![("prompt".to_string(), prompt.to_string())];
    let size_dims = body.get("size").and_then(Value::as_str).and_then(parse_wxh);
    let width = body
        .get("width")
        .and_then(Value::as_u64)
        .or_else(|| size_dims.map(|(w, _)| w));
    let height = body
        .get("height")
        .and_then(Value::as_u64)
        .or_else(|| size_dims.map(|(_, h)| h));
    if let Some(w) = width {
        fields.push(("width".to_string(), w.to_string()));
    }
    if let Some(h) = height {
        fields.push(("height".to_string(), h.to_string()));
    }
    for key in [
        "negative_prompt",
        "guidance",
        "seed",
        "num_steps",
        "steps",
        "strength",
    ] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            let s = match v {
                Value::String(st) => st.clone(),
                other => other.to_string(),
            };
            if !s.is_empty() {
                fields.push((key.to_string(), s));
            }
        }
    }
    Ok(build_simple_multipart_form(&fields, &[]))
}

fn build_huggingface_image_request(
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<BuiltMediaRequest, String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let tok = creds.token().unwrap_or("");
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];
    if !tok.is_empty() {
        headers.push(("Authorization".into(), format!("Bearer {tok}")));
    }

    if let Some(custom_base) = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if model.contains("..")
            || model.contains("//")
            || model.contains('?')
            || model.contains('#')
        {
            return Err(format!("HuggingFace: invalid model ID \"{model}\""));
        }
        let url = format!("{}/{model}", custom_base.trim_end_matches('/'));
        let refs = collect_image_ref_strings(body);
        let payload = if let Some(first) = refs.first() {
            let b64 = first
                .split_once(";base64,")
                .map(|(_, b)| b)
                .unwrap_or(first.as_str());
            json!({ "inputs": b64, "parameters": { "prompt": prompt } })
        } else {
            json!({ "inputs": prompt })
        };
        return Ok((url, headers, payload));
    }

    let img_cfg = provider_media_config("huggingface", "imageConfig");
    let base_url = img_cfg
        .as_ref()
        .and_then(|c| c.get("baseUrl"))
        .and_then(Value::as_str)
        .unwrap_or("https://router.huggingface.co")
        .trim_end_matches('/');
    let model_map = img_cfg
        .as_ref()
        .and_then(|c| c.get("modelMap"))
        .and_then(Value::as_object);
    let entry = model_map.and_then(|m| m.get(model));
    let Some(entry_val) = entry else {
        return Err(format!(
            "HuggingFace: no HuggingFace router mapping for model \"{model}\". Set a custom baseUrl on the connection or pick a mapped Hub model."
        ));
    };

    let path = entry_val
        .as_str()
        .or_else(|| entry_val.get("path").and_then(Value::as_str))
        .unwrap_or("");
    let task = entry_val
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or("text-to-image");
    let image_field = entry_val
        .get("imageField")
        .and_then(Value::as_str)
        .unwrap_or("image_urls");
    let url = format!("{base_url}/{path}");

    if !path.starts_with("fal-ai/") {
        if task == "image-to-image" {
            let refs = collect_image_ref_strings(body);
            let Some(first) = refs.first() else {
                return Err(format!(
                    "HuggingFace: model \"{model}\" requires a source image in \"image\" or \"images\"."
                ));
            };
            let b64 = first
                .split_once(";base64,")
                .map(|(_, b)| b)
                .unwrap_or(first.as_str());
            return Ok((
                url,
                headers,
                json!({ "inputs": b64, "parameters": { "prompt": prompt } }),
            ));
        }
        return Ok((url, headers, json!({ "inputs": prompt })));
    }

    let mut req = Map::new();
    req.insert("prompt".into(), json!(prompt));
    req.insert("sync_mode".into(), json!(true));
    if let Some(n) = body.get("n").and_then(Value::as_u64).filter(|&v| v > 1) {
        req.insert("num_images".into(), json!(n));
    }
    if let Some((w, h)) = body.get("size").and_then(Value::as_str).and_then(parse_wxh) {
        req.insert("image_size".into(), json!({ "width": w, "height": h }));
    }
    if task == "image-to-image" {
        let refs: Vec<String> = collect_image_ref_strings(body)
            .iter()
            .filter_map(|r| to_image_data_or_http_url(r))
            .collect();
        if refs.is_empty() {
            return Err(format!(
                "HuggingFace: model \"{model}\" requires a source image in \"image\" or \"images\"."
            ));
        }
        if image_field == "image_url" {
            if let Some(first) = refs.first() {
                req.insert("image_url".into(), json!(first));
            }
        } else {
            req.insert(image_field.to_string(), json!(refs));
        }
    }
    Ok((url, headers, Value::Object(req)))
}

fn build_image_request(
    provider: &str,
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<BuiltMediaRequest, String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let tok = creds.token().unwrap_or("");
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];

    match provider {
        "gemini" | "google_ai_studio" => {
            if model.to_ascii_lowercase().contains("imagen") {
                let url = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:predict?key={tok}"
                );
                let payload = json!({
                    "instances": [{ "prompt": prompt }],
                    "parameters": {
                        "sampleCount": body.get("n").and_then(Value::as_u64).unwrap_or(1),
                        "aspectRatio": body.get("aspect_ratio").and_then(Value::as_str).unwrap_or_else(|| size_to_aspect_ratio(body.get("size").and_then(Value::as_str))),
                    }
                });
                Ok((url, headers, payload))
            } else {
                let model_id = model.strip_prefix("models/").unwrap_or(model);
                let base = provider_media_config("gemini", "imageConfig")
                    .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| {
                        "https://generativelanguage.googleapis.com/v1beta/models".to_string()
                    });
                let encoded_key: String =
                    url::form_urlencoded::byte_serialize(tok.as_bytes()).collect();
                let url = format!(
                    "{}/{model_id}:generateContent?key={encoded_key}",
                    base.trim_end_matches('/')
                );
                let mut parts: Vec<Value> = Vec::new();
                for img in collect_reference_images(body) {
                    if let Some((mime, b64)) = resolve_inline_image_part(&img) {
                        parts.push(json!({
                            "inlineData": { "mimeType": mime, "data": b64 }
                        }));
                    }
                }
                parts.push(json!({ "text": prompt }));
                let payload = json!({
                    "contents": [{ "role": "user", "parts": parts }],
                    "generationConfig": { "responseModalities": ["TEXT", "IMAGE"] }
                });
                Ok((url, headers, payload))
            }
        }
        "stability" | "stability-ai" => {
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            headers.push(("Accept".into(), "application/json".into()));
            let base = provider_media_config("stability-ai", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| {
                    "https://api.stability.ai/v2beta/stable-image/generate".to_string()
                });
            let seg = stability_model_segment(model);
            let url = format!("{}/{seg}", base.trim_end_matches('/'));
            Ok((
                url,
                headers,
                json!({
                    "prompt": prompt,
                    "output_format": body.get("output_format").and_then(Value::as_str).unwrap_or("png"),
                }),
            ))
        }
        "bfl" | "black-forest-labs" => {
            headers.push(("x-key".into(), tok.to_string()));
            let base = provider_media_config("black-forest-labs", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "https://api.bfl.ai/v1".to_string());
            let url = format!("{}/{model}", base.trim_end_matches('/'));
            let mut req = Map::new();
            req.insert("prompt".into(), json!(prompt));
            if let Some((w, h)) = body.get("size").and_then(Value::as_str).and_then(parse_wxh) {
                req.insert("width".into(), json!(w));
                req.insert("height".into(), json!(h));
            } else {
                if let Some(w) = body.get("width").and_then(Value::as_u64) {
                    req.insert("width".into(), json!(w));
                }
                if let Some(h) = body.get("height").and_then(Value::as_u64) {
                    req.insert("height".into(), json!(h));
                }
            }
            if let Some(img) = body.get("image").filter(|v| !v.is_null()) {
                req.insert("image_prompt".into(), img.clone());
            }
            Ok((url, headers, Value::Object(req)))
        }
        "fal" | "fal-ai" => {
            headers.push(("Authorization".into(), format!("Key {tok}")));
            let base = provider_media_config("fal-ai", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "https://queue.fal.run".to_string());
            let url = format!("{}/{model}", base.trim_end_matches('/'));
            let mut req = Map::new();
            req.insert("prompt".into(), json!(prompt));
            req.insert(
                "num_images".into(),
                json!(body.get("n").and_then(Value::as_u64).unwrap_or(1)),
            );
            if let Some(size) = body
                .get("size")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                req.insert("image_size".into(), json!(size_to_aspect_ratio(Some(size))));
            }
            if let Some(img) = body.get("image").filter(|v| !v.is_null()) {
                req.insert("image_url".into(), img.clone());
            }
            Ok((url, headers, Value::Object(req)))
        }
        "nanobanana" => {
            if !tok.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let url = provider_media_config("nanobanana", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| {
                    "https://api.nanobananaapi.ai/api/v1/nanobanana/generate".to_string()
                });
            let ratio = size_to_aspect_ratio(body.get("size").and_then(Value::as_str));
            let refs = collect_image_ref_strings(body);
            let is_edit = !refs.is_empty();
            let mut req = Map::new();
            req.insert("prompt".into(), json!(prompt));
            req.insert(
                "type".into(),
                json!(if is_edit {
                    "IMAGETOIAMGE"
                } else {
                    "TEXTTOIAMGE"
                }),
            );
            req.insert(
                "numImages".into(),
                json!(body.get("n").and_then(Value::as_u64).unwrap_or(1)),
            );
            req.insert("image_size".into(), json!(ratio));
            req.insert("callBackUrl".into(), json!("https://localhost/callback"));
            if is_edit {
                req.insert("imageUrls".into(), json!(refs));
            }
            Ok((url, headers, Value::Object(req)))
        }
        "huggingface" | "hf" => build_huggingface_image_request(model, body, creds),
        "cloudflare" | "cloudflare-ai" => {
            let acct = creds
                .psd_str("accountId")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Cloudflare AI requires accountId in providerSpecificData".to_string()
                })?;
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            let base = provider_media_config("cloudflare-ai", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "https://api.cloudflare.com/client/v4/accounts".to_string());
            let url = format!("{}/{acct}/ai/run/{model}", base.trim_end_matches('/'));
            let mut req = Map::new();
            req.insert("prompt".into(), json!(prompt));
            if let Some((w, h)) = body.get("size").and_then(Value::as_str).and_then(parse_wxh) {
                req.insert("width".into(), json!(w));
                req.insert("height".into(), json!(h));
            }
            if let Some(w) = body.get("width").and_then(Value::as_u64) {
                req.insert("width".into(), json!(w));
            }
            if let Some(h) = body.get("height").and_then(Value::as_u64) {
                req.insert("height".into(), json!(h));
            }
            for key in [
                "negative_prompt",
                "guidance",
                "seed",
                "num_steps",
                "steps",
                "strength",
            ] {
                if let Some(v) = body
                    .get(key)
                    .filter(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    req.insert(key.into(), v.clone());
                }
            }
            if let Some(img) = body.get("image").and_then(resolve_inline_image_part) {
                req.insert("image_b64".into(), json!(img.1));
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&img.1) {
                    req.insert("image".into(), json!(raw));
                }
            }
            if let Some(mask) = body
                .get("mask_image")
                .or_else(|| body.get("maskImage"))
                .or_else(|| body.get("mask"))
                .and_then(resolve_inline_image_part)
            {
                req.insert("mask_b64".into(), json!(mask.1));
                if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&mask.1) {
                    req.insert("mask".into(), json!(raw));
                    req.insert("mask_image".into(), json!(raw));
                }
            }
            Ok((url, headers, Value::Object(req)))
        }
        "sdwebui" | "sd-webui" => {
            let raw_base = creds
                .psd_str("baseUrl")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("http://127.0.0.1:7860")
                .trim();
            let base = raw_base
                .trim_end_matches('/')
                .trim_end_matches("/sdapi/v1/txt2img")
                .trim_end_matches("/sdapi/v1/img2img");
            let (width, height) = parse_sdwebui_dimensions(body);
            let batch_size = body
                .get("n")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(1);
            let steps = body
                .get("steps")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(20);
            let ref_imgs: Vec<String> = collect_reference_images(body)
                .iter()
                .filter_map(|v| resolve_inline_image_part(v).map(|(_, b64)| b64))
                .collect();
            let is_edit = body.get("_edit") == Some(&Value::Bool(true)) || !ref_imgs.is_empty();
            let url = if is_edit {
                format!("{base}/sdapi/v1/img2img")
            } else {
                format!("{base}/sdapi/v1/txt2img")
            };
            let mut payload = json!({
                "prompt": prompt,
                "width": width,
                "height": height,
                "steps": steps,
                "batch_size": batch_size,
            });
            if !ref_imgs.is_empty() {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("init_images".into(), json!(ref_imgs));
                }
            }
            Ok((url, headers, payload))
        }
        "comfyui" => {
            let base = creds
                .psd_str("baseUrl")
                .unwrap_or("http://127.0.0.1:8188")
                .trim_end_matches('/');
            Ok((format!("{base}/prompt"), headers, body.clone()))
        }
        "runwayml" => {
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            headers.push(("X-Runway-Version".into(), "2024-11-06".into()));
            let base = provider_media_config("runwayml", "imageConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                .unwrap_or_else(|| "https://api.dev.runwayml.com/v1".to_string());
            let is_image = model.to_ascii_lowercase().contains("image");
            let ratio = size_to_aspect_ratio(body.get("size").and_then(Value::as_str));
            let endpoint = if is_image {
                "text_to_image"
            } else {
                "image_to_video"
            };
            let mut req = Map::new();
            req.insert("promptText".into(), json!(prompt));
            req.insert("model".into(), json!(model));
            req.insert("ratio".into(), json!(ratio));
            if is_image {
                if let Some(img) = body.get("image").and_then(Value::as_str) {
                    req.insert("referenceImages".into(), json!([{ "uri": img }]));
                }
            } else {
                req.insert("duration".into(), json!(5));
                if let Some(img) = body.get("image").and_then(Value::as_str) {
                    req.insert("promptImage".into(), json!(img));
                }
            }
            Ok((
                format!("{}/{endpoint}", base.trim_end_matches('/')),
                headers,
                Value::Object(req),
            ))
        }
        "topaz" => {
            let base = creds
                .psd_str("baseUrl")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.topazlabs.com/image/v1/enhance")
                .trim_end_matches('/')
                .to_string();
            if !tok.is_empty() {
                headers.push(("X-API-Key".into(), tok.to_string()));
                headers.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let mut req = Map::new();
            req.insert("model".into(), json!(model));
            req.insert("prompt".into(), json!(prompt));
            if let Some(fmt) = body.get("output_format").and_then(Value::as_str) {
                req.insert("output_format".into(), json!(fmt));
            }
            if let Some(img) = body.get("image").filter(|v| !v.is_null()) {
                req.insert("image".into(), img.clone());
            }
            Ok((base, headers, Value::Object(req)))
        }
        _ => {
            // OpenAI & OpenAI-compatible image providers (openai, minimax, openrouter, recraft,
            // vercel-ai-gateway, xai, sensenova, sensenova-intl, venice, tokenrouter, etc.)
            let img_cfg = provider_media_config(provider, "imageConfig");
            if let Some(cfg_headers) = img_cfg
                .as_ref()
                .and_then(|c| c.get("headers"))
                .and_then(Value::as_object)
            {
                for (k, v) in cfg_headers {
                    if let Some(s) = v.as_str() {
                        headers.push((k.clone(), s.to_string()));
                    }
                }
            }
            let base = if registry::is_openai_compatible(provider) {
                creds
                    .psd_str("baseUrl")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .to_string()
            } else if let Some(u) = img_cfg
                .as_ref()
                .and_then(|c| c.get("baseUrl"))
                .and_then(Value::as_str)
            {
                u.trim_end_matches('/').to_string()
            } else if let Some(t) = registry::transport(provider) {
                t.base_url
                    .as_deref()
                    .or_else(|| t.base_urls.first().map(String::as_str))
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/responses")
                    .to_string()
            } else {
                "https://api.openai.com/v1".to_string()
            };
            let is_edit = body.get("_edit") == Some(&Value::Bool(true));
            let url = if is_edit {
                if base.ends_with("/images/edits") {
                    base
                } else if let Some(prefix) = base.strip_suffix("/images/generations") {
                    format!("{prefix}/images/edits")
                } else {
                    format!("{base}/images/edits")
                }
            } else if base.ends_with("/images/generations") {
                base
            } else {
                format!("{base}/images/generations")
            };
            if !tok.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {tok}")));
            }

            let mut full = Map::new();
            full.insert("model".into(), json!(model));
            full.insert("prompt".into(), json!(prompt));
            full.insert(
                "n".into(),
                json!(body.get("n").and_then(Value::as_u64).unwrap_or(1)),
            );
            full.insert(
                "size".into(),
                json!(body
                    .get("size")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("1024x1024")),
            );
            for opt_key in [
                "quality",
                "style",
                "response_format",
                "output_format",
                "background",
            ] {
                if let Some(v) = body
                    .get(opt_key)
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if opt_key == "response_format" && v == "binary" {
                        continue;
                    }
                    full.insert(opt_key.into(), json!(v));
                }
            }
            let body_fields: Option<Vec<String>> = img_cfg
                .as_ref()
                .and_then(|c| c.get("bodyFields"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                });
            if let Some(ref fields) = body_fields {
                for extra_field in ["output_format", "watermark", "prompt_extend"] {
                    if fields.iter().any(|f| f == extra_field) {
                        if let Some(v) = body.get(extra_field).filter(|v| !v.is_null()) {
                            full.insert(extra_field.into(), v.clone());
                        }
                    }
                }
                let mut filtered = Map::new();
                for f in fields {
                    if let Some(v) = full.get(f) {
                        filtered.insert(f.clone(), v.clone());
                    }
                }
                return Ok((url, headers, Value::Object(filtered)));
            }
            // Preserve extra caller-supplied keys (except internal `_edit`) when no whitelist is declared.
            if let Some(orig) = body.as_object() {
                for (k, v) in orig {
                    if k == "_edit" || k == "model" || full.contains_key(k) {
                        continue;
                    }
                    full.insert(k.clone(), v.clone());
                }
            }
            Ok((url, headers, Value::Object(full)))
        }
    }
}

fn normalize_cloudflare_image_value(val: &Value) -> Value {
    if val.get("created").is_some() && val.get("data").is_some_and(Value::is_array) {
        return val.clone();
    }
    let result = val.get("result").unwrap_or(val);
    if let Some(responses) = result.get("responses").and_then(Value::as_array) {
        if let Some(found) = responses
            .iter()
            .find(|item| item.get("success").and_then(Value::as_bool) != Some(false))
            .and_then(|item| item.get("result"))
        {
            return normalize_cloudflare_image_value(found);
        }
    }
    let candidate = result
        .as_str()
        .or_else(|| result.get("image").and_then(Value::as_str))
        .or_else(|| result.pointer("/data/0/b64_json").and_then(Value::as_str))
        .or_else(|| result.pointer("/data/0/url").and_then(Value::as_str));
    let created = chrono::Utc::now().timestamp();
    if let Some(s) = candidate.filter(|s| !s.is_empty()) {
        let lower = s.to_ascii_lowercase();
        let item = if lower.starts_with("http://") || lower.starts_with("https://") {
            json!({ "url": s })
        } else if let Some((_, b64)) = s.split_once(";base64,") {
            json!({ "b64_json": b64 })
        } else {
            json!({ "b64_json": s })
        };
        return json!({ "created": created, "data": [item] });
    }
    json!({ "created": created, "data": [] })
}

fn normalize_image_response(provider: &str, raw: Value) -> Value {
    if raw.get("data").is_some_and(Value::is_array) {
        return raw;
    }
    let created = chrono::Utc::now().timestamp();
    let mut items = Vec::new();
    match provider {
        "gemini" | "google_ai_studio" | "antigravity" => {
            if let Some(preds) = raw.get("predictions").and_then(Value::as_array) {
                for p in preds {
                    if let Some(b64) = p.get("bytesBase64Encoded").and_then(Value::as_str) {
                        items.push(json!({ "b64_json": b64 }));
                    }
                }
            }
            let cands = raw
                .get("candidates")
                .or_else(|| raw.pointer("/response/candidates"))
                .and_then(Value::as_array);
            if let Some(cands) = cands {
                for c in cands {
                    if let Some(parts) = c
                        .get("content")
                        .and_then(|ct| ct.get("parts"))
                        .and_then(Value::as_array)
                    {
                        for part in parts {
                            if let Some(b64) = part
                                .get("inlineData")
                                .and_then(|d| d.get("data"))
                                .and_then(Value::as_str)
                            {
                                items.push(json!({ "b64_json": b64 }));
                            }
                        }
                    }
                }
            }
        }
        "sdwebui" | "sd-webui" => {
            if let Some(imgs) = raw.get("images").and_then(Value::as_array) {
                for img in imgs {
                    if let Some(b64) = img.as_str() {
                        items.push(json!({ "b64_json": b64 }));
                    }
                }
            }
        }
        "bfl" | "black-forest-labs" => {
            if let Some(sample) = raw.pointer("/result/sample").and_then(Value::as_str) {
                items.push(json!({ "url": sample }));
            }
        }
        "fal" | "fal-ai" => {
            if let Some(imgs) = raw.get("images").and_then(Value::as_array) {
                for img in imgs {
                    if let Some(u) = img
                        .get("url")
                        .and_then(Value::as_str)
                        .or_else(|| img.as_str())
                    {
                        items.push(json!({ "url": u }));
                    }
                }
            } else if let Some(u) = raw
                .pointer("/image/url")
                .or_else(|| raw.get("image"))
                .and_then(Value::as_str)
            {
                items.push(json!({ "url": u }));
            }
        }
        "runwayml" => {
            if let Some(outputs) = raw.get("output").and_then(Value::as_array) {
                for out in outputs {
                    if let Some(u) = out.as_str() {
                        items.push(json!({ "url": u }));
                    }
                }
            }
        }
        "nanobanana" => {
            if let Some(u) = raw
                .pointer("/response/resultImageUrl")
                .or_else(|| raw.pointer("/response/originImageUrl"))
                .and_then(Value::as_str)
            {
                items.push(json!({ "url": u }));
            }
        }
        "cloudflare" | "cloudflare-ai" => {
            return normalize_cloudflare_image_value(&raw);
        }
        "stability" | "stability-ai" => {
            if let Some(b64) = raw.get("image").and_then(Value::as_str) {
                items.push(json!({ "b64_json": b64 }));
            }
        }
        "topaz" => {
            if let Some(u) = raw.get("url").and_then(Value::as_str) {
                items.push(json!({ "url": u }));
            } else if let Some(b64) = raw.get("image").and_then(Value::as_str) {
                items.push(json!({ "b64_json": b64 }));
            }
        }
        _ => {}
    }
    if items.is_empty() {
        raw
    } else {
        json!({ "created": created, "data": items })
    }
}

pub(crate) fn apply_refreshed_media_creds(creds: &mut Credentials, r: &RefreshedCredentials) {
    if let Some(at) = &r.access_token {
        creds.access_token = Some(at.clone());
    }
    if let Some(rt) = &r.refresh_token {
        creds.refresh_token = Some(rt.clone());
    }
    if let Some(ct) = &r.copilot_token {
        creds.copilot_token = Some(ct.clone());
        creds
            .provider_specific_data
            .insert("copilotToken".into(), json!(ct.expose()));
    }
    if let Some(exp) = &r.copilot_token_expires_at {
        creds
            .provider_specific_data
            .insert("copilotTokenExpiresAt".into(), json!(exp));
    }
    if let Some(ak) = &r.api_key {
        creds.api_key = Some(ak.clone());
    }
    for (k, v) in &r.psd_updates {
        creds.provider_specific_data.insert(k.clone(), v.clone());
    }
    if let Some(secs) = r.expires_in {
        let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
        creds.expires_at = Some(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    }
}

/// Optional raw multipart payload carried from `/v1/images/edits` for OpenAI-compatible forwarding.
#[derive(Clone)]
pub struct RawMultipartImageEdit {
    pub content_type: String,
    pub boundary: String,
    pub bytes: Vec<u8>,
}

fn is_openai_style_image_provider(provider: &str) -> bool {
    !matches!(
        provider,
        "gemini"
            | "google_ai_studio"
            | "antigravity"
            | "codex"
            | "stability"
            | "stability-ai"
            | "bfl"
            | "black-forest-labs"
            | "fal"
            | "fal-ai"
            | "nanobanana"
            | "topaz"
            | "huggingface"
            | "hf"
            | "cloudflare"
            | "cloudflare-ai"
            | "sdwebui"
            | "sd-webui"
            | "comfyui"
            | "runwayml"
            | "chatgpt-web"
            | "uc-web"
            | "veoaifree-web"
            | "gemini-web"
            | "grok-web"
            | "muse-web"
    )
}

fn build_openai_image_edit_multipart(model: &str, body: &Value) -> Option<(String, Vec<u8>)> {
    let imgs = collect_reference_images(body);
    let mut decoded_imgs: Vec<(String, Vec<u8>)> = Vec::new();
    for img in &imgs {
        let (mime, b64) = resolve_inline_image_part(img)?;
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .ok()?;
        decoded_imgs.push((mime, raw));
    }
    if decoded_imgs.is_empty() {
        return None;
    }
    let boundary = format!("----9rImgEdit{}", uuid::Uuid::new_v4().simple());
    let mut out = Vec::new();
    let push_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
                .as_bytes(),
        );
    };

    push_field(&mut out, "model", model);
    if let Some(prompt) = body.get("prompt").and_then(Value::as_str) {
        push_field(&mut out, "prompt", prompt);
    }
    for key in [
        "size",
        "quality",
        "response_format",
        "output_format",
        "background",
        "user",
    ] {
        if let Some(val) = body
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            push_field(&mut out, key, val);
        }
    }
    if let Some(n) = body.get("n").and_then(Value::as_u64) {
        push_field(&mut out, "n", &n.to_string());
    }
    let field_name = if decoded_imgs.len() > 1 {
        "image[]"
    } else {
        "image"
    };
    for (idx, (mime, bytes)) in decoded_imgs.iter().enumerate() {
        let ext = if mime.contains("jpeg") || mime.contains("jpg") {
            "jpg"
        } else if mime.contains("webp") {
            "webp"
        } else {
            "png"
        };
        out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{field_name}\"; filename=\"image_{idx}.{ext}\"\r\nContent-Type: {mime}\r\n\r\n"
            )
            .as_bytes(),
        );
        out.extend_from_slice(bytes);
        out.extend_from_slice(b"\r\n");
    }
    if let Some((mime, b64)) = body
        .get("mask")
        .or_else(|| body.get("mask_image"))
        .and_then(resolve_inline_image_part)
    {
        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&b64) {
            out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            out.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"mask\"; filename=\"mask.png\"\r\nContent-Type: {mime}\r\n\r\n"
                )
                .as_bytes(),
            );
            out.extend_from_slice(&raw);
            out.extend_from_slice(b"\r\n");
        }
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Some((format!("multipart/form-data; boundary={boundary}"), out))
}

async fn finalize_image_output(
    state: &AppState,
    mut normalized: Value,
    body: &Value,
    binary_output: bool,
    extra_binary_headers: &[(String, String)],
) -> Response {
    let wants_b64 = body.get("response_format").and_then(Value::as_str) == Some("b64_json");
    if wants_b64 {
        if let Some(arr) = normalized.get_mut("data").and_then(Value::as_array_mut) {
            for item in arr.iter_mut() {
                let has_b64 = item
                    .get("b64_json")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if !has_b64 {
                    if let Some(u) = item.get("url").and_then(Value::as_str).map(str::to_string) {
                        if let Ok(b64) = url_to_base64(state, &u).await {
                            if let Some(obj) = item.as_object_mut() {
                                obj.insert("b64_json".into(), json!(b64));
                                obj.remove("url");
                            }
                        }
                    }
                }
            }
        }
    }

    if binary_output {
        let first = normalized
            .get("data")
            .and_then(Value::as_array)
            .and_then(|a| a.first());
        let mut b64_opt = first
            .and_then(|d| d.get("b64_json"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if b64_opt.is_none() {
            if let Some(u) = first.and_then(|d| d.get("url")).and_then(Value::as_str) {
                b64_opt = url_to_base64(state, u).await.ok();
            }
        }
        if let Some(b64) = b64_opt {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                let fmt = body
                    .get("output_format")
                    .and_then(Value::as_str)
                    .unwrap_or("png")
                    .to_ascii_lowercase();
                let (mime, ext) = match fmt.as_str() {
                    "jpeg" | "jpg" => ("image/jpeg", "jpg"),
                    "webp" => ("image/webp", "webp"),
                    _ => ("image/png", "png"),
                };
                let mut resp = Response::new(Body::from(decoded));
                *resp.status_mut() = StatusCode::OK;
                resp.headers_mut()
                    .insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
                if let Ok(hv) = HeaderValue::from_str(&format!("inline; filename=\"image.{ext}\""))
                {
                    resp.headers_mut().insert(header::CONTENT_DISPOSITION, hv);
                }
                resp.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    HeaderValue::from_static("*"),
                );
                for (k, v) in extra_binary_headers {
                    if let (Ok(hn), Ok(hv)) = (
                        header::HeaderName::from_bytes(k.as_bytes()),
                        HeaderValue::from_str(v),
                    ) {
                        resp.headers_mut().insert(hn, hv);
                    }
                }
                return resp;
            }
        }
    }

    json_response(
        200,
        &normalized,
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

async fn execute_antigravity_image(
    state: &AppState,
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<Value, (u16, String)> {
    let prompt_raw = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| (400u16, "Missing required field: prompt".to_string()))?;

    let is_image_model = {
        let lower = model.to_ascii_lowercase();
        lower.contains("image") || lower.contains("imagen")
    };
    let mut target_model = if is_image_model {
        model.to_string()
    } else {
        "gemini-3.1-flash-image".to_string()
    };

    let ratio = body
        .get("aspect_ratio")
        .and_then(Value::as_str)
        .filter(|s| {
            let mut it = s.split(':');
            matches!(
                (it.next(), it.next(), it.next()),
                (Some(a), Some(b), None)
                    if !a.is_empty()
                        && a.len() <= 2
                        && !b.is_empty()
                        && b.len() <= 2
                        && a.chars().all(|c| c.is_ascii_digit())
                        && b.chars().all(|c| c.is_ascii_digit())
            )
        })
        .map(str::to_string)
        .or_else(|| {
            body.get("size")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| size_to_aspect_ratio(Some(s)).to_string())
        });
    if let Some(r) = ratio {
        let suffix = r.replace(':', "x");
        if !target_model.contains(&suffix) {
            target_model = format!("{target_model}-{suffix}");
        }
    }

    let prompt = match body
        .get("negative_prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(neg) => format!("{prompt_raw}\n\nNegative prompt: {neg}"),
        None => prompt_raw.to_string(),
    };

    let mut parts = Vec::new();
    for img in collect_reference_images(body).into_iter().take(10) {
        if let Some((mime, b64)) = resolve_inline_image_part_async(state, &img).await {
            parts.push(json!({ "inlineData": { "mimeType": mime, "data": b64 } }));
        }
    }
    parts.push(json!({ "text": prompt }));
    let chat_body = json!({
        "contents": [{ "role": "user", "parts": parts }],
        "generationConfig": { "responseModalities": ["IMAGE"] }
    });

    let exec = DefaultExecutor::new("antigravity");
    let res = exec
        .execute(
            &state.http,
            &state.config,
            ExecuteRequest {
                model: &target_model,
                body: chat_body,
                stream: false,
                credentials: creds,
                provider_overrides: None,
            },
        )
        .await
        .map_err(|e| match e {
            ExecutorError::UpstreamStatus { status, message } => (status, message),
            ExecutorError::Timeout(msg) => (504, msg),
            other => (502, other.to_string()),
        })?;
    let status = res.response.status().as_u16();
    let bytes = res.response.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    let raw: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    Ok(normalize_image_response("antigravity", raw))
}

/// Multi-provider `POST /v1/images/generations` with combo expansion, account rotation,
/// 401/403 refresh & DB persistence, async polling, `url_to_base64`, and usage tracking.
pub async fn handle_images_generations_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    dispatch_image_request_multi(state, headers, query, body, None, "/v1/images/generations").await
}

/// Multi-provider `POST /v1/images/edits` accepting parsed JSON (or converted multipart) with reference images.
pub async fn handle_images_edits_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    mut body: Value,
    raw_multipart: Option<RawMultipartImageEdit>,
) -> Response {
    if let Some(obj) = body.as_object_mut() {
        obj.insert("_edit".into(), json!(true));
    }
    dispatch_image_request_multi(
        state,
        headers,
        query,
        body,
        raw_multipart,
        "/v1/images/edits",
    )
    .await
}

async fn dispatch_image_request_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body: Value,
    raw_multipart: Option<RawMultipartImageEdit>,
    endpoint: &'static str,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(headers, query);
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(ref key) = api_key else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let model_str = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if model_str.is_empty() {
        return error_response(400, "Missing model", &[]);
    }
    if body
        .get("prompt")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty())
    {
        return error_response(400, "Missing required field: prompt", &[]);
    }
    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
        if let Ok(Some(denied)) = ctx.enforce(&state.db, &model_str).await {
            return denied;
        }
    }

    let preferred_conn = headers
        .get("x-connection-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let wants_stream = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| s.contains("text/event-stream"));
    let binary_output = parse_query_param(query, "response_format").as_deref() == Some("binary")
        || body.get("response_format").and_then(Value::as_str) == Some("binary");

    // Combo expansion (`src/sse/handlers/imageGeneration.js:76-92`)
    if let Ok(Some(combo_models)) = get_combo_models(&state.db, &model_str).await {
        let (strategy, sticky_limit) = resolve_combo_strategy(&settings, &model_str);
        return handle_combo_chat(
            &state.combo_rotation,
            &model_str,
            &combo_models,
            &strategy,
            sticky_limit,
            |target_model| {
                let b = body.clone();
                let mp = raw_multipart.clone();
                let pref = preferred_conn.clone();
                let ak = api_key.clone();
                async move {
                    handle_single_model_image(
                        state,
                        &b,
                        &target_model,
                        mp.as_ref(),
                        pref.as_deref(),
                        wants_stream,
                        binary_output,
                        ak.as_deref(),
                        endpoint,
                    )
                    .await
                }
            },
        )
        .await;
    }

    handle_single_model_image(
        state,
        &body,
        &model_str,
        raw_multipart.as_ref(),
        preferred_conn.as_deref(),
        wants_stream,
        binary_output,
        api_key.as_deref(),
        endpoint,
    )
    .await
}

#[allow(clippy::too_many_arguments)] // Mirrors handleSingleModelImage parameters cleanly
async fn handle_single_model_image(
    state: &AppState,
    body: &Value,
    model_str: &str,
    raw_multipart: Option<&RawMultipartImageEdit>,
    preferred_conn: Option<&str>,
    wants_stream: bool,
    binary_output: bool,
    api_key: Option<&str>,
    endpoint: &'static str,
) -> Response {
    let info = match get_model_info(&state.db, model_str).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;
    let is_edit = body.get("_edit") == Some(&Value::Bool(true));

    // Browser-gated / TLS-fingerprint-gated web providers
    if matches!(provider.as_str(), "gemini-web" | "grok-web" | "muse-web") {
        let reason = if provider == "grok-web" {
            "Provider 'grok-web' image generation requires wreq-js TLS ClientHello impersonation, which is not available in the pure-HTTP Rust runtime."
        } else {
            "Browser-driven web image generation for this provider requires headless Chromium/Playwright automation, which is not available in the pure-HTTP Rust runtime."
        };
        return error_response(501, reason, &[]);
    }

    // No-auth providers (`sdwebui`, `comfyui`, `veoaifree-web`)
    if NO_AUTH_IMAGE_PROVIDERS.contains(&provider.as_str()) {
        if provider == "veoaifree-web" {
            let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("");
            let size = body.get("size").and_then(Value::as_str);
            return match execute_veoaifree_web_media_with_size(
                &state.http,
                &Credentials::default(),
                &model,
                prompt,
                "image",
                size,
            )
            .await
            {
                Ok(val) => {
                    record_media_usage(
                        state,
                        &provider,
                        &model,
                        None,
                        api_key,
                        endpoint,
                        Map::new(),
                        0.0,
                    )
                    .await;
                    finalize_image_output(state, val, body, binary_output, &[]).await
                }
                Err(ExecutorError::UpstreamStatus { status, message }) => {
                    error_response(status, &message, &[])
                }
                Err(ExecutorError::Timeout(msg)) => error_response(504, &msg, &[]),
                Err(e) => error_response(502, &e.to_string(), &[]),
            };
        }
        let creds = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &HashSet::new(), Some(&model))
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            _ => Credentials::default(),
        };
        let (url, hdrs, req_body) = match build_image_request(&provider, &model, body, &creds) {
            Ok(r) => r,
            Err(msg) => return error_response(400, &msg, &[]),
        };
        let client = match state.http.client_for(&url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };
        let mut req = client
            .post(&url)
            .body(serde_json::to_vec(&req_body).unwrap_or_default());
        for (k, v) in &hdrs {
            req = req.header(k.as_str(), v.as_str());
        }
        return match tokio::time::timeout(state.config.fetch_connect_timeout, req.send()).await {
            Ok(Ok(up)) => {
                let st = up.status().as_u16();
                let bytes = up.bytes().await.unwrap_or_default();
                if !(200..300).contains(&st) {
                    return error_response(st, &String::from_utf8_lossy(&bytes), &[]);
                }
                let raw: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let norm = normalize_image_response(&provider, raw);
                record_media_usage(
                    state,
                    &provider,
                    &model,
                    None,
                    api_key,
                    endpoint,
                    Map::new(),
                    0.0,
                )
                .await;
                finalize_image_output(state, norm, body, binary_output, &[]).await
            }
            Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
            Err(_) => error_response(504, "Image generation timed out", &[]),
        };
    }

    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err = None;

    loop {
        let mut creds = if let Some(cid) = preferred_conn {
            if excluded.contains(cid) {
                return error_response(
                    last_status.unwrap_or(503),
                    last_err.as_deref().unwrap_or("Pinned account unavailable"),
                    &[],
                );
            }
            match state.db.get_provider_connection_by_id(cid).await {
                Ok(Some(row)) => Credentials::from_connection(&row),
                Ok(None) => return error_response(404, "Pinned connection not found", &[]),
                Err(e) => return error_response(500, &e.to_string(), &[]),
            }
        } else {
            match state
                .credentials
                .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
                .await
            {
                Ok(CredentialLookup::Found(c)) => *c,
                Ok(CredentialLookup::AllRateLimited {
                    retry_after_ms,
                    retry_after_human,
                    last_error: db_err,
                    last_error_code,
                }) => {
                    let msg = last_err.or(db_err).unwrap_or_else(|| {
                        format!("All accounts unavailable ({retry_after_human})")
                    });
                    let st = last_status.or(last_error_code).unwrap_or(503);
                    return unavailable_response(
                        st,
                        &format!("[{provider}/{model}] {msg}"),
                        retry_after_ms,
                        &retry_after_human,
                        &[],
                    );
                }
                Ok(CredentialLookup::None) => {
                    return error_response(
                        last_status.unwrap_or(404),
                        last_err
                            .as_deref()
                            .unwrap_or(&format!("No active credentials for provider: {provider}")),
                        &[],
                    );
                }
                Err(e) => return error_response(500, &e.to_string(), &[]),
            }
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;

        // Entitlement check: ChatGPT Free accounts cannot invoke Codex image_generation tool.
        if provider == "codex"
            && resolve_codex_chatgpt_plan_type(&creds)
                .as_deref()
                .is_some_and(|p| p.eq_ignore_ascii_case("free"))
        {
            if !conn_id.is_empty() {
                excluded.insert(conn_id);
            }
            if last_err.is_none() {
                last_err = Some(
                    "No account entitled to image generation (ChatGPT Free plans are not supported)"
                        .to_string(),
                );
            }
            if last_status.is_none() {
                last_status = Some(403);
            }
            continue;
        }

        // Executor-delegating image adapters: `chatgpt-web`, `uc-web`, `antigravity`
        if matches!(provider.as_str(), "chatgpt-web" | "uc-web" | "antigravity") {
            let prompt = body.get("prompt").and_then(Value::as_str).unwrap_or("");
            let size = body.get("size").and_then(Value::as_str);
            let exec_result: Result<Value, (u16, String)> = match provider.as_str() {
                "chatgpt-web" => execute_chatgpt_web_image(&state.http, &creds, prompt, size)
                    .await
                    .map(
                        |items| json!({ "created": chrono::Utc::now().timestamp(), "data": items }),
                    )
                    .map_err(|e| match e {
                        ExecutorError::UpstreamStatus { status, message } => (status, message),
                        ExecutorError::Timeout(msg) => (504, msg),
                        other => (502, other.to_string()),
                    }),
                "uc-web" => execute_uc_web_media_with_opts(
                    &state.http,
                    &creds,
                    &model,
                    prompt,
                    "image",
                    UcMediaOpts {
                        size,
                        resolution: body.get("resolution").and_then(Value::as_str),
                        ..UcMediaOpts::default()
                    },
                )
                .await
                .map_err(|e| match e {
                    ExecutorError::UpstreamStatus { status, message } => (status, message),
                    ExecutorError::Timeout(msg) => (504, msg),
                    other => (502, other.to_string()),
                }),
                _ => execute_antigravity_image(state, &model, body, &creds).await,
            };

            match exec_result {
                Ok(val) => {
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
                    }
                    record_media_usage(
                        state,
                        &provider,
                        &model,
                        Some(&conn_id),
                        api_key,
                        endpoint,
                        Map::new(),
                        0.0,
                    )
                    .await;
                    return finalize_image_output(state, val, body, binary_output, &[]).await;
                }
                Err((st, msg)) => {
                    if !conn_id.is_empty() && conn_id != "noauth" && preferred_conn.is_none() {
                        let should_fb = mark_account_unavailable(
                            &state.db,
                            &conn_id,
                            st,
                            &msg,
                            Some(&provider),
                            Some(&model),
                            None,
                        )
                        .await
                        .map(|(fb, _)| fb)
                        .unwrap_or(false);
                        if should_fb {
                            excluded.insert(conn_id);
                            last_status = Some(st);
                            last_err = Some(msg);
                            continue;
                        }
                    }
                    return error_response(st, &msg, &[]);
                }
            }
        }

        // Codex native Images API & Responses SSE image_generation (`imageProviders/codex.js`)
        if provider == "codex" {
            let (mut url, mut hdrs, mut req_body, is_native) =
                match build_codex_image_request(&model, body, &creds) {
                    Ok(r) => r,
                    Err(msg) => return error_response(400, &msg, &[]),
                };
            let client = match state.http.client_for(&url, Some(&creds)) {
                Ok(c) => c,
                Err(e) => return error_response(502, &e, &[]),
            };
            let send_codex = |u: &str, h: &[(String, String)], b: &Value| {
                let mut r = client
                    .post(u)
                    .body(serde_json::to_vec(b).unwrap_or_default());
                for (k, v) in h {
                    r = r.header(k.as_str(), v.as_str());
                }
                r.send()
            };
            let mut upstream = match tokio::time::timeout(
                Duration::from_secs(120),
                send_codex(&url, &hdrs, &req_body),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
                Err(_) => return error_response(504, "Codex image request timed out", &[]),
            };
            let init_st = upstream.status().as_u16();
            if init_st == 401 || init_st == 403 {
                let exec = DefaultExecutor::new("codex");
                if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 3).await
                {
                    if refreshed.has_credential_update() {
                        apply_refreshed_media_creds(&mut creds, &refreshed);
                        if !conn_id.is_empty() && conn_id != "noauth" {
                            let _ = persist_refreshed_credentials_to_db(
                                &state.db, &conn_id, &refreshed,
                            )
                            .await;
                        }
                        if let Ok((u2, h2, b2, _)) = build_codex_image_request(&model, body, &creds)
                        {
                            url = u2;
                            hdrs = h2;
                            req_body = b2;
                            if let Ok(Ok(retry)) = tokio::time::timeout(
                                Duration::from_secs(120),
                                send_codex(&url, &hdrs, &req_body),
                            )
                            .await
                            {
                                upstream = retry;
                            }
                        }
                    }
                }
            }

            // Fallback once from `gpt-6-sol` → `gpt-5.6-terra` if rejected by ChatGPT account
            if upstream.status().as_u16() == 400
                && !is_native
                && req_body.get("model").and_then(Value::as_str) == Some(CODEX_IMAGES_MAIN_MODEL)
                && req_body.pointer("/tools/0/model").is_some()
            {
                let err_preview = upstream.text().await.unwrap_or_default();
                if err_preview
                    .to_ascii_lowercase()
                    .contains("model is not supported when using codex")
                {
                    if let Some(obj) = req_body.as_object_mut() {
                        obj.insert("model".into(), json!(CODEX_IMAGES_FALLBACK_MAIN_MODEL));
                    }
                    match tokio::time::timeout(
                        Duration::from_secs(120),
                        send_codex(&url, &hdrs, &req_body),
                    )
                    .await
                    {
                        Ok(Ok(r)) => upstream = r,
                        Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
                        Err(_) => {
                            return error_response(504, "Codex fallback image timed out", &[])
                        }
                    }
                } else {
                    return error_response(400, &err_preview, &[]);
                }
            }

            let status = upstream.status().as_u16();
            let bytes = upstream.bytes().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                let err_str = String::from_utf8_lossy(&bytes).into_owned();
                if !conn_id.is_empty() && preferred_conn.is_none() {
                    let should_fb = mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        status,
                        &err_str,
                        Some("codex"),
                        Some(&model),
                        None,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false);
                    if should_fb {
                        excluded.insert(conn_id);
                        last_status = Some(status);
                        last_err = Some(err_str);
                        continue;
                    }
                }
                return error_response(status, &err_str, &[]);
            }

            if !conn_id.is_empty() && conn_id != "noauth" {
                let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
            }

            let (result_json, partials, usage_tokens) = if is_native {
                let payload: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let data = payload
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !data
                    .iter()
                    .any(|it| it.get("b64_json").is_some() || it.get("url").is_some())
                {
                    let msg = payload
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("Codex Images API returned no image.");
                    return error_response(502, msg, &[]);
                }
                let usage = read_codex_image_usage(payload.get("usage"));
                let mut res = Map::new();
                res.insert(
                    "created".into(),
                    json!(payload
                        .get("created")
                        .and_then(Value::as_i64)
                        .unwrap_or_else(|| chrono::Utc::now().timestamp())),
                );
                res.insert("data".into(), Value::Array(data));
                let tok_map = if let Some((reported, tokens)) = usage {
                    res.insert("usage".into(), reported);
                    Some(tokens)
                } else {
                    None
                };
                (Value::Object(res), Vec::new(), tok_map)
            } else {
                let sse_text = String::from_utf8_lossy(&bytes);
                match parse_codex_image_sse_text(&sse_text) {
                    Ok((b64, parts, usage)) => {
                        let mut res = Map::new();
                        res.insert("created".into(), json!(chrono::Utc::now().timestamp()));
                        res.insert("data".into(), json!([{ "b64_json": b64 }]));
                        let tok_map = if let Some((reported, tokens)) = usage {
                            res.insert("usage".into(), reported);
                            Some(tokens)
                        } else {
                            None
                        };
                        (Value::Object(res), parts, tok_map)
                    }
                    Err(msg) => return error_response(502, &msg, &[]),
                }
            };

            if let Some(ref toks) = usage_tokens {
                record_media_usage(
                    state,
                    "codex",
                    &model,
                    Some(&conn_id),
                    api_key,
                    endpoint,
                    toks.clone(),
                    0.0,
                )
                .await;
            } else {
                record_media_usage(
                    state,
                    "codex",
                    &model,
                    Some(&conn_id),
                    api_key,
                    endpoint,
                    Map::new(),
                    0.0,
                )
                .await;
            }

            if wants_stream {
                let mut sse_out = String::new();
                for (idx, pb64) in partials {
                    sse_out.push_str(&format!(
                        "event: partial_image\ndata: {}\n\n",
                        json!({ "b64_json": pb64, "index": idx })
                    ));
                }
                sse_out.push_str(&format!("event: done\ndata: {}\n\n", result_json));
                let mut resp = Response::new(Body::from(sse_out));
                *resp.status_mut() = StatusCode::OK;
                resp.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                resp.headers_mut().insert(
                    header::CACHE_CONTROL,
                    HeaderValue::from_static("no-cache, no-transform"),
                );
                resp.headers_mut().insert(
                    header::ACCESS_CONTROL_ALLOW_ORIGIN,
                    HeaderValue::from_static("*"),
                );
                return resp;
            }

            let mut bin_hdrs = Vec::new();
            if let Some(ref toks) = usage_tokens {
                if let Some(pt) = toks.get("prompt_tokens").and_then(Value::as_i64) {
                    bin_hdrs.push(("X-Usage-Prompt-Tokens".to_string(), pt.to_string()));
                }
                if let Some(ct) = toks.get("completion_tokens").and_then(Value::as_i64) {
                    bin_hdrs.push(("X-Usage-Completion-Tokens".to_string(), ct.to_string()));
                }
                if let Some(tt) = toks.get("total_tokens").and_then(Value::as_i64) {
                    bin_hdrs.push(("X-Usage-Total-Tokens".to_string(), tt.to_string()));
                }
                if !bin_hdrs.is_empty() {
                    let expose = bin_hdrs
                        .iter()
                        .map(|(k, _)| k.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    bin_hdrs.push(("Access-Control-Expose-Headers".to_string(), expose));
                }
            }
            return finalize_image_output(state, result_json, body, binary_output, &bin_hdrs).await;
        }

        // Standard / polling / multipart HTTP image adapters
        let (url, hdrs, mut req_body) = match build_image_request(&provider, &model, body, &creds) {
            Ok(r) => r,
            Err(msg) => return error_response(400, &msg, &[]),
        };

        // Resolve remote reference image URLs for Gemini generateContent edits/variations
        if matches!(provider.as_str(), "gemini" | "google_ai_studio")
            && !model.to_ascii_lowercase().contains("imagen")
        {
            let mut extra_parts: Vec<Value> = Vec::new();
            for img in collect_reference_images(body) {
                if resolve_inline_image_part(&img).is_none() {
                    if let Some((mime, b64)) = resolve_inline_image_part_async(state, &img).await {
                        extra_parts
                            .push(json!({ "inlineData": { "mimeType": mime, "data": b64 } }));
                    }
                }
            }
            if !extra_parts.is_empty() {
                if let Some(parts) = req_body
                    .pointer_mut("/contents/0/parts")
                    .and_then(Value::as_array_mut)
                {
                    for (idx, p) in extra_parts.into_iter().enumerate() {
                        parts.insert(idx, p);
                    }
                }
            }
        }

        // Resolve remote image/mask URLs for Cloudflare non-multipart models
        if matches!(provider.as_str(), "cloudflare" | "cloudflare-ai")
            && !CLOUDFLARE_MULTIPART_IMAGE_MODELS.contains(&model.as_str())
            && req_body.get("image_b64").is_none()
        {
            if let Some(img_val) = body.get("image") {
                if let Some((_, b64)) = resolve_inline_image_part_async(state, img_val).await {
                    if let Some(obj) = req_body.as_object_mut() {
                        obj.insert("image_b64".into(), json!(b64));
                        if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                            obj.insert("image".into(), json!(raw));
                        }
                    }
                }
            }
        }

        let client = match state.http.client_for(&url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };

        // Determine multipart payload for Stability AI v2beta, Cloudflare Flux-2, or OpenAI edits
        let multipart_payload: Option<(String, Vec<u8>)> =
            if matches!(provider.as_str(), "stability" | "stability-ai") {
                match build_stability_multipart(&model, body) {
                    Ok(mp) => Some(mp),
                    Err(msg) => return error_response(400, &msg, &[]),
                }
            } else if matches!(provider.as_str(), "cloudflare" | "cloudflare-ai")
                && CLOUDFLARE_MULTIPART_IMAGE_MODELS.contains(&model.as_str())
            {
                match build_cloudflare_flux2_multipart(body) {
                    Ok(mp) => Some(mp),
                    Err(msg) => return error_response(400, &msg, &[]),
                }
            } else if is_edit && is_openai_style_image_provider(&provider) {
                if let Some(raw_mp) = raw_multipart {
                    let rewritten = crate::handlers::media::replace_multipart_field_pub(
                        &raw_mp.bytes,
                        &raw_mp.boundary,
                        "model",
                        &model,
                    )
                    .unwrap_or_else(|| raw_mp.bytes.clone());
                    Some((raw_mp.content_type.clone(), rewritten))
                } else {
                    build_openai_image_edit_multipart(&model, body)
                }
            } else {
                None
            };

        let send_call = |h_list: &[(String, String)], target: &str| {
            let mut r = client.post(target);
            if let Some((ref ct, ref mp_bytes)) = multipart_payload {
                for (k, v) in h_list {
                    if !k.eq_ignore_ascii_case("content-type") {
                        r = r.header(k.as_str(), v.as_str());
                    }
                }
                r = r.header("Content-Type", ct.as_str()).body(mp_bytes.clone());
            } else {
                for (k, v) in h_list {
                    r = r.header(k.as_str(), v.as_str());
                }
                r = r.body(serde_json::to_vec(&req_body).unwrap_or_default());
            }
            r.send()
        };

        let mut upstream =
            match tokio::time::timeout(state.config.fetch_connect_timeout, send_call(&hdrs, &url))
                .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
                Err(_) => return error_response(504, "Image generation timed out", &[]),
            };

        let init_st = upstream.status().as_u16();
        let exec = DefaultExecutor::new(&provider);
        if !exec.no_auth && (init_st == 401 || init_st == 403) {
            if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 3).await {
                if refreshed.has_credential_update() {
                    apply_refreshed_media_creds(&mut creds, &refreshed);
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn_id, &refreshed)
                                .await;
                    }
                    if let Ok((u2, h2, _)) = build_image_request(&provider, &model, body, &creds) {
                        if let Ok(Ok(retry)) = tokio::time::timeout(
                            state.config.fetch_connect_timeout,
                            send_call(&h2, &u2),
                        )
                        .await
                        {
                            upstream = retry;
                        }
                    }
                }
            }
        }

        let status = upstream.status().as_u16();
        let ct = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_ascii_lowercase();
        let bytes = upstream.bytes().await.unwrap_or_default();

        if (200..300).contains(&status) {
            if !conn_id.is_empty() && conn_id != "noauth" {
                let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
            }
            // Binary image directly from HuggingFace / Cloudflare / Topaz
            if ct.starts_with("image/") {
                record_media_usage(
                    state,
                    &provider,
                    &model,
                    Some(&conn_id),
                    api_key,
                    endpoint,
                    Map::new(),
                    0.0,
                )
                .await;
                if binary_output {
                    let mut resp = Response::new(Body::from(bytes));
                    *resp.status_mut() = StatusCode::OK;
                    if let Ok(hv) = HeaderValue::from_str(&ct) {
                        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
                    }
                    resp.headers_mut().insert(
                        header::ACCESS_CONTROL_ALLOW_ORIGIN,
                        HeaderValue::from_static("*"),
                    );
                    return resp;
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return json_response(
                    200,
                    &json!({ "created": chrono::Utc::now().timestamp(), "data": [{ "b64_json": b64 }] }),
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                );
            }

            let submit_json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            let tok = creds.token().unwrap_or("");

            // Async task submission + polling for BFL, Fal.ai, Runway ML, NanoBanana
            let parsed_json: Value = match provider.as_str() {
                "bfl" | "black-forest-labs" => {
                    match poll_bfl_image(&client, &submit_json, tok).await {
                        Ok(v) => v,
                        Err(msg) => return error_response(502, &msg, &[]),
                    }
                }
                "fal" | "fal-ai" => {
                    match poll_fal_image(&client, &submit_json, &format!("Key {tok}")).await {
                        Ok(v) => v,
                        Err(msg) => return error_response(502, &msg, &[]),
                    }
                }
                "runwayml" => {
                    let base = provider_media_config("runwayml", "imageConfig")
                        .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_else(|| "https://api.dev.runwayml.com/v1".to_string());
                    match poll_runway_image(&client, &base, &submit_json, &format!("Bearer {tok}"))
                        .await
                    {
                        Ok(v) => v,
                        Err(msg) => return error_response(502, &msg, &[]),
                    }
                }
                "nanobanana" => {
                    let poll_base = provider_media_config("nanobanana", "imageConfig")
                        .and_then(|c| c.get("pollUrl").and_then(Value::as_str).map(str::to_string))
                        .unwrap_or_else(|| {
                            "https://api.nanobananaapi.ai/api/v1/nanobanana/record-info".to_string()
                        });
                    let auth_opt = if tok.is_empty() {
                        None
                    } else {
                        Some(format!("Bearer {tok}"))
                    };
                    match poll_nanobanana_image(
                        &client,
                        &poll_base,
                        &submit_json,
                        auth_opt.as_deref(),
                    )
                    .await
                    {
                        Ok(v) => v,
                        Err(msg) => return error_response(502, &msg, &[]),
                    }
                }
                "huggingface" | "hf" => {
                    // Fal-ai router paths return JSON { images: [{ url }] } where url may be data URI or HTTPS
                    let imgs = submit_json
                        .get("images")
                        .and_then(Value::as_array)
                        .cloned()
                        .or_else(|| submit_json.get("image").map(|v| vec![v.clone()]))
                        .unwrap_or_default();
                    let mut out_items = Vec::new();
                    for img in imgs {
                        let u = img
                            .as_str()
                            .or_else(|| img.get("url").and_then(Value::as_str))
                            .unwrap_or("");
                        if let Some((_, b64)) = u.split_once(";base64,") {
                            out_items.push(json!({ "b64_json": b64 }));
                        } else if u.starts_with("http://") || u.starts_with("https://") {
                            if let Ok(b64) = url_to_base64(state, u).await {
                                out_items.push(json!({ "b64_json": b64 }));
                            } else {
                                out_items.push(json!({ "url": u }));
                            }
                        }
                    }
                    if out_items.is_empty() {
                        return error_response(502, "HuggingFace: provider returned no image", &[]);
                    }
                    json!({ "created": chrono::Utc::now().timestamp(), "data": out_items })
                }
                _ => submit_json,
            };

            let normalized = normalize_image_response(&provider, parsed_json);
            let usage_map = read_codex_image_usage(normalized.get("usage"))
                .map(|(_, m)| m)
                .unwrap_or_default();
            record_media_usage(
                state,
                &provider,
                &model,
                Some(&conn_id),
                api_key,
                endpoint,
                usage_map,
                0.0,
            )
            .await;
            return finalize_image_output(state, normalized, body, binary_output, &[]).await;
        }

        let err_str = String::from_utf8_lossy(&bytes).into_owned();
        if !conn_id.is_empty() && conn_id != "noauth" && preferred_conn.is_none() {
            let should_fb = mark_account_unavailable(
                &state.db,
                &conn_id,
                status,
                &err_str,
                Some(&provider),
                Some(&model),
                None,
            )
            .await
            .map(|(fb, _)| fb)
            .unwrap_or(false);
            if should_fb {
                excluded.insert(conn_id);
                last_status = Some(status);
                last_err = Some(err_str);
                continue;
            }
        }
        return error_response(status, &err_str, &[]);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Multi-Provider TTS (`POST /v1/audio/speech`) + Voices Catalog APIs
// ─────────────────────────────────────────────────────────────────────────────

const EDGE_TTS_TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const EDGE_TTS_SEC_MS_GEC_VERSION: &str = "1-130.0.2849.68";
const NO_AUTH_TTS_PROVIDERS: &[&str] = &[
    "google-tts",
    "edge-tts",
    "local-device",
    "coqui",
    "tortoise",
];

/// Compute Microsoft Edge ReadAloud `Sec-MS-GEC` SHA-256 token for a given Unix timestamp.
/// Quantizes to 5-minute (300s) Windows FILETIME windows (`100ns` ticks since 1601-01-01).
pub fn generate_sec_ms_gec(unix_secs: i64) -> String {
    const WIN_EPOCH_OFFSET_SECS: i64 = 11_644_473_600;
    let clamped = unix_secs.saturating_add(WIN_EPOCH_OFFSET_SECS).max(0) as u64;
    let rounded = clamped - (clamped % 300);
    let ticks = rounded.saturating_mul(10_000_000);
    let input = format!("{ticks}{EDGE_TTS_TRUSTED_CLIENT_TOKEN}");
    hex::encode_upper(Sha256::digest(input.as_bytes()))
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Build an Edge TTS SSML `<speak>` document with XML-escaped input text.
pub fn build_edge_tts_ssml(
    text: &str,
    voice: &str,
    rate: &str,
    pitch: &str,
    volume: &str,
) -> String {
    let voice_name = if voice.trim().is_empty() {
        "en-US-AriaNeural"
    } else {
        voice.trim()
    };
    let mut parts = voice_name.split('-');
    let lang = match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => format!("{a}-{b}"),
        _ => "en-US".to_string(),
    };
    let escaped_text = xml_escape(text);
    let escaped_voice = xml_escape(voice_name);
    let escaped_rate = xml_escape(rate);
    let escaped_pitch = xml_escape(pitch);
    let escaped_vol = xml_escape(volume);
    format!(
        "<speak version='1.0' xmlns='http://www.w3.org/2001/10/synthesis' xml:lang='{lang}'>\
         <voice name='{escaped_voice}'>\
         <prosody pitch='{escaped_pitch}' rate='{escaped_rate}' volume='{escaped_vol}'>{escaped_text}</prosody>\
         </voice></speak>"
    )
}

/// Split text into chunks of at most `max_chars` characters for Google Translate TTS,
/// preferring sentence boundaries, then commas/semicolons, then word boundaries.
pub fn split_google_tts_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(1);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut remaining = trimmed;

    while !remaining.is_empty() {
        let char_count = remaining.chars().count();
        if char_count <= limit {
            chunks.push(remaining.to_string());
            break;
        }
        let byte_limit = remaining
            .char_indices()
            .nth(limit)
            .map(|(i, _)| i)
            .unwrap_or(remaining.len());
        let window = remaining.get(..byte_limit).unwrap_or(remaining);

        // 1. Sentence boundary
        let split_at = window
            .rfind(['.', '!', '?', '\n', '。', '！', '？'])
            .map(|i| {
                let ch_len = window
                    .get(i..)
                    .and_then(|s| s.chars().next())
                    .map(char::len_utf8)
                    .unwrap_or(1);
                i + ch_len
            })
            .filter(|&pos| pos > 0)
            // 2. Clause boundary
            .or_else(|| {
                window
                    .rfind([',', ';', ':', '、', '，', '；'])
                    .map(|i| {
                        let ch_len = window
                            .get(i..)
                            .and_then(|s| s.chars().next())
                            .map(char::len_utf8)
                            .unwrap_or(1);
                        i + ch_len
                    })
                    .filter(|&pos| pos > 0)
            })
            // 3. Word boundary
            .or_else(|| window.rfind(char::is_whitespace).filter(|&pos| pos > 0))
            // 4. Hard UTF-8 char boundary
            .unwrap_or(byte_limit);

        let head = remaining.get(..split_at).unwrap_or(window).trim();
        if !head.is_empty() {
            chunks.push(head.to_string());
        }
        remaining = remaining.get(split_at..).unwrap_or("").trim_start();
    }
    chunks
}

/// Check MiniMax `base_resp` / `baseResp` envelope for non-zero status codes.
pub fn check_minimax_base_resp(data: &Value) -> Result<(), String> {
    let base_resp = data
        .get("base_resp")
        .or_else(|| data.get("baseResp"))
        .and_then(Value::as_object);
    let Some(br) = base_resp else {
        return Ok(());
    };
    let status_code = br
        .get("status_code")
        .or_else(|| br.get("statusCode"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if status_code != 0 {
        let msg = br
            .get("status_msg")
            .or_else(|| br.get("statusMsg"))
            .and_then(Value::as_str)
            .or_else(|| data.get("message").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .unwrap_or("MiniMax TTS upstream error");
        return Err(format!("MiniMax error ({status_code}): {msg}"));
    }
    Ok(())
}

/// Parse base64 PCM16 audio chunks from an OpenRouter `/chat/completions` SSE stream
/// (`modalities: ["text", "audio"]`).
pub fn parse_openrouter_audio_sse_pcm(sse_text: &str) -> Result<Vec<u8>, String> {
    let mut pcm = Vec::new();
    for line in sse_text.lines() {
        let trimmed = line.trim();
        let Some(payload) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if let Some(err_msg) = v.pointer("/error/message").and_then(Value::as_str) {
            return Err(err_msg.to_string());
        }
        let audio_b64 = v
            .pointer("/choices/0/delta/audio/data")
            .or_else(|| v.pointer("/choices/0/message/audio/data"))
            .and_then(Value::as_str);
        if let Some(b64) = audio_b64.filter(|s| !s.is_empty()) {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) {
                pcm.extend_from_slice(&decoded);
            }
        }
    }
    if pcm.is_empty() {
        return Err("OpenRouter audio stream returned no PCM audio chunks".to_string());
    }
    Ok(pcm)
}

async fn synthesize_edge_tts_ws(
    text: &str,
    voice: &str,
    rate: &str,
    pitch: &str,
    volume: &str,
) -> Result<Vec<u8>, String> {
    let conn_id = uuid::Uuid::new_v4().simple().to_string();
    let req_id = uuid::Uuid::new_v4().simple().to_string();
    let sec_ms_gec = generate_sec_ms_gec(chrono::Utc::now().timestamp());
    let ws_url = format!(
        "wss://speech.platform.bing.com/consumer/speech/synthesize/readaloud/edge/v1\
         ?TrustedClientToken={EDGE_TTS_TRUSTED_CLIENT_TOKEN}\
         &Sec-MS-GEC={sec_ms_gec}\
         &Sec-MS-GEC-Version={EDGE_TTS_SEC_MS_GEC_VERSION}\
         &ConnectionId={conn_id}"
    );
    let headers = [
        ("User-Agent", EDGE_TTS_UA),
        (
            "Origin",
            "chrome-extension://jdiccldimpdaibmpdkjnbmckianbfold",
        ),
        ("Pragma", "no-cache"),
        ("Cache-Control", "no-cache"),
    ];
    let mut ws = WsTlsClient::connect(&ws_url, &headers, Duration::from_secs(15)).await?;

    let ts =
        chrono::Utc::now().format("%a %b %d %Y %H:%M:%S GMT+0000 (Coordinated Universal Time)");
    let config_msg = format!(
        "X-Timestamp:{ts}\r\n\
         Content-Type:application/json; charset=utf-8\r\n\
         Path:speech.config\r\n\r\n\
         {{\"context\":{{\"synthesis\":{{\"audio\":{{\"metadataoptions\":{{\"sentenceBoundaryEnabled\":\"false\",\"wordBoundaryEnabled\":\"false\"}},\"outputFormat\":\"audio-24khz-48kbitrate-mono-mp3\"}}}}}}}}\r\n"
    );
    ws.send_text(&config_msg).await?;

    let ssml = build_edge_tts_ssml(text, voice, rate, pitch, volume);
    let ssml_msg = format!(
        "X-RequestId:{req_id}\r\n\
         Content-Type:application/ssml+xml\r\n\
         X-Timestamp:{ts}Z\r\n\
         Path:ssml\r\n\r\n\
         {ssml}"
    );
    ws.send_text(&ssml_msg).await?;

    let mut audio = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        let msg = tokio::time::timeout(rem, ws.recv_message())
            .await
            .map_err(|_| "Edge TTS WebSocket timed out".to_string())??;
        match msg {
            WsMessage::Text(txt) => {
                if txt.contains("Path:turn.end") {
                    break;
                }
            }
            WsMessage::Binary(bin) => {
                if bin.len() >= 2 {
                    let hdr_len = usize::from(u16::from_be_bytes([
                        *bin.first().unwrap_or(&0),
                        *bin.get(1).unwrap_or(&0),
                    ]));
                    let body_start = 2usize.saturating_add(hdr_len);
                    if let Some(hdr_bytes) = bin.get(2..body_start) {
                        let hdr_str = String::from_utf8_lossy(hdr_bytes);
                        if hdr_str.contains("Path:audio") {
                            if let Some(payload) = bin.get(body_start..) {
                                audio.extend_from_slice(payload);
                            }
                        }
                    }
                }
            }
            WsMessage::Close(_, _) => break,
        }
    }
    let _ = ws.send_close(1000).await;
    if audio.len() < 128 {
        return Err("Edge TTS WebSocket returned empty audio".to_string());
    }
    Ok(audio)
}

async fn synthesize_bing_translator_http_fallback(
    state: &AppState,
    text: &str,
    voice: &str,
) -> Result<Vec<u8>, String> {
    let client = state
        .http
        .client_for("https://www.bing.com/translator", None)?;
    let page = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get("https://www.bing.com/translator")
            .header("User-Agent", EDGE_TTS_UA)
            .header("Accept-Language", "en-US,en;q=0.9")
            .send(),
    )
    .await
    .map_err(|_| "Bing translator fetch timed out".to_string())?
    .map_err(|e| format!("Bing translator fetch failed: {e}"))?;
    if !page.status().is_success() {
        return Err(format!("Bing translator HTTP {}", page.status().as_u16()));
    }
    let cookies: Vec<String> = page
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next().map(str::to_string))
        .collect();
    let cookie_hdr = cookies.join("; ");
    let html = page.text().await.unwrap_or_default();
    let marker = "params_AbusePreventionHelper";
    let start = html
        .find(marker)
        .ok_or_else(|| "Failed to parse Bing TTS token".to_string())?;
    let bracket_start = html
        .get(start..)
        .and_then(|s| s.find('['))
        .map(|i| start + i + 1)
        .ok_or_else(|| "Failed to locate Bing token array".to_string())?;
    let bracket_end = html
        .get(bracket_start..)
        .and_then(|s| s.find(']'))
        .map(|i| bracket_start + i)
        .ok_or_else(|| "Failed to parse Bing token array".to_string())?;
    let fields: Vec<&str> = html
        .get(bracket_start..bracket_end)
        .unwrap_or("")
        .split(',')
        .collect();
    let key = fields
        .first()
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing Bing key".to_string())?;
    let tok = fields
        .get(1)
        .map(|s| s.trim().trim_matches('"'))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing Bing token".to_string())?;

    let mut parts = voice.split('-');
    let xml_lang = match (parts.next(), parts.next()) {
        (Some(a), Some(b)) => format!("{a}-{b}"),
        _ => "en-US".to_string(),
    };
    let gender = if voice.to_ascii_lowercase().contains("male") {
        "Male"
    } else {
        "Female"
    };
    let ssml = format!(
        "<speak version='1.0' xml:lang='{xml_lang}'><voice xml:lang='{xml_lang}' xml:gender='{gender}' name='{}'><prosody rate='0.00%'>{}</prosody></voice></speak>",
        xml_escape(voice),
        xml_escape(text)
    );
    let form = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("ssml", &ssml)
        .append_pair("token", tok)
        .append_pair("key", key)
        .finish();
    let mut req = client
        .post("https://www.bing.com/tfettts?isVertical=1&&IG=1&IID=translator.5023&SFX=1")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("Accept", "*/*")
        .header("Origin", "https://www.bing.com")
        .header("Referer", "https://www.bing.com/translator")
        .header("User-Agent", EDGE_TTS_UA)
        .body(form);
    if !cookie_hdr.is_empty() {
        req = req.header("Cookie", cookie_hdr);
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .map_err(|_| "Bing TTS request timed out".to_string())?
        .map_err(|e| format!("Bing TTS request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Bing TTS failed: HTTP {}", resp.status().as_u16()));
    }
    let bytes = resp.bytes().await.unwrap_or_default();
    if bytes.len() < 128 {
        return Err("Bing TTS returned empty audio".to_string());
    }
    Ok(bytes.to_vec())
}

async fn synthesize_local_device_tts(
    text: String,
    voice: Option<String>,
) -> Result<(Vec<u8>, &'static str), String> {
    tokio::task::spawn_blocking(move || {
        let dir = std::env::temp_dir().join(format!("9r-tts-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;
        let res = (|| -> Result<(Vec<u8>, &'static str), String> {
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let wav_path = dir.join("out.wav");
                let txt_path = dir.join("input.txt");
                std::fs::write(&txt_path, text.as_bytes())
                    .map_err(|e| format!("Failed to write TTS text file: {e}"))?;
                let voice_name = voice
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "default" && *s != "alloy")
                    .unwrap_or("");
                let script = "Add-Type -AssemblyName System.Speech; \
                     $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; \
                     if ($env:NR_TTS_VOICE) { try { $s.SelectVoice($env:NR_TTS_VOICE) } catch {} }; \
                     $s.SetOutputToWaveFile($env:NR_TTS_OUT); \
                     $txt = [System.IO.File]::ReadAllText($env:NR_TTS_IN, [System.Text.Encoding]::UTF8); \
                     $s.Speak($txt); \
                     $s.Dispose();";
                let out = std::process::Command::new("powershell.exe")
                    .creation_flags(CREATE_NO_WINDOW)
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-WindowStyle",
                        "Hidden",
                        "-Command",
                        script,
                    ])
                    .env("NR_TTS_IN", &txt_path)
                    .env("NR_TTS_OUT", &wav_path)
                    .env("NR_TTS_VOICE", voice_name)
                    .output()
                    .map_err(|e| format!("Windows SpeechSynthesizer spawn failed: {e}"))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    return Err(format!(
                        "Windows SpeechSynthesizer failed: {}",
                        stderr.trim()
                    ));
                }
                let bytes = std::fs::read(&wav_path)
                    .map_err(|e| format!("Failed to read synthesized WAV: {e}"))?;
                if bytes.len() < 44 {
                    return Err("Windows SpeechSynthesizer produced empty audio".to_string());
                }
                Ok((bytes, "wav"))
            }
            #[cfg(target_os = "macos")]
            {
                let aiff_path = dir.join("out.aiff");
                let mp3_path = dir.join("out.mp3");
                let mut cmd = std::process::Command::new("say");
                if let Some(v) = voice
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "default" && *s != "alloy")
                {
                    cmd.args(["-v", v]);
                }
                cmd.arg("-o").arg(&aiff_path).arg(&text);
                let out = cmd
                    .output()
                    .map_err(|e| format!("macOS `say` failed to start: {e}"))?;
                if !out.status.success() {
                    return Err(format!(
                        "macOS `say` failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                // Try ffmpeg to transcode AIFF → MP3 (matches localDevice.js); fall back to AIFF if ffmpeg absent.
                let ff_ok = std::process::Command::new("ffmpeg")
                    .args(["-y", "-i"])
                    .arg(&aiff_path)
                    .args(["-codec:a", "libmp3lame", "-qscale:a", "4"])
                    .arg(&mp3_path)
                    .output()
                    .is_ok_and(|o| o.status.success());
                if ff_ok {
                    if let Ok(bytes) = std::fs::read(&mp3_path) {
                        if bytes.len() >= 128 {
                            return Ok((bytes, "mpeg"));
                        }
                    }
                }
                let bytes = std::fs::read(&aiff_path)
                    .map_err(|e| format!("Failed to read synthesized AIFF: {e}"))?;
                Ok((bytes, "aiff"))
            }
            #[cfg(all(unix, not(target_os = "macos")))]
            {
                let wav_path = dir.join("out.wav");
                let voice_arg = voice
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "default" && *s != "alloy");
                let mut last_err = String::from("espeak-ng/espeak not installed");
                for bin in ["espeak-ng", "espeak"] {
                    let mut cmd = std::process::Command::new(bin);
                    if let Some(v) = voice_arg {
                        cmd.args(["-v", v]);
                    }
                    cmd.arg("-w").arg(&wav_path).arg(&text);
                    match cmd.output() {
                        Ok(out) if out.status.success() => {
                            let bytes = std::fs::read(&wav_path)
                                .map_err(|e| format!("Failed to read espeak WAV: {e}"))?;
                            if bytes.len() >= 44 {
                                return Ok((bytes, "wav"));
                            }
                            last_err = format!("{bin} produced empty audio");
                        }
                        Ok(out) => {
                            last_err = format!(
                                "{bin} failed: {}",
                                String::from_utf8_lossy(&out.stderr).trim()
                            );
                        }
                        Err(e) => {
                            last_err = format!("{bin}: {e}");
                        }
                    }
                }
                Err(last_err)
            }
        })();
        let _ = std::fs::remove_dir_all(&dir);
        res
    })
    .await
    .map_err(|e| format!("Local TTS task failed: {e}"))?
}

async fn synthesize_google_tts_chunked(
    state: &AppState,
    input: &str,
    lang: &str,
) -> Result<Vec<u8>, (u16, String)> {
    let chunks = split_google_tts_chunks(input, 200);
    if chunks.is_empty() {
        return Err((400, "Missing required field: input".to_string()));
    }
    let client = state
        .http
        .client_for("https://translate.google.com/translate_tts", None)
        .map_err(|e| (502, e))?;
    let mut combined = Vec::new();
    let encoded_lang: String = url::form_urlencoded::byte_serialize(lang.as_bytes()).collect();
    for chunk in chunks {
        let q: String = url::form_urlencoded::byte_serialize(chunk.as_bytes()).collect();
        let url = format!(
            "https://translate.google.com/translate_tts?ie=UTF-8&tl={encoded_lang}&client=tw-ob&q={q}"
        );
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .get(&url)
                .header("User-Agent", EDGE_TTS_UA)
                .header("Referer", "https://translate.google.com/")
                .send(),
        )
        .await
        .map_err(|_| (504, "Google TTS timed out".to_string()))?
        .map_err(|e| (502, format!("Google TTS request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err((
                resp.status().as_u16(),
                format!("Google TTS failed: HTTP {}", resp.status().as_u16()),
            ));
        }
        let bytes = resp.bytes().await.unwrap_or_default();
        combined.extend_from_slice(&bytes);
    }
    if combined.is_empty() {
        return Err((502, "Google TTS returned empty audio".to_string()));
    }
    Ok(combined)
}

async fn synthesize_ollama_local_tts(
    state: &AppState,
    input: &str,
    model: &str,
    creds: Option<&Credentials>,
    response_format: &str,
) -> Result<(Vec<u8>, &'static str), (u16, String)> {
    let raw_host = creds
        .and_then(|c| c.psd_str("baseUrl"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("OLLAMA_HOST")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "http://localhost:11434".to_string());
    let host = raw_host
        .trim_end_matches('/')
        .trim_end_matches("/v1/audio/speech")
        .trim_end_matches("/v1");

    let parts: Vec<&str> = model.split('/').filter(|s| !s.is_empty()).collect();
    let (mut tts_model, voice) = match parts.as_slice() {
        [] => ("phonon:multilingual".to_string(), "default".to_string()),
        [only] if only.starts_with("phonon") => ((*only).to_string(), "default".to_string()),
        [only] => ("phonon:multilingual".to_string(), (*only).to_string()),
        [first, rest @ ..] => ((*first).to_string(), rest.join("/")),
    };
    let upstream_fmt = if response_format == "pcm" {
        "pcm"
    } else {
        "wav"
    };
    let out_fmt: &'static str = if upstream_fmt == "pcm" { "pcm" } else { "wav" };
    let endpoint = format!("{host}/v1/audio/speech");
    let client = state
        .http
        .client_for(&endpoint, creds)
        .map_err(|e| (502, e))?;
    let tok = creds.and_then(|c| c.token()).unwrap_or("");

    let send_ollama = |m: &str, v: &str| {
        let mut req = client
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .json(&json!({
                "model": m,
                "input": input,
                "voice": v,
                "response_format": upstream_fmt,
            }));
        if !tok.is_empty() {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        req.send()
    };

    let mut resp = tokio::time::timeout(
        state.config.fetch_connect_timeout,
        send_ollama(&tts_model, &voice),
    )
    .await
    .map_err(|_| (504, format!("Ollama TTS timed out at {host}")))?
    .map_err(|e| {
        (
            502,
            format!("Cannot connect to Ollama at {host} ({e}). Ensure Ollama is running."),
        )
    })?;

    if resp.status().as_u16() == 404 && tts_model.starts_with("phonon") {
        let mut alt_model: Option<String> = None;
        if let Ok(Ok(tags_resp)) = tokio::time::timeout(
            Duration::from_secs(5),
            client.get(format!("{host}/api/tags")).send(),
        )
        .await
        {
            if tags_resp.status().is_success() {
                if let Ok(data) = tags_resp.json::<Value>().await {
                    if let Some(arr) = data.get("models").and_then(Value::as_array) {
                        alt_model = arr
                            .iter()
                            .filter_map(|m| {
                                m.get("name")
                                    .or_else(|| m.get("model"))
                                    .and_then(Value::as_str)
                            })
                            .find(|m| m.starts_with("phonon") && *m != tts_model)
                            .map(str::to_string);
                    }
                }
            }
        }
        if alt_model.is_none() {
            alt_model = match tts_model.as_str() {
                "phonon" => Some("phonon:multilingual".to_string()),
                "phonon:multilingual" => Some("phonon:latest".to_string()),
                _ => None,
            };
        }
        if let Some(alt) = alt_model {
            if let Ok(Ok(r2)) = tokio::time::timeout(
                state.config.fetch_connect_timeout,
                send_ollama(&alt, &voice),
            )
            .await
            {
                tts_model = alt;
                resp = r2;
            }
        }
    }

    if resp.status().as_u16() == 400 && voice != "default" {
        let st = resp.status().as_u16();
        let err_bytes = resp.bytes().await.unwrap_or_default();
        let err_txt = String::from_utf8_lossy(&err_bytes);
        if err_txt.contains("voice") && err_txt.contains("not found") {
            let r3 = tokio::time::timeout(
                state.config.fetch_connect_timeout,
                send_ollama(&tts_model, "default"),
            )
            .await
            .map_err(|_| (504, "Ollama TTS retry timed out".to_string()))?
            .map_err(|e| (502, e.to_string()))?;
            if r3.status().is_success() {
                let bytes = r3.bytes().await.unwrap_or_default();
                return Ok((bytes.to_vec(), out_fmt));
            }
            return Err((
                r3.status().as_u16(),
                r3.text()
                    .await
                    .unwrap_or_else(|_| "Ollama TTS failed".into()),
            ));
        }
        return Err((st, err_txt.into_owned()));
    }

    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    Ok((bytes.to_vec(), out_fmt))
}

async fn synthesize_aws_polly_tts(
    state: &AppState,
    input: &str,
    model: &str,
    voice: &str,
    response_format: &str,
    creds: &Credentials,
) -> Result<(Vec<u8>, &'static str), (u16, String)> {
    let raw_key = creds.api_key_str().or_else(|| creds.token()).unwrap_or("");
    let (access_key_id, secret_access_key) = if let Some(ak) =
        creds.psd_str("accessKeyId").filter(|s| !s.is_empty())
    {
        (ak.to_string(), raw_key.to_string())
    } else if let Some((ak, sk)) = raw_key.split_once(':') {
        (ak.trim().to_string(), sk.trim().to_string())
    } else {
        return Err((
                400,
                "AWS Polly requires providerSpecificData.accessKeyId and apiKey (secret access key), or 'accessKeyId:secretAccessKey'".to_string(),
            ));
    };
    if access_key_id.is_empty() || secret_access_key.is_empty() {
        return Err((400, "AWS Polly credentials are incomplete".to_string()));
    }
    let region = creds
        .psd_str("region")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1");
    let session_token = creds.psd_str("sessionToken");

    let known = vec![
        "standard".to_string(),
        "neural".to_string(),
        "long-form".to_string(),
        "generative".to_string(),
    ];
    let (engine_raw, parsed_voice) = parse_model_voice(model, "neural", "Joanna", &known);
    let engine = if known.iter().any(|k| k == &engine_raw) {
        engine_raw
    } else {
        "neural".to_string()
    };
    let voice_id = if !voice.is_empty() && voice != "alloy" {
        voice.to_string()
    } else if !parsed_voice.is_empty() && !known.iter().any(|k| k == &parsed_voice) {
        parsed_voice
    } else {
        "Joanna".to_string()
    };
    let (polly_fmt, out_mime): (&str, &'static str) = match response_format {
        "ogg" | "opus" => ("ogg_vorbis", "ogg"),
        "pcm" => ("pcm", "pcm"),
        _ => ("mp3", "mpeg"),
    };

    let host = format!("polly.{region}.amazonaws.com");
    let url = format!("https://{host}/v1/speech");
    let payload_bytes = serde_json::to_vec(&json!({
        "Engine": engine,
        "OutputFormat": polly_fmt,
        "Text": input,
        "VoiceId": voice_id,
    }))
    .unwrap_or_default();

    let signed_headers = sign_aws_sigv4(
        "POST",
        &host,
        "/v1/speech",
        "",
        "application/json",
        &payload_bytes,
        region,
        "polly",
        &access_key_id,
        &secret_access_key,
        session_token,
        chrono::Utc::now(),
    )
    .map_err(|e| (500, e))?;

    let client = state
        .http
        .client_for(&url, Some(creds))
        .map_err(|e| (502, e))?;
    let mut req = client.post(&url).body(payload_bytes);
    for (k, v) in &signed_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = tokio::time::timeout(state.config.fetch_connect_timeout, req.send())
        .await
        .map_err(|_| (504, "AWS Polly timed out".to_string()))?
        .map_err(|e| (502, format!("AWS Polly request failed: {e}")))?;
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    Ok((bytes.to_vec(), out_mime))
}

async fn synthesize_openrouter_tts(
    state: &AppState,
    input: &str,
    model: &str,
    voice: &str,
    response_format: &str,
    creds: &Credentials,
) -> Result<(Vec<u8>, &'static str), (u16, String)> {
    let tok = creds.token().unwrap_or("");
    if tok.is_empty() {
        return Err((401, "No OpenRouter API key configured".to_string()));
    }
    let tts_cfg = provider_media_config("openrouter", "ttsConfig");
    let default_model = tts_cfg
        .as_ref()
        .and_then(|c| c.get("defaultModel").and_then(Value::as_str))
        .unwrap_or("openai/gpt-4o-mini-tts");

    let segs: Vec<&str> = model.split('/').filter(|s| !s.is_empty()).collect();
    let (model_id, parsed_voice) = match segs.as_slice() {
        [] => (default_model.to_string(), String::new()),
        [only] => (default_model.to_string(), (*only).to_string()),
        [a, b] => (format!("{a}/{b}"), String::new()),
        [a, b, rest @ ..] => (format!("{a}/{b}"), rest.join("/")),
    };
    let effective_voice = if !parsed_voice.is_empty() {
        parsed_voice
    } else if !voice.is_empty() {
        voice.to_string()
    } else {
        "alloy".to_string()
    };

    let mut base_headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Authorization".to_string(), format!("Bearer {tok}")),
        (
            "HTTP-Referer".to_string(),
            "https://endpoint-proxy.local".to_string(),
        ),
        ("X-Title".to_string(), "Endpoint Proxy".to_string()),
    ];
    if let Some(hdrs) = tts_cfg
        .as_ref()
        .and_then(|c| c.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in hdrs {
            if let Some(s) = v.as_str() {
                if !base_headers
                    .iter()
                    .any(|(ek, _)| ek.eq_ignore_ascii_case(k))
                {
                    base_headers.push((k.clone(), s.to_string()));
                }
            }
        }
    }

    let run_chat_audio_sse = || async {
        let chat_url = "https://openrouter.ai/api/v1/chat/completions";
        let client = state
            .http
            .client_for(chat_url, Some(creds))
            .map_err(|e| (502u16, e))?;
        let payload = json!({
            "model": model_id,
            "modalities": ["text", "audio"],
            "audio": { "voice": effective_voice, "format": "pcm16" },
            "stream": true,
            "messages": [
                { "role": "system", "content": "Read the user's text aloud verbatim without commentary." },
                { "role": "user", "content": input }
            ]
        });
        let mut req = client
            .post(chat_url)
            .body(serde_json::to_vec(&payload).unwrap_or_default());
        for (k, v) in &base_headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = tokio::time::timeout(Duration::from_secs(60), req.send())
            .await
            .map_err(|_| (504u16, "OpenRouter audio SSE timed out".to_string()))?
            .map_err(|e| (502u16, e.to_string()))?;
        let status = resp.status().as_u16();
        let raw = resp.text().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            return Err((status, raw));
        }
        let pcm = parse_openrouter_audio_sse_pcm(&raw).map_err(|e| (502u16, e))?;
        Ok((pcm_to_wav(&pcm, 24_000, 1, 16), "wav"))
    };

    // Audio chat-completions models (e.g. openai/gpt-audio, openai/gpt-4o-audio-preview) use SSE PCM→WAV directly.
    if model_id.to_ascii_lowercase().contains("audio") {
        return run_chat_audio_sse().await;
    }

    // Speech endpoint (`https://openrouter.ai/api/v1/audio/speech`) matching `ttsProviders/openrouter.js`
    let speech_url = tts_cfg
        .as_ref()
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
        .unwrap_or("https://openrouter.ai/api/v1/audio/speech");
    let fmt = if response_format == "json" {
        "mp3"
    } else {
        response_format
    };
    let client = state
        .http
        .client_for(speech_url, Some(creds))
        .map_err(|e| (502, e))?;
    let payload = json!({
        "model": model_id,
        "input": input,
        "voice": effective_voice,
        "response_format": fmt,
    });
    let mut req = client
        .post(speech_url)
        .body(serde_json::to_vec(&payload).unwrap_or_default());
    for (k, v) in &base_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = tokio::time::timeout(state.config.fetch_connect_timeout, req.send())
        .await
        .map_err(|_| (504, "OpenRouter TTS timed out".to_string()))?
        .map_err(|e| (502, e.to_string()))?;
    let status = resp.status().as_u16();
    if status == 404 || status == 405 {
        return run_chat_audio_sse().await;
    }
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    let out_fmt = if ct.contains("wav") {
        "wav"
    } else if ct.contains("ogg") {
        "ogg"
    } else if ct.contains("pcm") {
        "pcm"
    } else {
        "mpeg"
    };
    Ok((bytes.to_vec(), out_fmt))
}

#[allow(clippy::too_many_arguments)] // Mirrors handleSingleModelTts dispatch arguments
async fn synthesize_xai_tts(
    state: &AppState,
    input: &str,
    model: &str,
    voice: &str,
    language: &str,
    response_format: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    let tok = creds.api_key_str().or_else(|| creds.token()).unwrap_or("");
    if tok.is_empty() {
        return Err((
            401,
            "A Grok API key is required for speech synthesis".to_string(),
        ));
    }
    let cfg = provider_media_config("xai", "ttsConfig");
    let base_url = cfg
        .as_ref()
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
        .unwrap_or("https://api.x.ai/v1/tts");
    let default_model = cfg
        .as_ref()
        .and_then(|c| c.get("defaultModel").and_then(Value::as_str))
        .unwrap_or("grok-tts");
    let default_voice = cfg
        .as_ref()
        .and_then(|c| c.get("defaultVoice").and_then(Value::as_str))
        .unwrap_or("eve");

    let (_, parsed_voice) = parse_model_voice(
        model,
        default_model,
        default_voice,
        &[default_model.to_string()],
    );
    let effective_voice = body
        .get("voice_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if !voice.is_empty() && voice != "alloy" {
                Some(voice)
            } else {
                None
            }
        })
        .unwrap_or(if parsed_voice.is_empty() {
            default_voice
        } else {
            parsed_voice.as_str()
        });

    let codec = body
        .pointer("/output_format/codec")
        .and_then(Value::as_str)
        .unwrap_or(if response_format == "json" {
            "mp3"
        } else {
            response_format
        });
    let audio_mime = match codec {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "pcm" => "audio/pcm",
        "mulaw" | "ulaw" => "audio/basic",
        "alaw" => "audio/alaw",
        _ => {
            return Err((400, "Unsupported Grok speech output format".to_string()));
        }
    };

    let mut out_fmt_obj = body
        .get("output_format")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    out_fmt_obj.insert("codec".into(), json!(codec));

    let mut payload = Map::new();
    payload.insert("text".into(), json!(input));
    payload.insert("voice_id".into(), json!(effective_voice));
    payload.insert(
        "language".into(),
        json!(if language.is_empty() {
            "auto"
        } else {
            language
        }),
    );
    payload.insert("output_format".into(), Value::Object(out_fmt_obj));
    for opt in [
        "speed",
        "optimize_streaming_latency",
        "text_normalization",
        "with_timestamps",
        "replace",
    ] {
        if let Some(v) = body.get(opt).filter(|v| !v.is_null()) {
            payload.insert(opt.into(), v.clone());
        }
    }

    let client = state
        .http
        .no_redirect_client_for(base_url, Some(creds))
        .map_err(|e| (502, e))?;
    let resp = tokio::time::timeout(
        state.config.fetch_connect_timeout,
        client
            .post(base_url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {tok}"))
            .body(serde_json::to_vec(&Value::Object(payload)).unwrap_or_default())
            .send(),
    )
    .await
    .map_err(|_| (504, "Grok speech synthesis timed out".to_string()))?
    .map_err(|e| (502, e.to_string()))?;

    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let msg = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|j| {
                j.pointer("/error/message")
                    .or_else(|| j.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "Grok speech synthesis failed".to_string());
        return Err((status, msg));
    }

    let with_timestamps = body.get("with_timestamps").and_then(Value::as_bool) == Some(true);
    if response_format == "json" && !with_timestamps {
        return Ok(format_tts_output(bytes.to_vec(), codec, "json"));
    }
    let mut out = Response::new(Body::from(bytes));
    *out.status_mut() = StatusCode::OK;
    let ct = if with_timestamps {
        "application/json"
    } else {
        audio_mime
    };
    out.headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(ct));
    out.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    Ok(out)
}

/// Multi-provider `POST /v1/audio/speech` supporting combo expansion, multi-account fallback,
/// 401 OAuth refresh retry, Edge TTS WS, Local Device OS TTS, AWS Polly SigV4, Xiaomi MiMo,
/// Ollama Local, OpenRouter SSE PCM→WAV, xAI `/v1/tts`, Google TTS 200-char chunking,
/// MiniMax CN/intl + `base_resp`, PlayHT, Cartesia, Fish Audio, Inworld, Hyperbolic, Nvidia,
/// Coqui, Tortoise, ElevenLabs, Deepgram, Gemini, HuggingFace, OpenAI, and Self-Hosted TTS.
pub async fn handle_audio_speech_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(headers, query);
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(ref key) = api_key else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let input = body
        .get("input")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if input.is_empty() {
        return error_response(400, "Missing required field: input", &[]);
    }
    let model_str = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("openai/tts-1")
        .to_string();
    let response_format = parse_query_param(query, "response_format")
        .or_else(|| {
            body.get("response_format")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "mp3".to_string());

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
        if let Ok(Some(denied)) = ctx.enforce(&state.db, &model_str).await {
            return denied;
        }
    }

    // Combo expansion (`src/sse/handlers/tts.js:52-68`)
    if let Ok(Some(combo_models)) = get_combo_models(&state.db, &model_str).await {
        let (strategy, sticky_limit) = resolve_combo_strategy(&settings, &model_str);
        return handle_combo_chat(
            &state.combo_rotation,
            &model_str,
            &combo_models,
            &strategy,
            sticky_limit,
            |target_model| {
                let b = body.clone();
                let rf = response_format.clone();
                let ak = api_key.clone();
                async move {
                    handle_single_model_tts(state, &b, &target_model, &rf, ak.as_deref()).await
                }
            },
        )
        .await;
    }

    handle_single_model_tts(
        state,
        &body,
        &model_str,
        &response_format,
        api_key.as_deref(),
    )
    .await
}

async fn handle_single_model_tts(
    state: &AppState,
    body: &Value,
    model_str: &str,
    response_format: &str,
    api_key: Option<&str>,
) -> Response {
    let input = body
        .get("input")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let voice = body.get("voice").and_then(Value::as_str).unwrap_or("alloy");
    let language = body.get("language").and_then(Value::as_str).unwrap_or("");
    let style = body.get("style").and_then(Value::as_str).unwrap_or("");

    let info = match get_model_info(&state.db, model_str).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;

    // No-auth TTS engines (`google-tts`, `edge-tts`, `local-device`, `coqui`, `tortoise`)
    if NO_AUTH_TTS_PROVIDERS.contains(&provider.as_str()) {
        match provider.as_str() {
            "google-tts" => {
                let lang = if !language.is_empty() {
                    language
                } else if !model.is_empty() && model != "default" {
                    model.as_str()
                } else {
                    "en"
                };
                return match synthesize_google_tts_chunked(state, input, lang).await {
                    Ok(bytes) => {
                        record_media_usage(
                            state,
                            &provider,
                            &model,
                            None,
                            api_key,
                            "/v1/audio/speech",
                            Map::new(),
                            0.0,
                        )
                        .await;
                        format_tts_output(bytes, "mpeg", response_format)
                    }
                    Err((st, msg)) => error_response(st, &msg, &[]),
                };
            }
            "edge-tts" => {
                let voice_id = if !model.is_empty() && model != "default" {
                    model.as_str()
                } else if !voice.is_empty() && voice != "alloy" {
                    voice
                } else {
                    "en-US-AriaNeural"
                };
                let rate = body.get("rate").and_then(Value::as_str).unwrap_or("+0%");
                let pitch = body.get("pitch").and_then(Value::as_str).unwrap_or("+0Hz");
                let volume = body.get("volume").and_then(Value::as_str).unwrap_or("+0%");
                let res = match synthesize_edge_tts_ws(input, voice_id, rate, pitch, volume).await {
                    Ok(bytes) => Ok(bytes),
                    Err(ws_err) => {
                        tracing::debug!(error = %ws_err, "edge-tts WS failed, trying Bing HTTP fallback");
                        synthesize_bing_translator_http_fallback(state, input, voice_id)
                            .await
                            .map_err(|http_err| format!("{ws_err}; HTTP fallback: {http_err}"))
                    }
                };
                return match res {
                    Ok(bytes) => {
                        record_media_usage(
                            state,
                            &provider,
                            &model,
                            None,
                            api_key,
                            "/v1/audio/speech",
                            Map::new(),
                            0.0,
                        )
                        .await;
                        format_tts_output(bytes, "mpeg", response_format)
                    }
                    Err(msg) => error_response(502, &msg, &[]),
                };
            }
            "local-device" => {
                let voice_opt = if !model.is_empty() && model != "default" {
                    Some(model.clone())
                } else if !voice.is_empty() && voice != "alloy" {
                    Some(voice.to_string())
                } else {
                    None
                };
                return match synthesize_local_device_tts(input.to_string(), voice_opt).await {
                    Ok((bytes, fmt)) => {
                        record_media_usage(
                            state,
                            &provider,
                            &model,
                            None,
                            api_key,
                            "/v1/audio/speech",
                            Map::new(),
                            0.0,
                        )
                        .await;
                        format_tts_output(bytes, fmt, response_format)
                    }
                    Err(msg) => error_response(502, &msg, &[]),
                };
            }
            "coqui" => {
                let base = provider_media_config("coqui", "ttsConfig")
                    .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| "http://localhost:5002/api/tts".to_string());
                let (_, voice_id) = parse_model_voice(&model, "", "", &[]);
                let mut payload = json!({ "text": input });
                if !voice_id.is_empty() && voice_id != model {
                    if let Some(o) = payload.as_object_mut() {
                        o.insert("speaker_id".into(), json!(voice_id));
                    }
                } else if !voice.is_empty() && voice != "alloy" {
                    if let Some(o) = payload.as_object_mut() {
                        o.insert("speaker_id".into(), json!(voice));
                    }
                }
                let client = match state.http.client_for(&base, None) {
                    Ok(c) => c,
                    Err(e) => return error_response(502, &e, &[]),
                };
                return match tokio::time::timeout(
                    state.config.fetch_connect_timeout,
                    client.post(&base).json(&payload).send(),
                )
                .await
                {
                    Ok(Ok(r)) if r.status().is_success() => {
                        let bytes = r.bytes().await.unwrap_or_default();
                        format_tts_output(bytes.to_vec(), "wav", response_format)
                    }
                    Ok(Ok(r)) => error_response(
                        r.status().as_u16(),
                        &r.text().await.unwrap_or_default(),
                        &[],
                    ),
                    Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
                    Err(_) => error_response(504, "Coqui TTS timed out", &[]),
                };
            }
            "tortoise" => {
                let base = provider_media_config("tortoise", "ttsConfig")
                    .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| "http://localhost:5000/api/tts".to_string());
                let v_use = if !voice.is_empty() && voice != "alloy" {
                    voice
                } else {
                    "random"
                };
                let client = match state.http.client_for(&base, None) {
                    Ok(c) => c,
                    Err(e) => return error_response(502, &e, &[]),
                };
                return match tokio::time::timeout(
                    state.config.fetch_connect_timeout,
                    client
                        .post(&base)
                        .json(&json!({ "text": input, "voice": v_use }))
                        .send(),
                )
                .await
                {
                    Ok(Ok(r)) if r.status().is_success() => {
                        let bytes = r.bytes().await.unwrap_or_default();
                        format_tts_output(bytes.to_vec(), "wav", response_format)
                    }
                    Ok(Ok(r)) => error_response(
                        r.status().as_u16(),
                        &r.text().await.unwrap_or_default(),
                        &[],
                    ),
                    Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
                    Err(_) => error_response(504, "Tortoise TTS timed out", &[]),
                };
            }
            _ => {}
        }
    }

    // Credentialed TTS providers — multi-account fallback loop + 401 OAuth refresh retry
    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err: Option<String> = None;

    loop {
        let mut creds = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            Ok(CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                last_error: db_err,
                last_error_code,
            }) => {
                let msg = last_err
                    .or(db_err)
                    .unwrap_or_else(|| format!("All accounts unavailable ({retry_after_human})"));
                let st = last_status.or(last_error_code).unwrap_or(503);
                return unavailable_response(
                    st,
                    &format!("[{provider}/{model}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            Ok(CredentialLookup::None) => {
                if excluded.is_empty() && provider == "ollama-local" {
                    return match synthesize_ollama_local_tts(
                        state,
                        input,
                        &model,
                        None,
                        response_format,
                    )
                    .await
                    {
                        Ok((bytes, fmt)) => {
                            record_media_usage(
                                state,
                                &provider,
                                &model,
                                None,
                                api_key,
                                "/v1/audio/speech",
                                Map::new(),
                                0.0,
                            )
                            .await;
                            format_tts_output(bytes, fmt, response_format)
                        }
                        Err((st, msg)) => error_response(st, &msg, &[]),
                    };
                }
                return error_response(
                    last_status.unwrap_or(404),
                    last_err
                        .as_deref()
                        .unwrap_or(&format!("No active credentials for provider: {provider}")),
                    &[],
                );
            }
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;

        // Specialized async TTS adapters: `ollama-local`, `aws-polly`, `openrouter`, `xai`
        if matches!(
            provider.as_str(),
            "ollama-local" | "aws-polly" | "openrouter" | "xai"
        ) {
            let outcome: Result<Response, (u16, String)> = match provider.as_str() {
                "ollama-local" => {
                    synthesize_ollama_local_tts(state, input, &model, Some(&creds), response_format)
                        .await
                        .map(|(b, f)| format_tts_output(b, f, response_format))
                }
                "aws-polly" => {
                    synthesize_aws_polly_tts(state, input, &model, voice, response_format, &creds)
                        .await
                        .map(|(b, f)| format_tts_output(b, f, response_format))
                }
                "openrouter" => {
                    synthesize_openrouter_tts(state, input, &model, voice, response_format, &creds)
                        .await
                        .map(|(b, f)| format_tts_output(b, f, response_format))
                }
                _ => {
                    synthesize_xai_tts(
                        state,
                        input,
                        &model,
                        voice,
                        language,
                        response_format,
                        body,
                        &creds,
                    )
                    .await
                }
            };
            match outcome {
                Ok(resp) => {
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
                    }
                    record_media_usage(
                        state,
                        &provider,
                        &model,
                        Some(&conn_id),
                        api_key,
                        "/v1/audio/speech",
                        Map::new(),
                        0.0,
                    )
                    .await;
                    return resp;
                }
                Err((st, msg)) => {
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let should_fb = mark_account_unavailable(
                            &state.db,
                            &conn_id,
                            st,
                            &msg,
                            Some(&provider),
                            Some(&model),
                            None,
                        )
                        .await
                        .map(|(fb, _)| fb)
                        .unwrap_or(false);
                        if should_fb {
                            excluded.insert(conn_id);
                            last_status = Some(st);
                            last_err = Some(msg);
                            continue;
                        }
                    }
                    return error_response(st, &msg, &[]);
                }
            }
        }

        // Config-driven & HTTP JSON/binary TTS adapters
        let built = build_tts_http_request(
            &provider,
            &model,
            input,
            voice,
            language,
            style,
            response_format,
            body,
            &creds,
        );
        let (url, hdrs, payload, format_kind) = match built {
            Ok(v) => v,
            Err(msg) => return error_response(400, &msg, &[]),
        };

        let client = match state.http.client_for(&url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };

        let send_tts = |target: &str, h_list: &[(String, String)], p: &Value| {
            let mut req = client
                .post(target)
                .body(serde_json::to_vec(p).unwrap_or_default());
            for (k, v) in h_list {
                req = req.header(k.as_str(), v.as_str());
            }
            req.send()
        };

        let mut resp = match tokio::time::timeout(
            state.config.fetch_connect_timeout,
            send_tts(&url, &hdrs, &payload),
        )
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
            Err(_) => return error_response(504, "TTS upstream timed out", &[]),
        };

        // Single 401/403 OAuth refresh retry persisting refreshed tokens to DB
        let init_st = resp.status().as_u16();
        let exec = DefaultExecutor::new(&provider);
        if !exec.no_auth && (init_st == 401 || init_st == 403) && creds.refresh_token.is_some() {
            if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 3).await {
                if refreshed.has_credential_update() {
                    apply_refreshed_media_creds(&mut creds, &refreshed);
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn_id, &refreshed)
                                .await;
                    }
                    if let Ok((u2, h2, p2, _)) = build_tts_http_request(
                        &provider,
                        &model,
                        input,
                        voice,
                        language,
                        style,
                        response_format,
                        body,
                        &creds,
                    ) {
                        if let Ok(Ok(retry)) = tokio::time::timeout(
                            state.config.fetch_connect_timeout,
                            send_tts(&u2, &h2, &p2),
                        )
                        .await
                        {
                            resp = retry;
                        }
                    }
                }
            }
        }

        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap_or_default();
        if !(200..300).contains(&status) {
            let err_text = String::from_utf8_lossy(&bytes).into_owned();
            // ElevenLabs 400/404/422 are bad voice/model requests: report 400 without cooling down the key.
            let mapped_status = if provider == "elevenlabs" && matches!(status, 400 | 404 | 422) {
                400
            } else {
                status
            };
            if !conn_id.is_empty() && conn_id != "noauth" && mapped_status != 400 {
                let should_fb = mark_account_unavailable(
                    &state.db,
                    &conn_id,
                    mapped_status,
                    &err_text,
                    Some(&provider),
                    Some(&model),
                    None,
                )
                .await
                .map(|(fb, _)| fb)
                .unwrap_or(false);
                if should_fb {
                    excluded.insert(conn_id);
                    last_status = Some(mapped_status);
                    last_err = Some(err_text);
                    continue;
                }
            }
            return error_response(mapped_status, &err_text, &[]);
        }

        let decoded_res: Result<(Vec<u8>, &str), String> = match format_kind {
            "gemini_pcm" => {
                let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let b64 = v
                    .pointer("/candidates/0/content/parts")
                    .and_then(Value::as_array)
                    .and_then(|parts| {
                        parts
                            .iter()
                            .find_map(|p| p.pointer("/inlineData/data").and_then(Value::as_str))
                    })
                    .unwrap_or("");
                if b64.is_empty() {
                    let reason = v
                        .pointer("/candidates/0/finishReason")
                        .or_else(|| v.pointer("/promptFeedback/blockReason"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    Err(format!(
                        "Gemini TTS returned no audio (finishReason: {reason})"
                    ))
                } else {
                    let pcm = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    Ok((pcm_to_wav(&pcm, 24_000, 1, 16), "wav"))
                }
            }
            "minimax_hex" => {
                let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                if let Err(msg) = check_minimax_base_resp(&v) {
                    Err(msg)
                } else {
                    let hex_audio = v
                        .pointer("/data/audio")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("");
                    if hex_audio.is_empty() {
                        Err("MiniMax TTS returned no audio".to_string())
                    } else {
                        hex::decode(hex_audio)
                            .map(|raw| {
                                let fmt = match v
                                    .pointer("/extra_info/audio_format")
                                    .or_else(|| v.pointer("/extraInfo/audioFormat"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("mp3")
                                {
                                    "wav" => "wav",
                                    "pcm" => "pcm",
                                    "flac" => "flac",
                                    _ => "mpeg",
                                };
                                (raw, fmt)
                            })
                            .map_err(|_| "MiniMax TTS returned invalid hex audio".to_string())
                    }
                }
            }
            "xiaomi_mimo_b64" => {
                let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let b64 = v
                    .pointer("/choices/0/message/audio/data")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if b64.is_empty() {
                    let msg = v
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("MiMo TTS returned no audio");
                    Err(msg.to_string())
                } else {
                    let fmt = match v
                        .pointer("/choices/0/message/audio/format")
                        .and_then(Value::as_str)
                        .unwrap_or("wav")
                    {
                        "mp3" => "mpeg",
                        _ => "wav",
                    };
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map(|raw| (raw, fmt))
                        .map_err(|_| "MiMo TTS returned invalid base64 audio".to_string())
                }
            }
            "json_audio_content" => {
                let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                let b64 = v
                    .get("audioContent")
                    .or_else(|| v.get("audio"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if b64.is_empty() {
                    Err(format!("{provider} TTS returned no audio"))
                } else {
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map(|raw| (raw, "mpeg"))
                        .map_err(|_| format!("{provider} TTS returned invalid base64 audio"))
                }
            }
            other => {
                let fmt = other.strip_prefix("binary:").unwrap_or("mpeg");
                Ok((bytes.to_vec(), fmt))
            }
        };

        match decoded_res {
            Ok((audio_bytes, out_fmt)) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
                }
                record_media_usage(
                    state,
                    &provider,
                    &model,
                    Some(&conn_id),
                    api_key,
                    "/v1/audio/speech",
                    Map::new(),
                    0.0,
                )
                .await;
                return format_tts_output(audio_bytes, out_fmt, response_format);
            }
            Err(msg) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let should_fb = mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        502,
                        &msg,
                        Some(&provider),
                        Some(&model),
                        None,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false);
                    if should_fb {
                        excluded.insert(conn_id);
                        last_status = Some(502);
                        last_err = Some(msg);
                        continue;
                    }
                }
                return error_response(502, &msg, &[]);
            }
        }
    }
}

type TtsHttpRequest = (String, Vec<(String, String)>, Value, &'static str);

#[allow(clippy::too_many_arguments)] // Keeps TTS provider builder explicit without wrapper boilerplate
fn build_tts_http_request(
    provider: &str,
    model: &str,
    input: &str,
    voice: &str,
    language: &str,
    style: &str,
    response_format: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<TtsHttpRequest, String> {
    let tok = creds.token().unwrap_or("");
    let tts_cfg = provider_media_config(provider, "ttsConfig");
    let cfg_base = tts_cfg
        .as_ref()
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
        .map(str::to_string);

    match provider {
        "elevenlabs" => {
            let (model_id, voice_id) = if let Some((m, v)) = model.split_once('/') {
                (m.to_string(), v.to_string())
            } else if model.starts_with("eleven_") && !voice.is_empty() && voice != "alloy" {
                (model.to_string(), voice.to_string())
            } else if !model.is_empty() && !model.starts_with("eleven_") {
                ("eleven_flash_v2_5".to_string(), model.to_string())
            } else {
                let vid = if voice.is_empty() || voice == "alloy" {
                    "21m00Tcm4TlvDq8ikWAM"
                } else {
                    voice
                };
                (
                    if model.is_empty() {
                        "eleven_flash_v2_5".to_string()
                    } else {
                        model.to_string()
                    },
                    vid.to_string(),
                )
            };
            let (out_param, out_kind): (&str, &'static str) = match response_format {
                "opus" => ("opus_48000_128", "binary:opus"),
                "wav" => ("wav_24000", "binary:wav"),
                "pcm" => ("pcm_24000", "binary:pcm"),
                _ => ("mp3_44100_128", "binary:mpeg"),
            };
            let encoded_vid: String =
                url::form_urlencoded::byte_serialize(voice_id.as_bytes()).collect();
            let mut payload = Map::new();
            payload.insert("text".into(), json!(input));
            payload.insert("model_id".into(), json!(model_id));
            if !language.is_empty() {
                payload.insert("language_code".into(), json!(language));
            }
            for passthrough in [
                "voice_settings",
                "seed",
                "apply_text_normalization",
                "previous_text",
                "next_text",
                "pronunciation_dictionary_locators",
            ] {
                if let Some(v) = body.get(passthrough).filter(|v| !v.is_null()) {
                    payload.insert(passthrough.into(), v.clone());
                }
            }
            Ok((
                format!(
                    "https://api.elevenlabs.io/v1/text-to-speech/{encoded_vid}?output_format={out_param}"
                ),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("xi-api-key".into(), tok.to_string()),
                ],
                Value::Object(payload),
                out_kind,
            ))
        }
        "deepgram" => {
            let m = if model.is_empty() {
                "aura-asteria-en"
            } else {
                model
            };
            let base = cfg_base.unwrap_or_else(|| "https://api.deepgram.com/v1/speak".to_string());
            let encoded_m: String = url::form_urlencoded::byte_serialize(m.as_bytes()).collect();
            Ok((
                format!("{base}?model={encoded_m}"),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Token {tok}")),
                ],
                json!({ "text": input }),
                "binary:mpeg",
            ))
        }
        "gemini" | "google_ai_studio" => {
            let known = vec![
                "gemini-3.1-flash-tts-preview".to_string(),
                "gemini-2.5-flash-preview-tts".to_string(),
                "gemini-2.5-pro-preview-tts".to_string(),
            ];
            let (model_id, parsed_voice) =
                parse_model_voice(model, "gemini-3.1-flash-tts-preview", "Kore", &known);
            let voice_name = if !voice.is_empty() && voice != "alloy" {
                voice
            } else if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else {
                "Kore"
            };
            let prompt_text = if input.contains(": ") {
                input.to_string()
            } else if !language.is_empty() {
                format!("Say in {language}: {input}")
            } else {
                format!("Say: {input}")
            };
            let base = cfg_base.unwrap_or_else(|| {
                "https://generativelanguage.googleapis.com/v1beta/models".to_string()
            });
            let encoded_key: String =
                url::form_urlencoded::byte_serialize(tok.as_bytes()).collect();
            Ok((
                format!(
                    "{}/{model_id}:generateContent?key={encoded_key}",
                    base.trim_end_matches('/')
                ),
                vec![("Content-Type".into(), "application/json".into())],
                json!({
                    "contents": [{ "parts": [{ "text": prompt_text }] }],
                    "generationConfig": {
                        "responseModalities": ["AUDIO"],
                        "speechConfig": {
                            "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": voice_name } }
                        }
                    }
                }),
                "gemini_pcm",
            ))
        }
        "minimax" | "minimax-cn" => {
            let url = cfg_base.unwrap_or_else(|| {
                if provider == "minimax-cn" {
                    "https://api.minimaxi.com/v1/t2a_v2".to_string()
                } else {
                    "https://api.minimax.io/v1/t2a_v2".to_string()
                }
            });
            let known = vec![
                "speech-2.8-hd".to_string(),
                "speech-2.8-turbo".to_string(),
                "speech-2.6-hd".to_string(),
                "speech-2.6-turbo".to_string(),
                "speech-02-hd".to_string(),
                "speech-02-turbo".to_string(),
            ];
            let (model_id, parsed_voice) = parse_model_voice(
                model,
                "speech-2.8-hd",
                "English_expressive_narrator",
                &known,
            );
            let voice_id = if !voice.is_empty() && voice != "alloy" {
                voice
            } else if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else {
                "English_expressive_narrator"
            };
            Ok((
                url,
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {tok}")),
                ],
                json!({
                    "model": model_id,
                    "text": input,
                    "stream": false,
                    "language_boost": "auto",
                    "output_format": "hex",
                    "voice_setting": {
                        "voice_id": voice_id,
                        "speed": 1,
                        "vol": 1,
                        "pitch": 0,
                    },
                    "audio_setting": {
                        "sample_rate": 32000,
                        "bitrate": 128000,
                        "format": "mp3",
                        "channel": 1,
                    },
                }),
                "minimax_hex",
            ))
        }
        "xiaomi-mimo" => {
            let (model_id, parsed_voice) = parse_model_voice(
                model,
                "mimo-v2.5-tts",
                "mimo_default",
                &["mimo-v2.5-tts".to_string()],
            );
            let voice_id = if !voice.is_empty() && voice != "alloy" {
                voice
            } else if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else {
                "mimo_default"
            };
            let mut instructions = Vec::new();
            if !language.is_empty() {
                instructions.push(format!("Speak in {language}."));
            }
            if !style.is_empty() {
                instructions.push(style.to_string());
            }
            let mut messages = Vec::new();
            if !instructions.is_empty() {
                messages.push(json!({ "role": "user", "content": instructions.join(" ") }));
            }
            messages.push(json!({ "role": "assistant", "content": input }));
            Ok((
                "https://api.xiaomimimo.com/v1/chat/completions".to_string(),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {tok}")),
                ],
                json!({
                    "model": model_id,
                    "stream": false,
                    "messages": messages,
                    "audio": {
                        "format": "wav",
                        "voice": voice_id,
                    }
                }),
                "xiaomi_mimo_b64",
            ))
        }
        "cartesia" => {
            let version = tts_cfg
                .as_ref()
                .and_then(|c| c.get("version").and_then(Value::as_str))
                .unwrap_or("2024-06-10");
            let known = vec!["sonic-2".to_string(), "sonic-3".to_string()];
            let (model_id, parsed_voice) = parse_model_voice(model, "sonic-2", "", &known);
            let voice_id = if !parsed_voice.is_empty() {
                parsed_voice
            } else if !voice.is_empty() && voice != "alloy" {
                voice.to_string()
            } else {
                String::new()
            };
            let mut payload = json!({
                "model_id": model_id,
                "transcript": input,
                "output_format": { "container": "mp3", "bit_rate": 128000, "sample_rate": 44100 }
            });
            if !voice_id.is_empty() {
                if let Some(o) = payload.as_object_mut() {
                    o.insert("voice".into(), json!({ "mode": "id", "id": voice_id }));
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.cartesia.ai/tts/bytes".to_string()),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("X-API-Key".into(), tok.to_string()),
                    ("Cartesia-Version".into(), version.to_string()),
                ],
                payload,
                "binary:mpeg",
            ))
        }
        "fish-audio" => {
            let (model_id, parsed_voice) = parse_model_voice(model, "s2.1-pro-free", "", &[]);
            let voice_id = if !parsed_voice.is_empty() && parsed_voice != model_id {
                parsed_voice
            } else if !voice.is_empty() && voice != "alloy" {
                voice.to_string()
            } else {
                String::new()
            };
            let mut payload = json!({ "text": input, "format": "mp3" });
            if !voice_id.is_empty() {
                if let Some(o) = payload.as_object_mut() {
                    o.insert("reference_id".into(), json!(voice_id));
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.fish.audio/v1/tts".to_string()),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {tok}")),
                    ("model".into(), model_id),
                ],
                payload,
                "binary:mpeg",
            ))
        }
        "playht" => {
            let (user_id, auth_key) = if let Some((u, k)) = tok.split_once(':') {
                (u.to_string(), k.to_string())
            } else {
                (
                    creds.psd_str("userId").unwrap_or("").to_string(),
                    tok.to_string(),
                )
            };
            let known = vec!["PlayDialog".to_string(), "Play3.0-mini".to_string()];
            let (model_id, parsed_voice) = parse_model_voice(model, "PlayDialog", "", &known);
            let default_v = "s3://voice-cloning-zero-shot/d9ff78ba-d016-47f6-b0ef-dd630f59414e/female-cs/manifest.json";
            let eff_voice = if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else if !voice.is_empty() && voice != "alloy" {
                voice
            } else {
                default_v
            };
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.play.ht/api/v2/tts/stream".to_string()),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Accept".into(), "audio/mpeg".into()),
                    ("X-USER-ID".into(), user_id),
                    ("AUTHORIZATION".into(), format!("Bearer {auth_key}")),
                ],
                json!({
                    "text": input,
                    "voice": eff_voice,
                    "voice_engine": model_id,
                    "output_format": "mp3",
                    "speed": 1,
                }),
                "binary:mpeg",
            ))
        }
        "inworld" => {
            let (model_id, parsed_voice) =
                parse_model_voice(model, "inworld-tts-1.5-mini", "Alex", &[]);
            let eff_voice = if !voice.is_empty() && voice != "alloy" {
                voice
            } else if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else {
                "Alex"
            };
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.inworld.ai/tts/v1/voice".to_string()),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Basic {tok}")),
                ],
                json!({
                    "text": input,
                    "voiceId": eff_voice,
                    "modelId": model_id,
                    "audioConfig": { "audioEncoding": "MP3" },
                }),
                "json_audio_content",
            ))
        }
        "hyperbolic" => Ok((
            cfg_base
                .unwrap_or_else(|| "https://api.hyperbolic.xyz/v1/audio/generation".to_string()),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {tok}")),
            ],
            json!({ "text": input }),
            "json_audio_content",
        )),
        "nvidia" | "nvidia-tts" => {
            let known = vec!["fastpitch".to_string(), "tacotron2".to_string()];
            let (model_id, parsed_voice) = parse_model_voice(model, "fastpitch", "default", &known);
            let eff_voice = if !voice.is_empty() && voice != "alloy" {
                voice
            } else if !parsed_voice.is_empty() {
                parsed_voice.as_str()
            } else {
                "default"
            };
            Ok((
                cfg_base
                    .unwrap_or_else(|| "https://integrate.api.nvidia.com/v1/audio/speech".into()),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {tok}")),
                ],
                json!({
                    "input": { "text": input },
                    "voice": eff_voice,
                    "model": model_id,
                }),
                "binary:wav",
            ))
        }
        "huggingface" => {
            if model.is_empty() || model.contains("..") {
                return Err("Invalid HuggingFace model ID".to_string());
            }
            let base = cfg_base
                .unwrap_or_else(|| "https://router.huggingface.co/hf-inference/models".to_string());
            Ok((
                format!("{}/{model}", base.trim_end_matches('/')),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {tok}")),
                ],
                json!({ "inputs": input }),
                "binary:wav",
            ))
        }
        "selfhosted-tts" | "self-hosted-tts" => {
            let url = resolve_selfhosted_tts_url(creds).map_err(str::to_string)?;
            let mut h = vec![("Content-Type".into(), "application/json".into())];
            if !tok.is_empty() {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let (tts_model, effective_voice) = parse_selfhosted_tts_model_voice(model, voice);
            let b = json!({
                "model": tts_model,
                "voice": effective_voice,
                "input": input,
                "response_format": response_format,
            });
            Ok((url, h, b, "binary:mpeg"))
        }
        _ => {
            // OpenAI & OpenAI-compatible TTS (`openai`, `qwen3-tts`, etc.)
            let (tts_model, eff_voice) = if provider == "openai" {
                if let Some((m, v)) = model.split_once('/') {
                    (m.to_string(), v.to_string())
                } else if matches!(model, "tts-1" | "tts-1-hd" | "gpt-4o-mini-tts") {
                    (model.to_string(), voice.to_string())
                } else if !model.is_empty() && voice == "alloy" {
                    ("gpt-4o-mini-tts".to_string(), model.to_string())
                } else {
                    ("tts-1".to_string(), voice.to_string())
                }
            } else {
                (model.to_string(), voice.to_string())
            };
            let base = if let Some(b) = creds.psd_str("baseUrl").filter(|s| !s.is_empty()) {
                b.trim_end_matches('/').to_string()
            } else if let Some(b) = cfg_base {
                b.trim_end_matches('/').to_string()
            } else if let Some(t) = registry::transport(provider) {
                t.base_url
                    .as_deref()
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/responses")
                    .to_string()
            } else {
                "https://api.openai.com/v1".to_string()
            };
            let url = if base.ends_with("/audio/speech") {
                base
            } else {
                format!("{base}/audio/speech")
            };
            let mut h = vec![("Content-Type".into(), "application/json".into())];
            if !tok.is_empty() {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let mut b = body.clone();
            if let Some(o) = b.as_object_mut() {
                o.insert("model".into(), json!(tts_model));
                o.insert("voice".into(), json!(eff_voice));
            }
            Ok((url, h, b, "binary:mpeg"))
        }
    }
}

fn format_tts_output(audio_bytes: Vec<u8>, audio_fmt: &str, response_format: &str) -> Response {
    if response_format == "json" {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&audio_bytes);
        return json_response(
            200,
            &json!({ "audio": b64, "format": audio_fmt }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }
    let len = audio_bytes.len();
    let mut resp = Response::new(Body::from(audio_bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(&format!("audio/{audio_fmt}")) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, hv);
    }
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

// ── Voices & Media Provider TTS Management Routes ────────────────────────────
// Reference: `src/lib/ttsVoices.js`, `src/app/api/v1/audio/voices/route.js`,
// `src/app/api/media-providers/tts/{voices,deepgram/voices,elevenlabs/voices,elevenlabs/models,inworld/voices,minimax/voices}/route.js`.

const EDGE_TTS_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 Edg/130.0.0.0";
const VOICES_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const GEMINI_PREBUILT_VOICES: &[(&str, &str, &str)] = &[
    ("Zephyr", "en", "Female"),
    ("Puck", "en", "Male"),
    ("Charon", "en", "Male"),
    ("Kore", "en", "Female"),
    ("Fenrir", "en", "Male"),
    ("Leda", "en", "Female"),
    ("Orus", "en", "Male"),
    ("Aoede", "en", "Female"),
    ("Callirrhoe", "en", "Female"),
    ("Autonoe", "en", "Female"),
    ("Enceladus", "en", "Male"),
    ("Iapetus", "en", "Male"),
    ("Umbriel", "en", "Male"),
    ("Algieba", "en", "Male"),
    ("Despina", "en", "Female"),
    ("Erinome", "en", "Female"),
    ("Algenib", "en", "Male"),
    ("Rasalgethi", "en", "Male"),
    ("Laomedeia", "en", "Female"),
    ("Achernar", "en", "Female"),
    ("Alnilam", "en", "Male"),
    ("Schedar", "en", "Male"),
    ("Gacrux", "en", "Female"),
    ("Pulcherrima", "en", "Female"),
    ("Achird", "en", "Male"),
    ("Zubenelgenubi", "en", "Male"),
    ("Vindemiatrix", "en", "Female"),
    ("Sadachbia", "en", "Male"),
    ("Sadaltager", "en", "Male"),
    ("Sulafat", "en", "Female"),
];

fn lang_display_name(code: &str) -> String {
    match code.to_ascii_lowercase().as_str() {
        "af" => "Afrikaans",
        "am" => "Amharic",
        "ar" => "Arabic",
        "az" => "Azerbaijani",
        "bg" => "Bulgarian",
        "bn" => "Bangla",
        "bs" => "Bosnian",
        "ca" => "Catalan",
        "cs" => "Czech",
        "cy" => "Welsh",
        "da" => "Danish",
        "de" => "German",
        "el" => "Greek",
        "en" => "English",
        "es" => "Spanish",
        "et" => "Estonian",
        "fa" => "Persian",
        "fi" => "Finnish",
        "fil" | "tl" => "Filipino",
        "fr" => "French",
        "ga" => "Irish",
        "gl" => "Galician",
        "gu" => "Gujarati",
        "he" => "Hebrew",
        "hi" => "Hindi",
        "hr" => "Croatian",
        "hu" => "Hungarian",
        "id" => "Indonesian",
        "is" => "Icelandic",
        "it" => "Italian",
        "ja" => "Japanese",
        "jv" => "Javanese",
        "ka" => "Georgian",
        "kk" => "Kazakh",
        "km" => "Khmer",
        "kn" => "Kannada",
        "ko" => "Korean",
        "lo" => "Lao",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "mk" => "Macedonian",
        "ml" => "Malayalam",
        "mn" => "Mongolian",
        "mr" => "Marathi",
        "ms" => "Malay",
        "mt" => "Maltese",
        "my" => "Burmese",
        "nb" | "no" => "Norwegian",
        "ne" => "Nepali",
        "nl" => "Dutch",
        "pl" => "Polish",
        "ps" => "Pashto",
        "pt" => "Portuguese",
        "ro" => "Romanian",
        "ru" => "Russian",
        "si" => "Sinhala",
        "sk" => "Slovak",
        "sl" => "Slovenian",
        "so" => "Somali",
        "sq" => "Albanian",
        "sr" => "Serbian",
        "su" => "Sundanese",
        "sv" => "Swedish",
        "sw" => "Swahili",
        "ta" => "Tamil",
        "te" => "Telugu",
        "th" => "Thai",
        "tr" => "Turkish",
        "uk" => "Ukrainian",
        "ur" => "Urdu",
        "uz" => "Uzbek",
        "vi" => "Vietnamese",
        "zh" => "Chinese",
        "zu" => "Zulu",
        _ => code,
    }
    .to_string()
}

fn country_display_name(code: &str) -> String {
    match code.to_ascii_uppercase().as_str() {
        "AU" => "Australia",
        "BR" => "Brazil",
        "CA" => "Canada",
        "CN" => "China",
        "DE" => "Germany",
        "ES" => "Spain",
        "FR" => "France",
        "GB" => "United Kingdom",
        "HK" => "Hong Kong SAR China",
        "ID" => "Indonesia",
        "IN" => "India",
        "IT" => "Italy",
        "JP" => "Japan",
        "KR" => "South Korea",
        "MX" => "Mexico",
        "NL" => "Netherlands",
        "PH" => "Philippines",
        "PL" => "Poland",
        "PT" => "Portugal",
        "RU" => "Russia",
        "SA" => "Saudi Arabia",
        "SG" => "Singapore",
        "TH" => "Thailand",
        "TR" => "Turkey",
        "TW" => "Taiwan",
        "UA" => "Ukraine",
        "US" => "United States",
        "VN" => "Vietnam",
        _ => code,
    }
    .to_string()
}

type TimedValueCache = std::sync::Mutex<Option<(Instant, Vec<Value>)>>;
type KeyedTimedValueCache = std::sync::Mutex<HashMap<String, (Instant, Vec<Value>)>>;

fn edge_voices_cache() -> &'static TimedValueCache {
    static CACHE: std::sync::OnceLock<TimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn elevenlabs_voices_cache() -> &'static KeyedTimedValueCache {
    static CACHE: std::sync::OnceLock<KeyedTimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn elevenlabs_models_cache() -> &'static KeyedTimedValueCache {
    static CACHE: std::sync::OnceLock<KeyedTimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

async fn fetch_edge_tts_voices_raw(state: &AppState) -> Result<Vec<Value>, String> {
    if let Ok(guard) = edge_voices_cache().lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://speech.platform.bing.com/consumer/speech/synthesize/readaloud/voices/list?trustedclienttoken=6A5AA1D4EAFF4E9FB37E23D68491D6F4";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.get(url).header("User-Agent", EDGE_TTS_UA).send(),
    )
    .await
    .map_err(|_| "Edge TTS voices fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "Edge TTS voices fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let voices = resp.json::<Vec<Value>>().await.map_err(|e| e.to_string())?;
    if let Ok(mut guard) = edge_voices_cache().lock() {
        *guard = Some((Instant::now(), voices.clone()));
    }
    Ok(voices)
}

async fn fetch_local_device_voices_raw() -> Vec<Value> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Vec<Value>>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }

    let voices = tokio::task::spawn_blocking(|| {
        #[cfg(windows)]
        {
            let script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.GetInstalledVoices() | ForEach-Object { $v = $_.VoiceInfo; [PSCustomObject]@{ Name=$v.Name; Culture=$v.Culture.Name; Gender=$v.Gender } } | ConvertTo-Json -Compress";
            let out = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed: Value = serde_json::from_str(stdout.trim()).ok()?;
            let arr = match parsed {
                Value::Array(a) => a,
                other if !other.is_null() => vec![other],
                _ => Vec::new(),
            };
            let mapped: Vec<Value> = arr
                .into_iter()
                .filter_map(|v| {
                    let name = v.get("Name")?.as_str()?.to_string();
                    let culture = v
                        .get("Culture")
                        .and_then(Value::as_str)
                        .unwrap_or("en-US");
                    let mut parts = culture.split('-');
                    let lang = parts.next().unwrap_or("en").to_string();
                    let country = parts.next().unwrap_or("").to_string();
                    let gender = match v.get("Gender") {
                        Some(Value::Number(n)) if n.as_i64() == Some(1) => "Male",
                        Some(Value::Number(n)) if n.as_i64() == Some(2) => "Female",
                        Some(Value::String(s)) if s == "Male" => "Male",
                        Some(Value::String(s)) if s == "Female" => "Female",
                        _ => "",
                    };
                    Some(json!({
                        "id": name,
                        "name": name,
                        "locale": culture.replace('-', "_"),
                        "lang": lang,
                        "country": country,
                        "gender": gender,
                    }))
                })
                .collect();
            Some(mapped)
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("say")
                .args(["-v", "?"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let re = regex::Regex::new(r"^([^\s].*?)\s{2,}([a-z]{2}_[A-Z]{2})").ok()?;
            let mapped: Vec<Value> = stdout
                .lines()
                .filter_map(|line| {
                    let cap = re.captures(line)?;
                    let name = cap.get(1)?.as_str().trim().to_string();
                    let locale = cap.get(2)?.as_str().trim().to_string();
                    let mut parts = locale.split('_');
                    let lang = parts.next().unwrap_or("en").to_string();
                    let country = parts.next().unwrap_or("").to_string();
                    Some(json!({
                        "id": name,
                        "name": name,
                        "locale": locale,
                        "lang": lang,
                        "country": country,
                        "gender": "",
                    }))
                })
                .collect();
            Some(mapped)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            None::<Vec<Value>>
        }
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(voices.clone());
    }
    voices
}

async fn fetch_elevenlabs_voices_raw(
    state: &AppState,
    api_key: &str,
) -> Result<Vec<Value>, String> {
    if api_key.is_empty() {
        return Err("ElevenLabs API key required".to_string());
    }
    if let Ok(guard) = elevenlabs_voices_cache().lock() {
        if let Some((at, cached)) = guard.get(api_key) {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://api.elevenlabs.io/v1/voices";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("xi-api-key", api_key)
            .header("Content-Type", "application/json")
            .send(),
    )
    .await
    .map_err(|_| "ElevenLabs voices fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "ElevenLabs voices fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let data: Value = resp.json().await.map_err(|e| e.to_string())?;
    let voices: Vec<Value> = data
        .get("voices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut v| {
            let lang = v
                .pointer("/labels/language")
                .and_then(Value::as_str)
                .unwrap_or("en")
                .to_string();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("lang".into(), json!(lang));
            }
            v
        })
        .collect();
    if let Ok(mut guard) = elevenlabs_voices_cache().lock() {
        guard.insert(api_key.to_string(), (Instant::now(), voices.clone()));
    }
    Ok(voices)
}

async fn fetch_elevenlabs_models_raw(
    state: &AppState,
    api_key: &str,
) -> Result<Vec<Value>, String> {
    if api_key.is_empty() {
        return Err("ElevenLabs API key required".to_string());
    }
    if let Ok(guard) = elevenlabs_models_cache().lock() {
        if let Some((at, cached)) = guard.get(api_key) {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://api.elevenlabs.io/v1/models";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.get(url).header("xi-api-key", api_key).send(),
    )
    .await
    .map_err(|_| "ElevenLabs models fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "ElevenLabs models fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let arr: Vec<Value> = resp.json().await.unwrap_or_default();
    let models: Vec<Value> = arr
        .into_iter()
        .filter(|m| {
            m.get("can_do_text_to_speech").and_then(Value::as_bool) == Some(true)
                && m.get("requires_alpha_access").and_then(Value::as_bool) != Some(true)
        })
        .filter_map(|m| {
            let id = m.get("model_id")?.as_str()?.to_string();
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_string();
            Some(json!({ "id": id, "name": name, "type": "tts" }))
        })
        .collect();
    if let Ok(mut guard) = elevenlabs_models_cache().lock() {
        guard.insert(api_key.to_string(), (Instant::now(), models.clone()));
    }
    Ok(models)
}

async fn first_active_api_key(state: &AppState, provider: &str) -> Option<String> {
    let conns = state
        .db
        .get_provider_connections(crate::db::ConnectionFilter {
            provider: Some(provider.to_string()),
            is_active: Some(true),
        })
        .await
        .ok()?;
    conns
        .into_iter()
        .next()
        .and_then(|c| c.api_key().map(str::to_string))
        .filter(|k| !k.is_empty())
}

fn group_voices_by_lang(voices: &[Value]) -> (Vec<Value>, Map<String, Value>) {
    let mut by_lang: Map<String, Value> = Map::new();
    for v in voices {
        let key = v
            .get("lang")
            .and_then(Value::as_str)
            .unwrap_or("en")
            .to_string();
        let lang_name = v
            .get("langName")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| lang_display_name(&key));
        let entry = by_lang.entry(key.clone()).or_insert_with(|| {
            json!({
                "code": key,
                "name": lang_name,
                "voices": [],
            })
        });
        if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
            arr.push(v.clone());
        }
    }
    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });
    (languages, by_lang)
}

async fn list_tts_voices_shared(
    state: &AppState,
    provider: &str,
    lang_filter: Option<&str>,
    api_key: Option<&str>,
) -> Result<(u16, Value), String> {
    if !matches!(
        provider,
        "edge-tts" | "local-device" | "elevenlabs" | "gemini"
    ) {
        return Ok((
            400,
            json!({ "error": format!("Provider '{provider}' does not support voice listing") }),
        ));
    }

    let mut voices: Vec<Value> = match provider {
        "local-device" => fetch_local_device_voices_raw()
            .await
            .into_iter()
            .map(|v| {
                let id = v.get("id").and_then(Value::as_str).unwrap_or("");
                let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
                let locale = v
                    .get("locale")
                    .and_then(Value::as_str)
                    .unwrap_or("en-US")
                    .replace('_', "-");
                let lang = v.get("lang").and_then(Value::as_str).unwrap_or("en");
                let country = v.get("country").and_then(Value::as_str).unwrap_or("");
                let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": id,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": country,
                    "countryName": country_display_name(country),
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
        "elevenlabs" => fetch_elevenlabs_voices_raw(state, api_key.unwrap_or(""))
            .await?
            .into_iter()
            .map(|v| {
                let id = v.get("voice_id").and_then(Value::as_str).unwrap_or("");
                let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
                let locale = v
                    .pointer("/labels/language")
                    .and_then(Value::as_str)
                    .unwrap_or("en");
                let lang = locale.split('-').next().unwrap_or("en");
                let gender = v
                    .pointer("/labels/gender")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let category = v.get("category").cloned().unwrap_or(Value::Null);
                json!({
                    "id": id,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": "",
                    "countryName": "",
                    "langName": lang_display_name(lang),
                    "gender": gender,
                    "category": category,
                })
            })
            .collect(),
        "gemini" => GEMINI_PREBUILT_VOICES
            .iter()
            .map(|&(id, lang, gender)| {
                json!({
                    "id": id,
                    "name": id,
                    "locale": lang,
                    "lang": lang,
                    "country": "",
                    "countryName": "",
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
        _ => fetch_edge_tts_voices_raw(state)
            .await?
            .into_iter()
            .map(|v| {
                let locale = v.get("Locale").and_then(Value::as_str).unwrap_or("en-US");
                let mut parts = locale.split('-');
                let lang = parts.next().unwrap_or("en");
                let country = parts.next().unwrap_or("");
                let short_name = v.get("ShortName").and_then(Value::as_str).unwrap_or("");
                let friendly = v.get("FriendlyName").and_then(Value::as_str).unwrap_or(short_name);
                let name = friendly
                    .replacen("Microsoft ", "", 1)
                    .replace(" Online (Natural) - ", " (");
                let gender = v.get("Gender").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": short_name,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": country,
                    "countryName": country_display_name(if country.is_empty() { lang } else { country }),
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
    };

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        voices.retain(|v| v.get("lang").and_then(Value::as_str) == Some(lf));
    }

    let (languages, by_lang) = group_voices_by_lang(&voices);
    Ok((
        200,
        json!({
            "voices": voices,
            "languages": languages,
            "byLang": by_lang,
        }),
    ))
}

async fn deepgram_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "deepgram").await else {
        return (400, json!({ "error": "No Deepgram connection found" }));
    };
    let url = "https://api.deepgram.com/v1/models";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return (502, json!({ "error": e })),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("Authorization", format!("Token {api_key}"))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (502, json!({ "error": e.to_string() })),
        Err(_) => return (502, json!({ "error": "Failed to fetch voices" })),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let detail = if text.is_empty() {
            "Failed"
        } else {
            text.as_str()
        };
        return (
            502,
            json!({ "error": format!("Deepgram API {st}: {detail}") }),
        );
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let tts_models = data
        .get("tts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut by_lang: Map<String, Value> = Map::new();
    for m in tts_models {
        let langs: Vec<String> = match m.get("languages").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => {
                let inferred = m
                    .get("canonical_name")
                    .and_then(Value::as_str)
                    .and_then(|s| s.rsplit('-').next())
                    .unwrap_or("en");
                vec![inferred.to_string()]
            }
        };
        let voice_id = m
            .get("canonical_name")
            .or_else(|| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let voice_name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&voice_id)
            .to_string();
        let gender = m
            .pointer("/metadata/tags")
            .and_then(Value::as_array)
            .and_then(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .find(|t| *t == "masculine" || *t == "feminine")
            })
            .unwrap_or("");
        for code in langs {
            let entry = by_lang.entry(code.clone()).or_insert_with(|| {
                json!({
                    "code": code,
                    "name": lang_display_name(&code),
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(voice_id.as_str()))
                {
                    arr.push(json!({
                        "id": voice_id,
                        "name": voice_name,
                        "gender": gender,
                        "lang": code,
                    }));
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

async fn elevenlabs_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "elevenlabs").await else {
        return (400, json!({ "error": "No ElevenLabs connection found" }));
    };
    let voices = match fetch_elevenlabs_voices_raw(state, &api_key).await {
        Ok(v) => v,
        Err(e) => return (502, json!({ "error": e })),
    };

    let mut by_lang: Map<String, Value> = Map::new();
    let add_to_lang = |map: &mut Map<String, Value>, code: &str, v: &Value| {
        let entry = map.entry(code.to_string()).or_insert_with(|| {
            json!({
                "code": code,
                "name": lang_display_name(code),
                "voices": [],
            })
        });
        let vid = v.get("voice_id").and_then(Value::as_str).unwrap_or("");
        if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
            if !arr
                .iter()
                .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
            {
                let free = v.get("category").and_then(Value::as_str) == Some("premade")
                    || v.get("is_owner").and_then(Value::as_bool) == Some(true);
                arr.push(json!({
                    "id": vid,
                    "name": v.get("name").and_then(Value::as_str).unwrap_or(vid),
                    "gender": v.pointer("/labels/gender").and_then(Value::as_str).unwrap_or(""),
                    "lang": code,
                    "free_users_allowed": free,
                }));
            }
        }
    };

    for v in &voices {
        let primary = v
            .pointer("/labels/language")
            .and_then(Value::as_str)
            .unwrap_or("en");
        add_to_lang(&mut by_lang, primary, v);
        if let Some(verified) = v.get("verified_languages").and_then(Value::as_array) {
            for vl in verified {
                if let Some(code) = vl
                    .get("language")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty() && *c != primary)
                {
                    add_to_lang(&mut by_lang, code, v);
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

async fn inworld_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "inworld").await else {
        return (400, json!({ "error": "No Inworld connection found" }));
    };
    let url = "https://api.inworld.ai/tts/v1/voices";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return (502, json!({ "error": e })),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("Authorization", format!("Basic {api_key}"))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (502, json!({ "error": e.to_string() })),
        Err(_) => return (502, json!({ "error": "Failed to fetch voices" })),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let detail = if text.is_empty() {
            "Failed"
        } else {
            text.as_str()
        };
        return (
            502,
            json!({ "error": format!("Inworld API {st}: {detail}") }),
        );
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let voices = data
        .get("voices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut by_lang: Map<String, Value> = Map::new();
    for v in voices {
        let langs: Vec<String> = match v.get("languages").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => vec!["en".to_string()],
        };
        let vid = v.get("voiceId").and_then(Value::as_str).unwrap_or("");
        let name = v.get("displayName").and_then(Value::as_str).unwrap_or(vid);
        let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
        for code in langs {
            let entry = by_lang.entry(code.clone()).or_insert_with(|| {
                json!({
                    "code": code,
                    "name": lang_display_name(&code),
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
                {
                    arr.push(json!({
                        "id": vid,
                        "name": name,
                        "gender": gender,
                        "lang": code,
                    }));
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

/// `GET /api/media-providers/tts/voices?provider=edge-tts|local-device|elevenlabs|gemini[&lang=...][&apiKey=...]`.
pub async fn handle_media_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = q.get("provider").map(String::as_str).unwrap_or("edge-tts");
    let lang = q.get("lang").map(String::as_str);
    let api_key = q.get("apiKey").map(String::as_str);
    match list_tts_voices_shared(&state, provider, lang, api_key).await {
        Ok((status, payload)) => json_response(status, &payload, &[]),
        Err(e) => json_response(502, &json!({ "error": e }), &[]),
    }
}

/// `GET /api/media-providers/tts/deepgram/voices[?lang=en]`.
pub async fn handle_deepgram_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = deepgram_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/elevenlabs/voices[?lang=en]`.
pub async fn handle_elevenlabs_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = elevenlabs_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/elevenlabs/models`.
pub async fn handle_elevenlabs_models(State(state): State<AppState>) -> Response {
    let fallback = json!({
        "models": [
            { "id": "eleven_v4", "name": "Eleven v4 (Best quality)", "type": "tts" },
            { "id": "eleven_v4_turbo", "name": "Eleven v4 Turbo (Realtime)", "type": "tts" },
            { "id": "eleven_flash_v2_5", "name": "Flash v2.5 (Fastest, cheap)", "type": "tts" },
            { "id": "eleven_flash_v2", "name": "Flash v2 (English)", "type": "tts" },
            { "id": "eleven_multilingual_v2", "name": "Multilingual v2 (Stable)", "type": "tts" },
            { "id": "eleven_v3", "name": "Eleven v3 (Previous gen)", "type": "tts" }
        ],
        "source": "static"
    });
    let Some(api_key) = first_active_api_key(&state, "elevenlabs").await else {
        return json_response(200, &fallback, &[]);
    };
    match fetch_elevenlabs_models_raw(&state, &api_key).await {
        Ok(models) if !models.is_empty() => {
            json_response(200, &json!({ "models": models, "source": "live" }), &[])
        }
        _ => json_response(200, &fallback, &[]),
    }
}

/// `GET /api/media-providers/tts/inworld/voices[?lang=en]`.
pub async fn handle_inworld_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = inworld_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/minimax/voices[?provider=minimax|minimax-cn&voice_type=all&lang=...]`.
pub async fn handle_minimax_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = if q.get("provider").map(String::as_str) == Some("minimax-cn") {
        "minimax-cn"
    } else {
        "minimax"
    };
    let voice_type = q.get("voice_type").map(String::as_str).unwrap_or("all");
    let lang_filter = q.get("lang").map(String::as_str);

    let Some(api_key) = first_active_api_key(&state, provider).await else {
        return json_response(
            400,
            &json!({ "error": format!("No {provider} connection found") }),
            &[],
        );
    };

    let endpoint = if provider == "minimax-cn" {
        "https://api.minimaxi.com/v1/get_voice"
    } else {
        "https://api.minimax.io/v1/get_voice"
    };
    let client = match state.http.client_for(endpoint, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&json!({ "voice_type": voice_type }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                502,
                &json!({ "error": "Failed to fetch MiniMax voices" }),
                &[],
            )
        }
    };

    let http_ok = resp.status().is_success();
    let http_status = resp.status().as_u16();
    let raw_text = resp.text().await.unwrap_or_default();
    let data: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| json!({}));

    let base_resp = data
        .get("base_resp")
        .or_else(|| data.get("baseResp"))
        .and_then(Value::as_object);
    let status_code = base_resp
        .and_then(|b| b.get("status_code").or_else(|| b.get("statusCode")))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let status_msg = base_resp
        .and_then(|b| b.get("status_msg").or_else(|| b.get("statusMsg")))
        .and_then(Value::as_str)
        .or_else(|| data.get("message").and_then(Value::as_str))
        .unwrap_or("");

    if !http_ok {
        let detail = if !status_msg.is_empty() {
            status_msg
        } else if !raw_text.is_empty() {
            raw_text.as_str()
        } else {
            "Failed"
        };
        return json_response(
            502,
            &json!({ "error": format!("MiniMax API {http_status}: {detail}") }),
            &[],
        );
    }
    if status_code != 0 {
        let msg = if status_msg.is_empty() {
            "MiniMax voice API error"
        } else {
            status_msg
        };
        return json_response(502, &json!({ "error": msg }), &[]);
    }

    let groups = [
        ("system_voice", "System"),
        ("voice_cloning", "Cloned"),
        ("voice_generation", "Generated"),
        ("music_generation", "Music"),
    ];
    let mut by_lang: Map<String, Value> = Map::new();
    for (gkey, glabel) in groups {
        let Some(items) = data.get(gkey).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(vid) = item
                .get("voice_id")
                .or_else(|| item.get("voiceId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let vname = item
                .get("voice_name")
                .or_else(|| item.get("voiceName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(vid);
            let lang = if gkey == "system_voice" {
                let trimmed = vid.trim();
                if let Some((prefix, _)) = trimmed.split_once('_') {
                    if prefix.is_empty() {
                        "Custom"
                    } else {
                        prefix
                    }
                } else {
                    "Custom"
                }
            } else {
                "Custom"
            };
            let display = if gkey == "system_voice" {
                vname.to_string()
            } else {
                format!("{vname} · {glabel}")
            };
            let entry = by_lang.entry(lang.to_string()).or_insert_with(|| {
                json!({
                    "code": lang,
                    "name": lang,
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
                {
                    arr.push(json!({
                        "id": vid,
                        "name": display,
                        "lang": lang,
                        "category": gkey,
                    }));
                }
            }
        }
    }

    for group in by_lang.values_mut() {
        if let Some(arr) = group.get_mut("voices").and_then(Value::as_array_mut) {
            arr.sort_by(|a, b| {
                let an = a.get("name").and_then(Value::as_str).unwrap_or("");
                let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
                an.cmp(bn)
            });
        }
    }
    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let ac = a.get("code").and_then(Value::as_str).unwrap_or("");
        let bc = b.get("code").and_then(Value::as_str).unwrap_or("");
        if ac == "Custom" && bc != "Custom" {
            std::cmp::Ordering::Greater
        } else if bc == "Custom" && ac != "Custom" {
            std::cmp::Ordering::Less
        } else {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("");
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
            an.cmp(bn)
        }
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return json_response(200, &json!({ "voices": voices }), &[]);
    }
    json_response(
        200,
        &json!({ "languages": languages, "byLang": by_lang }),
        &[],
    )
}

/// `GET /v1/audio/voices?provider={p}[&lang=xx]` (reference: `src/app/api/v1/audio/voices/route.js`).
pub async fn handle_audio_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let provider = q.get("provider").map(String::as_str).unwrap_or("");
    let lang = q.get("lang").map(String::as_str);

    if !matches!(
        provider,
        "elevenlabs" | "deepgram" | "inworld" | "edge-tts" | "local-device"
    ) {
        return json_response(
            400,
            &json!({
                "error": {
                    "message": "provider must be one of: elevenlabs, deepgram, inworld, edge-tts, local-device",
                    "type": "invalid_request_error"
                }
            }),
            &cors,
        );
    }

    let (status, data) = match provider {
        "edge-tts" | "local-device" => {
            match list_tts_voices_shared(&state, provider, lang, None).await {
                Ok(pair) => pair,
                Err(e) => {
                    return json_response(
                        502,
                        &json!({ "error": { "message": e, "type": "server_error" } }),
                        &cors,
                    );
                }
            }
        }
        "elevenlabs" => elevenlabs_voices_data(&state, lang).await,
        "deepgram" => deepgram_voices_data(&state, lang).await,
        "inworld" => inworld_voices_data(&state, lang).await,
        _ => (
            400,
            json!({ "error": format!("Provider '{provider}' does not support voice listing") }),
        ),
    };

    if status >= 400 || data.get("error").is_some() {
        let msg = data
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Upstream {status}"));
        return json_response(
            status,
            &json!({ "error": { "message": msg, "type": "server_error" } }),
            &cors,
        );
    }

    let raw_voices: Vec<Value> = if lang.is_some_and(|s| !s.is_empty()) {
        data.get("voices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else if let Some(by_lang) = data.get("byLang").and_then(Value::as_object) {
        by_lang
            .values()
            .flat_map(|g| {
                g.get("voices")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    } else {
        Vec::new()
    };

    let alias = registry::entry(provider)
        .and_then(|e| e.alias.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or(provider);

    let out: Vec<Value> = raw_voices
        .into_iter()
        .map(|v| {
            let id = v.get("id").and_then(Value::as_str).unwrap_or("");
            let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
            let l = v.get("lang").and_then(Value::as_str).unwrap_or("");
            let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
            json!({
                "id": id,
                "name": name,
                "lang": l,
                "gender": gender,
                "model": format!("{alias}/{id}"),
            })
        })
        .collect();

    json_response(200, &json!({ "object": "list", "data": out }), &cors)
}

// ─────────────────────────────────────────────────────────────────────────────
// Expanded Web Search (16 Dedicated Providers + 8 ChatSearch Providers + Combos)
// ─────────────────────────────────────────────────────────────────────────────

const ALL_DEDICATED_SEARCH_PROVIDERS: &[&str] = &[
    "tavily",
    "brave-search",
    "exa",
    "serper",
    "perplexity",
    "jina-ai",
    "google-pse",
    "searxng",
    "youcom",
    "linkup",
    "searchapi",
    "desearch",
    "xquik",
    "tinyfish",
    "ollama-search",
    "glm",
];

const CHAT_SEARCH_PROVIDERS: &[&str] = &[
    "gemini",
    "antigravity",
    "openai",
    "xai",
    "kimi",
    "minimax",
    "perplexity",
    "perplexity-agent",
];

const SEARCH_GLOBAL_TIMEOUT_MS: u64 = 15_000;

fn sanitize_search_query(raw: &str) -> Result<String, String> {
    if raw.bytes().any(|b| {
        matches!(
            b,
            0x00..=0x08 | 0x0B | 0x0C | 0x0E..=0x1F | 0x7F
        )
    }) {
        return Err("Query contains invalid control characters".to_string());
    }
    let clean = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return Err("Query is empty after normalization".to_string());
    }
    Ok(clean)
}

fn parse_domain_filter(body: &Value) -> (Vec<String>, Vec<String>) {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    if let Some(arr) = body.get("domain_filter").and_then(Value::as_array) {
        for item in arr {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(ex) = s.strip_prefix('-') {
                    if !ex.is_empty() {
                        excludes.push(ex.to_string());
                    }
                } else {
                    includes.push(s.to_string());
                }
            }
        }
    }
    (includes, excludes)
}

fn get_search_setting(body: &Value, creds: &Credentials, key: &str) -> Option<String> {
    body.pointer(&format!("/provider_options/{key}"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            creds
                .psd_str(key)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
}

#[allow(clippy::too_many_arguments)] // Maps 1:1 to normalized search result fields from normalizers.js
fn make_search_result(
    provider_id: &str,
    title: &str,
    url: &str,
    snippet: &str,
    idx: usize,
    now_iso: &str,
    score: Option<f64>,
    published_at: Option<&str>,
    favicon_url: Option<&str>,
    author: Option<&str>,
    source_type: Option<&str>,
    image_url: Option<&str>,
    full_text: Option<&str>,
    text_format: &str,
) -> Value {
    let display_url = if url.is_empty() {
        Value::Null
    } else {
        let stripped = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("http://"))
            .unwrap_or(url);
        let no_www = stripped.strip_prefix("www.").unwrap_or(stripped);
        let clean = no_www.split('?').next().unwrap_or(no_www);
        json!(clean)
    };
    let clamped_score = score.filter(|s| s.is_finite()).map(|s| s.clamp(0.0, 1.0));
    let content = full_text.filter(|t| !t.is_empty()).map(|t| {
        json!({
            "format": text_format,
            "text": t,
            "length": t.len(),
        })
    });
    json!({
        "title": title,
        "url": url,
        "display_url": display_url,
        "snippet": snippet,
        "position": idx + 1,
        "score": clamped_score,
        "published_at": published_at,
        "favicon_url": favicon_url,
        "content": content,
        "metadata": {
            "author": author,
            "language": Value::Null,
            "source_type": source_type,
            "image_url": image_url,
        },
        "citation": {
            "provider": provider_id,
            "retrieved_at": now_iso,
            "rank": idx + 1,
        },
        "provider_raw": Value::Null,
    })
}

/// Parse TinyFish `run-sse` SSE event stream into a JSON object (`COMPLETE` / `resultJson` / `result`).
pub fn parse_tinyfish_sse_result(sse_text: &str) -> Option<Value> {
    let mut last_complete: Option<Value> = None;
    for line in sse_text.lines() {
        let trimmed = line.trim();
        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let ev_type = ev
            .get("type")
            .or_else(|| ev.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if ev_type.eq_ignore_ascii_case("COMPLETE")
            || ev_type.eq_ignore_ascii_case("COMPLETED")
            || ev.get("resultJson").is_some()
            || ev.get("results").is_some()
        {
            if let Some(rj) = ev.get("resultJson").filter(|v| !v.is_null()) {
                if let Some(s) = rj.as_str() {
                    if let Ok(parsed) = serde_json::from_str::<Value>(s) {
                        last_complete = Some(parsed);
                        continue;
                    }
                }
                last_complete = Some(rj.clone());
            } else if let Some(res) = ev.get("result").filter(|v| !v.is_null()) {
                last_complete = Some(res.clone());
            } else {
                last_complete = Some(ev);
            }
        }
    }
    last_complete
}

/// Built dedicated web-search HTTP request: `(url, method, headers, optional_json_body)`.
pub type DedicatedSearchRequest = (String, &'static str, Vec<(String, String)>, Option<Value>);

/// Build the HTTP request `(url, method, headers, optional_json_body)` for any dedicated search provider
/// (`open-sse/handlers/search/callers.js` + Desearch multi-vertical dispatch).
pub fn build_dedicated_search_request(
    provider: &str,
    query_str: &str,
    max_results: u64,
    body: &Value,
    creds: &Credentials,
    searxng_env_url: Option<&str>,
) -> Result<DedicatedSearchRequest, String> {
    let token = creds.token().unwrap_or("").to_string();
    let cfg = provider_media_config(provider, "searchConfig");
    let cfg_base = cfg
        .as_ref()
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
        .map(|s| s.trim_end_matches('/').to_string());
    let search_type = body
        .get("search_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("web");
    let country = body
        .get("country")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let language = body
        .get("language")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let time_range = body
        .get("time_range")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "any");
    let offset = body.get("offset").and_then(Value::as_i64);
    let (includes, excludes) = parse_domain_filter(body);
    let encoded_q: String = url::form_urlencoded::byte_serialize(query_str.as_bytes()).collect();

    match provider {
        "glm" => {
            let url = cfg_base
                .unwrap_or_else(|| "https://api.z.ai/api/mcp/web_search_prime/mcp".to_string());
            let mut hdrs = vec![(
                "Accept".into(),
                "application/json, text/event-stream".into(),
            )];
            if !token.is_empty() {
                hdrs.push(("Authorization".into(), format!("Bearer {token}")));
            }
            let rpc_body = json!({
                "jsonrpc": "2.0",
                "id": format!("9r-{}", chrono::Utc::now().timestamp_millis()),
                "method": "tools/call",
                "params": {
                    "name": "web_search_prime",
                    "arguments": {
                        "search_query": query_str,
                        "count": max_results,
                    }
                }
            });
            Ok((url, "POST", hdrs, Some(rpc_body)))
        }
        "xquik" => {
            if token.is_empty() {
                return Err("Xquik requires an API key".to_string());
            }
            let query_type = get_search_setting(body, creds, "queryType");
            if let Some(ref qt) = query_type {
                if !matches!(qt.as_str(), "Latest" | "Top") {
                    return Err("Xquik queryType must be Latest or Top".to_string());
                }
            }
            let base =
                cfg_base.unwrap_or_else(|| "https://xquik.com/api/v1/x/tweets/search".to_string());
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("q", query_str);
            ser.append_pair("limit", &max_results.to_string());
            if let Some(cursor) = get_search_setting(body, creds, "cursor") {
                ser.append_pair("cursor", &cursor);
            }
            if let Some(qt) = query_type {
                ser.append_pair("queryType", &qt);
            }
            if let Some(lang) = language {
                ser.append_pair("language", lang);
            }
            Ok((
                format!("{base}?{}", ser.finish()),
                "GET",
                vec![
                    ("Accept".into(), "application/json".into()),
                    ("x-api-key".into(), token),
                ],
                None,
            ))
        }
        "desearch" => {
            let vertical = match search_type.to_ascii_lowercase().as_str() {
                "web" | "general" => "web",
                "twitter" | "x" => "twitter",
                "reddit" => "reddit",
                "arxiv" | "academic" | "research_paper" => "arxiv",
                "hackernews" | "hn" => "hackernews",
                "wikipedia" | "wiki" => "wikipedia",
                "youtube" => "youtube",
                other => {
                    return Err(format!("Unsupported Desearch search_type: {other}"));
                }
            };
            let base_root = cfg_base
                .as_deref()
                .map(|b| b.trim_end_matches("/web").trim_end_matches('/'))
                .unwrap_or("https://api.desearch.ai");
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("query", query_str);
            if let Some(off) = offset {
                if !(0..=100).contains(&off) {
                    return Err(
                        "Desearch search offset must be an integer between 0 and 100".to_string(),
                    );
                }
                ser.append_pair("start", &off.to_string());
            }
            Ok((
                format!("{base_root}/{vertical}?{}", ser.finish()),
                "GET",
                vec![
                    ("Accept".into(), "application/json".into()),
                    ("Authorization".into(), token),
                ],
                None,
            ))
        }
        "tinyfish" => {
            if !matches!(search_type, "web" | "news" | "research_paper") {
                return Err("Unsupported TinyFish search type".to_string());
            }
            // If connection explicitly configures TinyFish agent run-sse endpoint, use POST SSE
            if let Some(custom_base) = creds
                .psd_str("baseUrl")
                .map(str::trim)
                .filter(|s| s.contains("agent.tinyfish.ai") || s.ends_with("run-sse"))
            {
                let sse_url = if custom_base.ends_with("run-sse") {
                    custom_base.to_string()
                } else {
                    format!(
                        "{}/v1/automation/run-sse",
                        custom_base.trim_end_matches('/')
                    )
                };
                return Ok((
                    sse_url,
                    "POST",
                    vec![
                        (
                            "Accept".into(),
                            "text/event-stream, application/json".into(),
                        ),
                        ("X-API-Key".into(), token),
                    ],
                    Some(json!({
                        "url": format!("https://www.google.com/search?q={encoded_q}"),
                        "goal": format!("Search for '{query_str}' and return top {max_results} results as JSON array {{results: [{{title, url, snippet}}]}}"),
                    })),
                ));
            }
            let base = cfg_base.unwrap_or_else(|| "https://api.search.tinyfish.ai".to_string());
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("query", query_str);
            if search_type != "web" {
                ser.append_pair("domain_type", search_type);
            }
            if let Some(c) = country {
                ser.append_pair("location", c);
            }
            if let Some(l) = language {
                ser.append_pair("language", l);
            }
            if !includes.is_empty() {
                ser.append_pair("include_domains", &includes.join(","));
            }
            if !excludes.is_empty() {
                ser.append_pair("exclude_domains", &excludes.join(","));
            }
            if let Some(off) = offset.filter(|&v| v > 0) {
                if off >= 110 {
                    return Err("TinyFish search offset exceeds available pages".to_string());
                }
                if (off as u64 % 10) + max_results > 10 {
                    return Err(
                        "TinyFish search offset and max_results must fit within one page"
                            .to_string(),
                    );
                }
                ser.append_pair("page", &(off / 10).to_string());
            }
            Ok((
                format!("{base}?{}", ser.finish()),
                "GET",
                vec![
                    (
                        "Accept".into(),
                        "application/json, text/event-stream".into(),
                    ),
                    ("X-API-Key".into(), token),
                ],
                None,
            ))
        }
        "tavily" => {
            let mut req = json!({
                "query": query_str,
                "max_results": max_results,
                "topic": if search_type == "news" { "news" } else { "general" },
            });
            if let Some(o) = req.as_object_mut() {
                if !includes.is_empty() {
                    o.insert("include_domains".into(), json!(includes));
                }
                if !excludes.is_empty() {
                    o.insert("exclude_domains".into(), json!(excludes));
                }
                if let Some(c) = country {
                    o.insert("country".into(), json!(c));
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.tavily.com/search".into()),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(req),
            ))
        }
        "exa" => {
            let mut req = json!({
                "query": query_str,
                "numResults": max_results,
                "type": "auto",
                "text": true,
                "highlights": true,
            });
            if let Some(o) = req.as_object_mut() {
                if !includes.is_empty() {
                    o.insert("includeDomains".into(), json!(includes));
                }
                if !excludes.is_empty() {
                    o.insert("excludeDomains".into(), json!(excludes));
                }
                if search_type == "news" {
                    o.insert("category".into(), json!("news"));
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.exa.ai/search".into()),
                "POST",
                vec![("x-api-key".into(), token)],
                Some(req),
            ))
        }
        "serper" => {
            let base = cfg_base
                .unwrap_or_else(|| "https://google.serper.dev".into())
                .trim_end_matches("/search")
                .trim_end_matches("/news")
                .to_string();
            let ep = if search_type == "news" {
                "/news"
            } else {
                "/search"
            };
            let mut req = json!({ "q": query_str, "num": max_results });
            if let Some(o) = req.as_object_mut() {
                if let Some(c) = country {
                    o.insert("gl".into(), json!(c.to_ascii_lowercase()));
                }
                if let Some(l) = language {
                    o.insert("hl".into(), json!(l));
                }
            }
            Ok((
                format!("{base}{ep}"),
                "POST",
                vec![("X-API-Key".into(), token)],
                Some(req),
            ))
        }
        "brave-search" => {
            let base = cfg_base
                .unwrap_or_else(|| "https://api.search.brave.com/res/v1".into())
                .trim_end_matches("/web/search")
                .trim_end_matches("/news/search")
                .to_string();
            let ep = if search_type == "news" {
                "/news/search"
            } else {
                "/web/search"
            };
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("q", query_str);
            ser.append_pair("count", &max_results.to_string());
            if let Some(c) = country {
                ser.append_pair("country", c);
            }
            if let Some(l) = language {
                ser.append_pair("search_lang", l);
            }
            Ok((
                format!("{base}{ep}?{}", ser.finish()),
                "GET",
                vec![
                    ("Accept".into(), "application/json".into()),
                    ("X-Subscription-Token".into(), token),
                ],
                None,
            ))
        }
        "jina-ai" => Ok((
            format!("https://s.jina.ai/{encoded_q}"),
            "GET",
            vec![
                ("Authorization".into(), format!("Bearer {token}")),
                ("Accept".into(), "application/json".into()),
            ],
            None,
        )),
        "google-pse" => {
            let cx = get_search_setting(body, creds, "cx")
                .or_else(|| get_search_setting(body, creds, "searchEngineId"))
                .unwrap_or_default();
            if token.is_empty() || cx.is_empty() {
                return Err("Google Programmable Search requires both apiKey and cx".to_string());
            }
            let base =
                cfg_base.unwrap_or_else(|| "https://www.googleapis.com/customsearch/v1".into());
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("key", &token);
            ser.append_pair("cx", &cx);
            ser.append_pair("q", query_str);
            ser.append_pair("num", &max_results.min(10).to_string());
            if let Some(c) = country {
                ser.append_pair("gl", &c.to_ascii_lowercase());
            }
            if let Some(l) = language {
                ser.append_pair("hl", l);
            }
            if let Some(tr) = time_range {
                let dr = match tr {
                    "day" => Some("d1"),
                    "week" => Some("w1"),
                    "month" => Some("m1"),
                    "year" => Some("y1"),
                    _ => None,
                };
                if let Some(d) = dr {
                    ser.append_pair("dateRestrict", d);
                }
            }
            if let Some(off) = offset.filter(|&v| v > 0) {
                ser.append_pair("start", &(off + 1).min(91).to_string());
            }
            Ok((
                format!("{base}?{}", ser.finish()),
                "GET",
                vec![("Accept".into(), "application/json".into())],
                None,
            ))
        }
        "searxng" => {
            let base = creds
                .psd_str("baseUrl")
                .or(searxng_env_url)
                .or(cfg_base.as_deref())
                .unwrap_or("http://localhost:8080")
                .trim_end_matches('/');
            let endpoint = if base.ends_with("/search") {
                base.to_string()
            } else {
                format!("{base}/search")
            };
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("q", query_str);
            ser.append_pair("format", "json");
            ser.append_pair(
                "categories",
                if search_type == "news" {
                    "news"
                } else {
                    "general"
                },
            );
            if let Some(l) = language {
                ser.append_pair("language", l);
            }
            if let Some(tr) = time_range {
                ser.append_pair("time_range", tr);
            }
            if let Some(off) = offset.filter(|&v| v > 0) {
                let page = (off as u64 / max_results.max(1)) + 1;
                ser.append_pair("pageno", &page.to_string());
            }
            Ok((
                format!("{endpoint}?{}", ser.finish()),
                "GET",
                vec![("Accept".into(), "application/json".into())],
                None,
            ))
        }
        "youcom" => {
            if token.is_empty() {
                return Err("You.com Search requires an API key".to_string());
            }
            let base = cfg_base.unwrap_or_else(|| "https://api.ydc-index.io/search".into());
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair("query", query_str);
            ser.append_pair("count", &max_results.min(100).to_string());
            if let Some(tr) = time_range {
                ser.append_pair("freshness", tr);
            }
            if let Some(off) = offset.filter(|&v| v > 0) {
                let page_off = ((off as u64) / max_results.max(1)).min(9);
                ser.append_pair("offset", &page_off.to_string());
            }
            if let Some(c) = country {
                ser.append_pair("country", c);
            }
            if let Some(l) = language {
                ser.append_pair("language", l);
            }
            if !includes.is_empty() {
                ser.append_pair("include_domains", &includes.join(","));
            }
            if !excludes.is_empty() {
                ser.append_pair("exclude_domains", &excludes.join(","));
            }
            if body
                .pointer("/content_options/full_page")
                .and_then(Value::as_bool)
                == Some(true)
            {
                ser.append_pair(
                    "livecrawl",
                    if search_type == "news" { "news" } else { "web" },
                );
                let fmt = if body
                    .pointer("/content_options/format")
                    .and_then(Value::as_str)
                    == Some("markdown")
                {
                    "markdown"
                } else {
                    "html"
                };
                ser.append_pair("livecrawl_formats", fmt);
            }
            Ok((
                format!("{base}?{}", ser.finish()),
                "GET",
                vec![
                    ("Accept".into(), "application/json".into()),
                    ("X-API-Key".into(), token),
                ],
                None,
            ))
        }
        "linkup" => {
            if token.is_empty() {
                return Err("Linkup Search requires an API key".to_string());
            }
            let depth = get_search_setting(body, creds, "depth")
                .filter(|d| matches!(d.as_str(), "fast" | "standard" | "deep"))
                .unwrap_or_else(|| "standard".to_string());
            let mut req = json!({
                "q": query_str,
                "depth": depth,
                "outputType": "searchResults",
                "maxResults": max_results,
            });
            if let Some(o) = req.as_object_mut() {
                if !includes.is_empty() {
                    o.insert("includeDomains".into(), json!(includes));
                }
                if !excludes.is_empty() {
                    o.insert("excludeDomains".into(), json!(excludes));
                }
                if let Some(tr) = time_range {
                    let today = chrono::Utc::now().date_naive();
                    let from = match tr {
                        "day" => today - chrono::Duration::days(1),
                        "week" => today - chrono::Duration::days(7),
                        "month" => today - chrono::Duration::days(30),
                        "year" => today - chrono::Duration::days(365),
                        _ => today,
                    };
                    o.insert(
                        "fromDate".into(),
                        json!(from.format("%Y-%m-%d").to_string()),
                    );
                    o.insert("toDate".into(), json!(today.format("%Y-%m-%d").to_string()));
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.linkup.so/v1/search".into()),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(req),
            ))
        }
        "searchapi" => {
            if token.is_empty() {
                return Err("SearchAPI requires an API key".to_string());
            }
            let base = cfg_base.unwrap_or_else(|| "https://www.searchapi.io/api/v1/search".into());
            let mut ser = url::form_urlencoded::Serializer::new(String::new());
            ser.append_pair(
                "engine",
                if search_type == "news" {
                    "google_news"
                } else {
                    "google"
                },
            );
            ser.append_pair("q", query_str);
            ser.append_pair("api_key", &token);
            if let Some(c) = country {
                ser.append_pair("gl", &c.to_ascii_lowercase());
            }
            if let Some(l) = language {
                ser.append_pair("hl", l);
            }
            if let Some(off) = offset.filter(|&v| v > 0) {
                let page = (off as u64 / max_results.max(1)) + 1;
                ser.append_pair("page", &page.to_string());
            }
            Ok((
                format!("{base}?{}", ser.finish()),
                "GET",
                vec![("Accept".into(), "application/json".into())],
                None,
            ))
        }
        "ollama-search" => {
            let mut req = json!({ "query": query_str, "max_results": max_results });
            if let Some(o) = req.as_object_mut() {
                if let Some(c) = country {
                    o.insert("country".into(), json!(c));
                }
                if let Some(l) = language {
                    o.insert("language".into(), json!(l));
                }
            }
            let mut hdrs = Vec::new();
            if !token.is_empty() {
                hdrs.push(("Authorization".into(), format!("Bearer {token}")));
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://ollama.com/api/web_search".into()),
                "POST",
                hdrs,
                Some(req),
            ))
        }
        _ => {
            // Perplexity Search API (or generic fallback)
            let mut req = json!({ "query": query_str, "max_results": max_results });
            if let Some(o) = req.as_object_mut() {
                if let Some(c) = country {
                    o.insert("country".into(), json!(c));
                }
                if let Some(l) = language {
                    o.insert("search_language_filter".into(), json!([l]));
                }
                if let Some(df) = body.get("domain_filter").filter(|v| v.is_array()) {
                    o.insert("search_domain_filter".into(), df.clone());
                }
            }
            Ok((
                cfg_base.unwrap_or_else(|| "https://api.perplexity.ai/search".into()),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(req),
            ))
        }
    }
}

/// Normalize dedicated search provider response into `(results, total_results, pagination)`.
pub fn normalize_dedicated_search_response(
    provider: &str,
    raw: &Value,
    search_type: &str,
) -> (Vec<Value>, Option<u64>, Option<Value>) {
    let now_iso = chrono::Utc::now().to_rfc3339();
    match provider {
        "glm" => {
            let unwrapped: Value = raw
                .pointer("/result/content/0/text")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .unwrap_or_else(|| raw.clone());
            let items = unwrapped
                .get("results")
                .or_else(|| unwrapped.get("news"))
                .or_else(|| unwrapped.get("search_result"))
                .and_then(Value::as_array)
                .or_else(|| unwrapped.as_array())
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    make_search_result(
                        "glm",
                        it.get("title").and_then(Value::as_str).unwrap_or(""),
                        it.get("link")
                            .or_else(|| it.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        it.get("content")
                            .or_else(|| it.get("snippet"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        i,
                        &now_iso,
                        None,
                        it.get("publish_date")
                            .or_else(|| it.get("published_at"))
                            .and_then(Value::as_str),
                        it.get("icon").and_then(Value::as_str),
                        None,
                        it.get("media").and_then(Value::as_str),
                        None,
                        None,
                        "text",
                    )
                })
                .collect();
            let len = results.len() as u64;
            (results, Some(len), None)
        }
        "xquik" => {
            let items = raw
                .get("tweets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    let username = it
                        .pointer("/author/username")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let author_name = it
                        .pointer("/author/name")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let tweet_id = it
                        .get("id")
                        .and_then(|v| {
                            v.as_str()
                                .map(str::to_string)
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                        })
                        .unwrap_or_default();
                    let url = if !username.is_empty() && !tweet_id.is_empty() {
                        format!("https://x.com/{username}/status/{tweet_id}")
                    } else if !tweet_id.is_empty() {
                        format!("https://x.com/i/web/status/{tweet_id}")
                    } else {
                        String::new()
                    };
                    let author = if !username.is_empty() {
                        Some(format!("@{username}"))
                    } else if !author_name.is_empty() {
                        Some(author_name.to_string())
                    } else {
                        None
                    };
                    let title = match &author {
                        Some(a) => format!("{a} on X"),
                        None => "X post".to_string(),
                    };
                    let text = it.get("text").and_then(Value::as_str).unwrap_or("");
                    let image_url = it.get("media").and_then(Value::as_array).and_then(|m| {
                        m.iter()
                            .find_map(|x| x.get("mediaUrl").and_then(Value::as_str))
                    });
                    make_search_result(
                        "xquik",
                        &title,
                        &url,
                        text,
                        i,
                        &now_iso,
                        None,
                        it.get("createdAt").and_then(Value::as_str),
                        None,
                        author.as_deref(),
                        Some("x_post"),
                        image_url,
                        Some(text),
                        "text",
                    )
                })
                .collect();
            let next_cursor = raw
                .get("next_cursor")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let pagination = json!({
                "has_more": raw.get("has_next_page").and_then(Value::as_bool) == Some(true),
                "next_cursor": next_cursor,
            });
            (results, None, Some(pagination))
        }
        "desearch" => {
            let items = raw
                .get("data")
                .or_else(|| raw.get("results"))
                .and_then(Value::as_array)
                .or_else(|| raw.as_array())
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    make_search_result(
                        "desearch",
                        it.get("title")
                            .or_else(|| it.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        it.get("link")
                            .or_else(|| it.get("url"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        it.get("snippet")
                            .or_else(|| it.get("text"))
                            .or_else(|| it.get("description"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        i,
                        &now_iso,
                        None,
                        it.get("created_at")
                            .or_else(|| it.get("date"))
                            .and_then(Value::as_str),
                        None,
                        it.get("author").and_then(Value::as_str),
                        Some(search_type),
                        None,
                        None,
                        "text",
                    )
                })
                .collect();
            (results, None, None)
        }
        "tinyfish" => {
            let items = raw
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    let authors = it.get("authors").and_then(Value::as_array).map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    });
                    make_search_result(
                        "tinyfish",
                        it.get("title").and_then(Value::as_str).unwrap_or(""),
                        it.get("url").and_then(Value::as_str).unwrap_or(""),
                        it.get("snippet")
                            .or_else(|| it.get("content"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        i,
                        &now_iso,
                        None,
                        it.get("date").and_then(Value::as_str),
                        None,
                        authors.as_deref(),
                        it.get("publisher").and_then(Value::as_str),
                        None,
                        None,
                        "text",
                    )
                })
                .collect();
            let total = raw.get("total_results").and_then(Value::as_u64);
            (results, total, None)
        }
        "serper" => {
            let items = if search_type == "news" {
                raw.get("news")
            } else {
                raw.get("organic")
            }
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    make_search_result(
                        "serper",
                        it.get("title").and_then(Value::as_str).unwrap_or(""),
                        it.get("link").and_then(Value::as_str).unwrap_or(""),
                        it.get("snippet")
                            .or_else(|| it.get("description"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        i,
                        &now_iso,
                        None,
                        it.get("date").and_then(Value::as_str),
                        None,
                        None,
                        None,
                        None,
                        None,
                        "text",
                    )
                })
                .collect();
            let total = raw
                .pointer("/searchParameters/totalResults")
                .and_then(Value::as_u64);
            (results, total, None)
        }
        "brave-search" => {
            let container = if search_type == "news" {
                raw.get("news").unwrap_or(raw)
            } else {
                raw.get("web").unwrap_or(raw)
            };
            let items = container
                .get("results")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    make_search_result(
                        "brave-search",
                        it.get("title").and_then(Value::as_str).unwrap_or(""),
                        it.get("url").and_then(Value::as_str).unwrap_or(""),
                        it.get("description").and_then(Value::as_str).unwrap_or(""),
                        i,
                        &now_iso,
                        None,
                        it.get("page_age")
                            .or_else(|| it.get("age"))
                            .and_then(Value::as_str),
                        it.pointer("/meta_url/favicon")
                            .or_else(|| it.get("favicon"))
                            .and_then(Value::as_str),
                        None,
                        None,
                        None,
                        None,
                        "text",
                    )
                })
                .collect();
            let total = container.get("totalCount").and_then(Value::as_u64);
            (results, total, None)
        }
        "youcom" => {
            let items = raw
                .pointer(if search_type == "news" {
                    "/results/news"
                } else {
                    "/results/web"
                })
                .or_else(|| raw.get("hits"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    let snippet = it
                        .get("snippets")
                        .and_then(Value::as_array)
                        .and_then(|s| s.iter().find_map(Value::as_str))
                        .or_else(|| it.get("description").and_then(Value::as_str))
                        .unwrap_or("");
                    let (full_text, fmt) =
                        if let Some(md) = it.get("markdown").and_then(Value::as_str) {
                            (Some(md), "markdown")
                        } else if let Some(html) = it.get("html").and_then(Value::as_str) {
                            (Some(html), "html")
                        } else {
                            (None, "text")
                        };
                    make_search_result(
                        "youcom",
                        it.get("title").and_then(Value::as_str).unwrap_or(""),
                        it.get("url").and_then(Value::as_str).unwrap_or(""),
                        snippet,
                        i,
                        &now_iso,
                        None,
                        it.get("page_age").and_then(Value::as_str),
                        it.get("favicon_url").and_then(Value::as_str),
                        None,
                        Some(search_type),
                        it.get("thumbnail_url").and_then(Value::as_str),
                        full_text,
                        fmt,
                    )
                })
                .collect();
            let len = results.len() as u64;
            (results, Some(len), None)
        }
        _ => {
            let items = raw
                .get("results")
                .or_else(|| raw.get("organic"))
                .or_else(|| raw.get("organic_results"))
                .or_else(|| raw.get("top_stories"))
                .or_else(|| raw.get("items"))
                .or_else(|| raw.get("hits"))
                .or_else(|| raw.get("data"))
                .or_else(|| raw.get("search_result"))
                .and_then(Value::as_array)
                .or_else(|| raw.as_array())
                .cloned()
                .unwrap_or_default();
            let results: Vec<Value> = items
                .iter()
                .enumerate()
                .map(|(i, it)| {
                    let snippet = it
                        .get("highlights")
                        .and_then(Value::as_array)
                        .and_then(|h| h.first().and_then(Value::as_str))
                        .or_else(|| it.get("content").and_then(Value::as_str))
                        .or_else(|| it.get("snippet").and_then(Value::as_str))
                        .or_else(|| it.get("description").and_then(Value::as_str))
                        .or_else(|| it.get("text").and_then(Value::as_str))
                        .unwrap_or("");
                    let full_text = it
                        .get("raw_content")
                        .or_else(|| it.get("text"))
                        .or_else(|| {
                            if provider == "linkup" || provider == "ollama-search" {
                                it.get("content")
                            } else {
                                None
                            }
                        })
                        .and_then(Value::as_str);
                    make_search_result(
                        provider,
                        it.get("title")
                            .or_else(|| it.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        it.get("url")
                            .or_else(|| it.get("link"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        snippet,
                        i,
                        &now_iso,
                        it.get("score").and_then(Value::as_f64),
                        it.get("published_date")
                            .or_else(|| it.get("publishedDate"))
                            .or_else(|| it.get("published_at"))
                            .or_else(|| it.get("date"))
                            .or_else(|| it.get("last_updated"))
                            .and_then(Value::as_str),
                        it.get("favicon").and_then(Value::as_str),
                        it.get("author")
                            .or_else(|| it.get("source"))
                            .and_then(Value::as_str),
                        it.get("type")
                            .or_else(|| it.get("source"))
                            .and_then(Value::as_str),
                        it.get("image")
                            .or_else(|| it.get("image_url"))
                            .or_else(|| it.get("thumbnail"))
                            .and_then(Value::as_str),
                        full_text,
                        "text",
                    )
                })
                .collect();
            let len = results.len() as u64;
            (results, Some(len), None)
        }
    }
}

// ── Chat-based Web Search (`open-sse/handlers/search/chatSearch.js`) ─────────

fn chat_search_defaults(provider: &str) -> Option<(String, String)> {
    let svc = provider_media_config(provider, "searchViaChat");
    let reg_model = svc
        .as_ref()
        .and_then(|c| c.get("defaultModel").and_then(Value::as_str))
        .map(str::to_string);
    let reg_ep = svc
        .as_ref()
        .and_then(|c| c.get("endpoint").and_then(Value::as_str))
        .map(str::to_string);
    let (def_m, def_ep) = match provider {
        "gemini" => (
            "gemini-2.5-flash",
            "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent",
        ),
        "antigravity" => (
            "gemini-2.5-flash",
            "https://daily-cloudcode-pa.googleapis.com/v1internal:generateContent",
        ),
        "openai" => ("gpt-4o-mini", "https://api.openai.com/v1/chat/completions"),
        "xai" => ("grok-4.20-reasoning", "https://api.x.ai/v1/responses"),
        "kimi" => (
            "moonshot-v1-auto",
            "https://api.moonshot.cn/v1/chat/completions",
        ),
        "minimax" => (
            "MiniMax-Text-01",
            "https://api.minimax.io/v1/chat/completions",
        ),
        "perplexity" => ("sonar", "https://api.perplexity.ai/chat/completions"),
        "perplexity-agent" => ("sonar", "https://api.perplexity.ai/v1/agent"),
        _ => return None,
    };
    Some((
        reg_model.unwrap_or_else(|| def_m.to_string()),
        reg_ep.unwrap_or_else(|| def_ep.to_string()),
    ))
}

fn expand_grounding_segment(text: &str, start_idx: usize, end_idx: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    if start_idx >= len || end_idx > len || start_idx >= end_idx {
        return String::new();
    }
    let start = start_idx.saturating_sub(150);
    let end = (end_idx + 250).min(len);
    let mut out: String = chars
        .get(start..end)
        .map(|s| s.iter().collect())
        .unwrap_or_default();
    out = out.trim().to_string();
    if start > 0 {
        if let Some(sp) = out.find(char::is_whitespace) {
            out = format!("...{}", out.get(sp..).unwrap_or("").trim_start());
        }
    }
    if end < len {
        if let Some(sp) = out.rfind(char::is_whitespace) {
            out = format!("{}...", out.get(..sp).unwrap_or("").trim_end());
        }
    }
    out.trim().to_string()
}

fn normalize_citation_entry(v: &Value) -> Option<(String, String, String, Option<String>)> {
    if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
        return Some((s.to_string(), String::new(), String::new(), None));
    }
    let obj = v.as_object()?;
    let url = obj
        .get("url")
        .or_else(|| obj.get("uri"))
        .or_else(|| obj.get("link"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let snippet = obj
        .get("snippet")
        .or_else(|| obj.get("summary"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let content = obj
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_string);
    Some((url.to_string(), title, snippet, content))
}

type ChatSearchCitation = (String, String, String, Option<String>);
type ChatSearchAnswer = (String, Vec<ChatSearchCitation>, u64);

fn extract_chat_search_answer(provider: &str, data: &Value) -> ChatSearchAnswer {
    match provider {
        "gemini" => {
            let cand = data.pointer("/candidates/0");
            let text = cand
                .and_then(|c| c.pointer("/content/parts"))
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let citations = cand
                .and_then(|c| c.pointer("/groundingMetadata/groundingChunks"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|ch| ch.get("web"))
                        .filter_map(|w| {
                            let url = w
                                .get("uri")
                                .or_else(|| w.get("url"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())?;
                            let title = w.get("title").and_then(Value::as_str).unwrap_or("");
                            Some((url.to_string(), title.to_string(), String::new(), None))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let tokens = data
                .pointer("/usageMetadata/totalTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
        "antigravity" => {
            let resp = data.get("response").unwrap_or(data);
            let cand = resp.pointer("/candidates/0");
            let text = cand
                .and_then(|c| c.pointer("/content/parts"))
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|p| p.get("text").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            let chunks = cand
                .and_then(|c| c.pointer("/groundingMetadata/groundingChunks"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let supports = cand
                .and_then(|c| c.pointer("/groundingMetadata/groundingSupports"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();

            let mut order: Vec<String> = Vec::new();
            let mut sources: HashMap<String, (String, Vec<String>, Vec<String>)> = HashMap::new();
            let mut by_idx: Vec<Option<String>> = Vec::with_capacity(chunks.len());
            for ch in &chunks {
                let web = ch.get("web");
                let u = web
                    .and_then(|w| w.get("uri").or_else(|| w.get("url")))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if u.is_empty() {
                    by_idx.push(None);
                    continue;
                }
                let url = u.to_string();
                let title = web
                    .and_then(|w| w.get("title"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if !sources.contains_key(&url) {
                    order.push(url.clone());
                    sources.insert(url.clone(), (title, Vec::new(), Vec::new()));
                }
                by_idx.push(Some(url));
            }
            for sup in &supports {
                let seg = sup.get("segment");
                let grounded = seg
                    .and_then(|s| s.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let expanded = match (
                    seg.and_then(|s| s.get("startIndex"))
                        .and_then(Value::as_u64),
                    seg.and_then(|s| s.get("endIndex")).and_then(Value::as_u64),
                ) {
                    (Some(s), Some(e)) => {
                        let ex = expand_grounding_segment(&text, s as usize, e as usize);
                        if ex.is_empty() {
                            grounded.to_string()
                        } else {
                            ex
                        }
                    }
                    _ => grounded.to_string(),
                };
                if let Some(indices) = sup.get("groundingChunkIndices").and_then(Value::as_array) {
                    for idx_v in indices {
                        if let Some(idx) = idx_v.as_u64().map(|n| n as usize) {
                            if let Some(Some(url)) = by_idx.get(idx) {
                                if let Some(entry) = sources.get_mut(url) {
                                    if !grounded.is_empty()
                                        && !entry.1.iter().any(|x| x == grounded)
                                    {
                                        entry.1.push(grounded.to_string());
                                    }
                                    if !expanded.is_empty()
                                        && !entry.2.iter().any(|x| x == &expanded)
                                    {
                                        entry.2.push(expanded.clone());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let citations = order
                .into_iter()
                .filter_map(|url| {
                    let (title, snips, ctxs) = sources.remove(&url)?;
                    let snip = if snips.is_empty() {
                        title.clone()
                    } else {
                        snips.join(" | ")
                    };
                    let ctx = if ctxs.is_empty() {
                        snip.clone()
                    } else {
                        ctxs.join("\n\n")
                    };
                    Some((url, title, snip, Some(ctx)))
                })
                .collect();
            let tokens = resp
                .pointer("/usageMetadata/totalTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
        "openai" => {
            let msg = data.pointer("/choices/0/message");
            let text = msg
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut citations: Vec<(String, String, String, Option<String>)> = msg
                .and_then(|m| m.get("annotations"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|a| a.get("url_citation"))
                        .filter_map(normalize_citation_entry)
                        .collect()
                })
                .unwrap_or_default();
            if citations.is_empty() {
                if let Some(top) = data.get("citations").and_then(Value::as_array) {
                    citations = top.iter().filter_map(normalize_citation_entry).collect();
                }
            }
            let tokens = data
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
        "xai" | "perplexity-agent" => {
            let mut text = String::new();
            let mut citations = Vec::new();
            if let Some(output) = data.get("output").and_then(Value::as_array) {
                for item in output {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for p in parts {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                text.push_str(t);
                            }
                            if let Some(anns) = p.get("annotations").and_then(Value::as_array) {
                                for a in anns {
                                    let target = if a.get("url").is_some() {
                                        Some(a)
                                    } else {
                                        a.get("url_citation")
                                    };
                                    if let Some(c) = target.and_then(normalize_citation_entry) {
                                        citations.push(c);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(results) = item.get("results").and_then(Value::as_array) {
                        for r in results {
                            if let Some(c) = normalize_citation_entry(r) {
                                citations.push(c);
                            }
                        }
                    }
                }
            }
            if citations.is_empty() {
                if let Some(top) = data.get("citations").and_then(Value::as_array) {
                    citations.extend(top.iter().filter_map(normalize_citation_entry));
                }
            }
            let tokens = data
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
        "kimi" | "minimax" => {
            let msg = data.pointer("/choices/0/message");
            let text = msg
                .and_then(|m| m.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut citations = Vec::new();
            if let Some(direct) = data.get("web_search_results").and_then(Value::as_array) {
                citations.extend(direct.iter().filter_map(normalize_citation_entry));
            }
            if citations.is_empty() {
                if let Some(calls) = msg
                    .and_then(|m| m.get("tool_calls"))
                    .and_then(Value::as_array)
                {
                    for call in calls {
                        let parsed = match call.pointer("/function/arguments") {
                            Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
                            Some(other) => Some(other.clone()),
                            None => None,
                        };
                        if let Some(p) = parsed {
                            let items = p
                                .get("search_results")
                                .or_else(|| p.get("results"))
                                .or_else(|| p.get("references"))
                                .and_then(Value::as_array);
                            if let Some(arr) = items {
                                citations.extend(arr.iter().filter_map(normalize_citation_entry));
                            }
                        }
                    }
                }
            }
            let tokens = data
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
        _ => {
            // perplexity chat completions
            let text = data
                .pointer("/choices/0/message/content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let citations = data
                .get("citations")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(normalize_citation_entry).collect())
                .unwrap_or_default();
            let tokens = data
                .pointer("/usage/total_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            (text, citations, tokens)
        }
    }
}

async fn execute_chat_search(
    state: &AppState,
    provider: &str,
    query_str: &str,
    max_results: u64,
    creds: &Credentials,
) -> Result<(Value, u64), (u16, String)> {
    let started = Instant::now();
    let Some((default_model, ep_tpl)) = chat_search_defaults(provider) else {
        return Err((400, format!("Unsupported chat-search provider: {provider}")));
    };
    let token = creds.token().filter(|s| !s.is_empty()).ok_or_else(|| {
        (
            401u16,
            "Missing credentials (apiKey or accessToken)".to_string(),
        )
    })?;

    let url = ep_tpl.replace("{model}", &default_model);
    let (hdrs, req_body): (Vec<(String, String)>, Value) = match provider {
        "gemini" => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("x-goog-api-key".into(), token.to_string()),
            ],
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": query_str }] }],
                "tools": [{ "google_search": {} }]
            }),
        ),
        "antigravity" => {
            let project_id = creds
                .project_id
                .as_deref()
                .or_else(|| creds.psd_str("projectId"))
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    (
                        401u16,
                        "Antigravity account has no projectId — reconnect the account".to_string(),
                    )
                })?;
            let ag_ua = registry::transport("antigravity")
                .and_then(|t| t.headers.get("User-Agent").cloned())
                .unwrap_or_else(|| "antigravity/hub/2.33.0 darwin/arm64".to_string());
            (
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {token}")),
                    ("User-Agent".into(), ag_ua),
                ],
                json!({
                    "project": project_id,
                    "model": default_model,
                    "userAgent": "antigravity",
                    "requestType": "search",
                    "request": {
                        "contents": [{ "role": "user", "parts": [{ "text": query_str }] }],
                        "tools": [{ "googleSearch": {} }],
                        "generationConfig": { "temperature": 1.0, "maxOutputTokens": 8192 }
                    }
                }),
            )
        }
        "openai" => {
            let mut b = json!({
                "model": default_model,
                "messages": [{ "role": "user", "content": query_str }],
            });
            if !default_model.to_ascii_lowercase().contains("search") {
                if let Some(o) = b.as_object_mut() {
                    o.insert("tools".into(), json!([{ "type": "web_search" }]));
                }
            }
            (
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Authorization".into(), format!("Bearer {token}")),
                ],
                b,
            )
        }
        "xai" => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {token}")),
            ],
            json!({
                "model": default_model,
                "input": [{ "role": "user", "content": query_str }],
                "tools": [{ "type": "web_search" }]
            }),
        ),
        "kimi" => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {token}")),
            ],
            json!({
                "model": default_model,
                "messages": [{ "role": "user", "content": query_str }],
                "tools": [{ "type": "builtin_function", "function": { "name": "$web_search" } }]
            }),
        ),
        "minimax" => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {token}")),
            ],
            json!({
                "model": default_model,
                "messages": [{ "role": "user", "content": query_str }],
                "tools": [{ "type": "web_search" }]
            }),
        ),
        "perplexity-agent" => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {token}")),
            ],
            json!({
                "model": default_model,
                "input": query_str,
                "tools": [{ "type": "web_search" }]
            }),
        ),
        _ => (
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {token}")),
            ],
            json!({
                "model": default_model,
                "messages": [{ "role": "user", "content": query_str }]
            }),
        ),
    };

    let client = state
        .http
        .client_for(&url, Some(creds))
        .map_err(|e| (502u16, e))?;
    let mut req = client
        .post(&url)
        .body(serde_json::to_vec(&req_body).unwrap_or_default());
    for (k, v) in &hdrs {
        req = req.header(k.as_str(), v.as_str());
    }
    let up_start = Instant::now();
    let resp = tokio::time::timeout(Duration::from_millis(SEARCH_GLOBAL_TIMEOUT_MS), req.send())
        .await
        .map_err(|_| (504u16, "Upstream timeout".to_string()))?
        .map_err(|e| (502u16, format!("Network error: {e}")))?;
    let upstream_ms = up_start.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let raw_text = resp.text().await.unwrap_or_default();
    let data: Value = serde_json::from_str(&raw_text).map_err(|_| {
        (
            502u16,
            format!("Invalid upstream response (status {status})"),
        )
    })?;
    if !(200..300).contains(&status) {
        let msg = data
            .pointer("/error/message")
            .or_else(|| data.get("error"))
            .or_else(|| data.get("message"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Upstream HTTP {status}"));
        return Err((status, msg));
    }

    let (answer_text, citations, llm_tokens) = extract_chat_search_answer(provider, &data);
    let now_iso = chrono::Utc::now().to_rfc3339();
    let limit = max_results.clamp(1, 50) as usize;
    let results: Vec<Value> = citations
        .into_iter()
        .take(limit)
        .enumerate()
        .map(|(i, (u, title, snippet, content))| {
            json!({
                "title": title,
                "url": u,
                "snippet": snippet,
                "position": i + 1,
                "score": Value::Null,
                "published_at": Value::Null,
                "favicon_url": Value::Null,
                "content": content,
                "metadata": {},
                "citation": { "provider": provider, "retrieved_at": now_iso, "rank": i + 1 },
                "provider_raw": Value::Null,
            })
        })
        .collect();

    Ok((
        json!({
            "provider": provider,
            "query": query_str,
            "results": results,
            "answer": { "source": provider, "text": answer_text, "model": default_model },
            "usage": { "queries_used": 1, "search_cost_usd": 0, "llm_tokens": llm_tokens },
            "metrics": {
                "response_time_ms": started.elapsed().as_millis() as u64,
                "upstream_latency_ms": upstream_ms,
                "total_results_available": Value::Null,
            },
            "errors": []
        }),
        llm_tokens,
    ))
}

async fn execute_dedicated_search_attempt(
    state: &AppState,
    provider: &str,
    query_str: &str,
    max_results: u64,
    body: &Value,
    creds: &Credentials,
) -> Result<(Value, f64), (u16, String)> {
    let started = Instant::now();
    let cfg = provider_media_config(provider, "searchConfig");
    let cost_per_query = cfg
        .as_ref()
        .and_then(|c| c.get("costPerQuery").and_then(Value::as_f64));
    let credits_per_result = cfg
        .as_ref()
        .and_then(|c| c.get("creditsPerResult").and_then(Value::as_f64));
    let timeout_ms = cfg
        .as_ref()
        .and_then(|c| c.get("timeoutMs").and_then(Value::as_u64))
        .unwrap_or(10_000)
        .min(SEARCH_GLOBAL_TIMEOUT_MS);

    let (url, method, extra_headers, req_body) = build_dedicated_search_request(
        provider,
        query_str,
        max_results,
        body,
        creds,
        state.config.searxng_url.as_deref(),
    )
    .map_err(|e| (400u16, e))?;

    let client = state
        .http
        .client_for(&url, Some(creds))
        .map_err(|e| (502u16, e))?;
    let mut req = if method == "GET" {
        client.get(&url)
    } else {
        client.post(&url).header("Content-Type", "application/json")
    };
    for (k, v) in &extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(b) = req_body {
        req = req.body(serde_json::to_vec(&b).unwrap_or_default());
    }

    let resp = tokio::time::timeout(Duration::from_millis(timeout_ms), req.send())
        .await
        .map_err(|_| (504u16, format!("{provider} search timed out")))?
        .map_err(|e| (502u16, format!("{provider} search failed: {e}")))?;
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let raw_text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let tok = creds.token().unwrap_or("");
        let safe = if tok.len() >= 8 {
            raw_text.replace(tok, "[redacted]")
        } else {
            raw_text
        };
        let preview: String = safe.chars().take(200).collect();
        return Err((status, format!("{provider} returned {status}: {preview}")));
    }

    let raw_json: Value = if ct.contains("text/event-stream") || raw_text.starts_with("data:") {
        parse_tinyfish_sse_result(&raw_text)
            .or_else(|| serde_json::from_str::<Value>(&raw_text).ok())
            .unwrap_or_else(|| json!({}))
    } else {
        serde_json::from_str::<Value>(&raw_text).unwrap_or_else(|_| json!({}))
    };

    let search_type = body
        .get("search_type")
        .and_then(Value::as_str)
        .unwrap_or("web");
    let (mut results, total_available, pagination) =
        normalize_dedicated_search_response(provider, &raw_json, search_type);
    if provider == "tinyfish" {
        if let Some(off) = body
            .get("offset")
            .and_then(Value::as_u64)
            .filter(|&v| v > 0)
        {
            let page_off = (off % 10) as usize;
            if page_off < results.len() {
                results = results.split_off(page_off);
            } else {
                results.clear();
            }
        }
    }
    results.truncate(max_results as usize);

    let elapsed = started.elapsed().as_millis() as u64;
    let mut usage = json!({
        "queries_used": 1,
        "search_cost_usd": cost_per_query,
    });
    if let Some(cpr) = credits_per_result.filter(|v| v.is_finite()) {
        if let Some(o) = usage.as_object_mut() {
            o.insert(
                "provider_credits_used".into(),
                json!((results.len() as f64) * cpr),
            );
        }
    }
    let mut payload = json!({
        "provider": provider,
        "query": query_str,
        "results": results,
        "answer": raw_json.get("answer").cloned().unwrap_or(Value::Null),
        "usage": usage,
        "metrics": {
            "response_time_ms": elapsed,
            "upstream_latency_ms": elapsed,
            "total_results_available": total_available,
        },
        "errors": []
    });
    if let Some(pg) = pagination {
        if let Some(o) = payload.as_object_mut() {
            o.insert("pagination".into(), pg);
        }
    }
    Ok((payload, cost_per_query.unwrap_or(0.0)))
}

async fn handle_single_provider_search(
    state: &AppState,
    body: &Value,
    provider_input: &str,
    query_str: &str,
    max_results: u64,
    api_key: Option<&str>,
) -> Response {
    let global_start = Instant::now();
    let provider_id = registry::resolve_provider_alias(
        provider_input.split('/').next().unwrap_or(provider_input),
    );
    let has_dedicated = provider_media_config(&provider_id, "searchConfig").is_some()
        || ALL_DEDICATED_SEARCH_PROVIDERS.contains(&provider_id.as_str());
    let has_chat_search = chat_search_defaults(&provider_id).is_some();
    if !has_dedicated && !has_chat_search {
        return error_response(
            400,
            &format!("Provider {provider_id} does not support web search"),
            &[],
        );
    }

    // No-auth provider (`searxng`)
    if provider_id == "searxng" {
        let creds = match state
            .credentials
            .get_provider_credentials(&state.db, "searxng", &HashSet::new(), None)
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            _ => Credentials::default(),
        };
        return match execute_dedicated_search_attempt(
            state,
            "searxng",
            query_str,
            max_results,
            body,
            &creds,
        )
        .await
        {
            Ok((data, cost)) => {
                record_media_usage(
                    state,
                    "searxng",
                    "websearch",
                    None,
                    api_key,
                    "/v1/search",
                    Map::new(),
                    cost,
                )
                .await;
                json_response(
                    200,
                    &data,
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                )
            }
            Err((st, msg)) => error_response(st, &msg, &[]),
        };
    }

    let fallback_cred_provider: Option<String> = registry::entry(&provider_id)
        .and_then(|e| e.extra.get("credentialFallback").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| {
            if provider_id == "ollama-search" {
                Some("ollama".to_string())
            } else {
                None
            }
        });
    let lock_key = format!("websearch:{provider_id}");
    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err: Option<String> = None;

    loop {
        let mut cred_owner = provider_id.clone();
        let lookup = state
            .credentials
            .get_provider_credentials(&state.db, &provider_id, &excluded, Some(&lock_key))
            .await;
        let lookup = match lookup {
            Ok(CredentialLookup::None) => {
                if let Some(ref fb_prov) = fallback_cred_provider {
                    cred_owner = fb_prov.clone();
                    state
                        .credentials
                        .get_provider_credentials(&state.db, fb_prov, &excluded, Some(&lock_key))
                        .await
                } else {
                    Ok(CredentialLookup::None)
                }
            }
            other => other,
        };

        let mut creds = match lookup {
            Ok(CredentialLookup::Found(c)) => *c,
            Ok(CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                last_error: db_err,
                last_error_code,
            }) => {
                let msg = last_err
                    .or(db_err)
                    .unwrap_or_else(|| "Unavailable".to_string());
                let st = last_status.or(last_error_code).unwrap_or(503);
                return unavailable_response(
                    st,
                    &format!("[{provider_id}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            Ok(CredentialLookup::None) => {
                if excluded.is_empty() {
                    return error_response(
                        400,
                        &format!("No credentials for provider: {provider_id}"),
                        &[],
                    );
                }
                return error_response(
                    last_status.unwrap_or(503),
                    last_err.as_deref().unwrap_or("All accounts unavailable"),
                    &[],
                );
            }
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        check_and_refresh_token(&state.db, &state.http, &cred_owner, &mut creds).await;

        let attempt_res: Result<(Value, f64, u64), (u16, String)> = if has_dedicated {
            match execute_dedicated_search_attempt(
                state,
                &provider_id,
                query_str,
                max_results,
                body,
                &creds,
            )
            .await
            {
                Ok((val, cost)) => Ok((val, cost, 0)),
                Err((st, msg)) => {
                    // Automatic failover to chatSearch when dedicated fails with a retriable status
                    if !matches!(st, 400 | 401 | 403 | 404)
                        && has_chat_search
                        && global_start.elapsed().as_millis() < u128::from(SEARCH_GLOBAL_TIMEOUT_MS)
                    {
                        match execute_chat_search(
                            state,
                            &provider_id,
                            query_str,
                            max_results,
                            &creds,
                        )
                        .await
                        {
                            Ok((val, toks)) => Ok((val, 0.0, toks)),
                            Err(_) => Err((st, msg)),
                        }
                    } else {
                        Err((st, msg))
                    }
                }
            }
        } else {
            execute_chat_search(state, &provider_id, query_str, max_results, &creds)
                .await
                .map(|(val, toks)| (val, 0.0, toks))
        };

        match attempt_res {
            Ok((data, cost, llm_tokens)) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let _ = clear_account_error(&state.db, &creds, Some(&lock_key)).await;
                }
                let mut toks = Map::new();
                if llm_tokens > 0 {
                    toks.insert("total_tokens".into(), json!(llm_tokens));
                }
                record_media_usage(
                    state,
                    &provider_id,
                    "websearch",
                    Some(&conn_id),
                    api_key,
                    "/v1/search",
                    toks,
                    cost,
                )
                .await;
                return json_response(
                    200,
                    &data,
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                );
            }
            Err((st, msg)) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let should_fb = mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        st,
                        &msg,
                        Some(&cred_owner),
                        Some(&lock_key),
                        None,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false);
                    if should_fb {
                        excluded.insert(conn_id);
                        last_status = Some(st);
                        last_err = Some(msg);
                        continue;
                    }
                }
                return error_response(st, &msg, &[]);
            }
        }
    }
}

/// Expanded `POST /v1/search` supporting all 16 dedicated search providers + 8 chatSearch
/// providers + automatic chatSearch failover + `webSearch` combo expansion + account rotation +
/// `websearch:{id}` locks + usage tracking.
pub async fn handle_web_search_expanded(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(headers, query);
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(ref key) = api_key else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let Some(raw_q) = body
        .get("query")
        .or_else(|| body.get("q"))
        .and_then(Value::as_str)
    else {
        return error_response(400, "Missing 'query' field", &[]);
    };
    let query_str = match sanitize_search_query(raw_q) {
        Ok(q) => q,
        Err(msg) => return error_response(400, &msg, &[]),
    };
    let max_results = body
        .get("max_results")
        .or_else(|| body.get("maxResults"))
        .or_else(|| body.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 50);

    let provider_input = body
        .get("provider")
        .or_else(|| body.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some(ref p_in) = provider_input {
        if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
            if let Ok(Some(denied)) = ctx.enforce_provider(&state.db, p_in).await {
                return denied;
            }
        }
        // Combo expansion (`src/sse/handlers/search.js:73-94`)
        if let Ok(Some(combo_models)) = get_combo_models(&state.db, p_in).await {
            let (strategy, sticky_limit) = resolve_combo_strategy(&settings, p_in);
            return handle_combo_chat(
                &state.combo_rotation,
                p_in,
                &combo_models,
                &strategy,
                sticky_limit,
                |target_prov| {
                    let b = body.clone();
                    let q = query_str.clone();
                    let ak = api_key.clone();
                    async move {
                        handle_single_provider_search(
                            state,
                            &b,
                            &target_prov,
                            &q,
                            max_results,
                            ak.as_deref(),
                        )
                        .await
                    }
                },
            )
            .await;
        }
        return handle_single_provider_search(
            state,
            &body,
            p_in,
            &query_str,
            max_results,
            api_key.as_deref(),
        )
        .await;
    }

    // Auto-select: try dedicated search providers with active credentials first, then chatSearch fallback!
    let mut auto_candidates: Vec<String> = Vec::new();
    for &cand in ALL_DEDICATED_SEARCH_PROVIDERS {
        let lk = format!("websearch:{cand}");
        if cand == "searxng" && state.config.searxng_url.is_some() {
            auto_candidates.push("searxng".to_string());
            continue;
        }
        let has_creds = matches!(
            state
                .credentials
                .get_provider_credentials(&state.db, cand, &HashSet::new(), Some(&lk))
                .await,
            Ok(CredentialLookup::Found(_))
        ) || (cand == "ollama-search"
            && matches!(
                state
                    .credentials
                    .get_provider_credentials(&state.db, "ollama", &HashSet::new(), Some(&lk))
                    .await,
                Ok(CredentialLookup::Found(_))
            ));
        if has_creds {
            auto_candidates.push(cand.to_string());
        }
    }
    for &cand in CHAT_SEARCH_PROVIDERS {
        if auto_candidates.iter().any(|c| c == cand) {
            continue;
        }
        let lk = format!("websearch:{cand}");
        if matches!(
            state
                .credentials
                .get_provider_credentials(&state.db, cand, &HashSet::new(), Some(&lk))
                .await,
            Ok(CredentialLookup::Found(_))
        ) {
            auto_candidates.push(cand.to_string());
        }
    }

    if auto_candidates.is_empty() {
        return error_response(404, "No active search provider credentials configured", &[]);
    }

    let mut key_ctx = get_key_access_context(&state.db, headers, query)
        .await
        .ok()
        .flatten();
    let mut last_resp: Option<Response> = None;
    for cand in auto_candidates {
        if let Some(ctx) = key_ctx.as_mut() {
            if let Ok(Some(_denied)) = ctx.enforce_provider(&state.db, &cand).await {
                continue;
            }
        }
        let resp = handle_single_provider_search(
            state,
            &body,
            &cand,
            &query_str,
            max_results,
            api_key.as_deref(),
        )
        .await;
        if resp.status().is_success() {
            return resp;
        }
        last_resp = Some(resp);
    }
    last_resp.unwrap_or_else(|| {
        error_response(
            403,
            "No allowed search provider available for this API key",
            &[],
        )
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Expanded Web Fetch (6 Providers + Jina noAuth JSON + Combos + Auto-Select)
// ─────────────────────────────────────────────────────────────────────────────

const AUTO_FETCH_PROVIDERS: &[&str] = &[
    "firecrawl",
    "tavily",
    "exa",
    "tinyfish",
    "ollama",
    "jina-reader",
];

fn parse_jina_title(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed
            .strip_prefix("Title:")
            .or_else(|| trimmed.strip_prefix("title:"))
        {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

/// Build the `jina-reader` HTTP request returning JSON (`Accept: application/json`)
/// and supporting no-auth execution when `token` is `None` or empty.
pub fn build_jina_reader_request(
    url_to_fetch: &str,
    format: &str,
    token: Option<&str>,
) -> (String, &'static str, Vec<(String, String)>, Value) {
    let mut headers = vec![
        ("Accept".to_string(), "application/json".to_string()),
        ("Content-Type".to_string(), "application/json".to_string()),
        ("x-respond-with".to_string(), format.to_string()),
    ];
    if let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) {
        headers.push(("Authorization".to_string(), format!("Bearer {tok}")));
    }
    (
        "https://r.jina.ai/".to_string(),
        "POST",
        headers,
        json!({ "url": url_to_fetch }),
    )
}

async fn execute_provider_fetch_once(
    state: &AppState,
    prov: &str,
    url_to_fetch: &str,
    format: &str,
    max_chars: usize,
    creds: Option<&Credentials>,
) -> Result<(Value, f64), (u16, String)> {
    let started = Instant::now();
    let cfg = provider_media_config(prov, "fetchConfig");
    let cost_per_query = cfg
        .as_ref()
        .and_then(|c| c.get("costPerQuery").and_then(Value::as_f64));
    let timeout_ms = cfg
        .as_ref()
        .and_then(|c| c.get("timeoutMs").and_then(Value::as_u64))
        .unwrap_or(20_000);
    let tok = creds.and_then(|c| c.token()).unwrap_or("").to_string();

    let (ep, method, hdrs, body): (String, &str, Vec<(String, String)>, Option<Value>) = match prov
    {
        "firecrawl" => {
            let u = cfg
                .as_ref()
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
                .unwrap_or("https://api.firecrawl.dev/v1/scrape")
                .to_string();
            let mut h = Vec::new();
            if !tok.is_empty() {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            (
                u,
                "POST",
                h,
                Some(json!({ "url": url_to_fetch, "formats": [format] })),
            )
        }
        "jina-reader" | "jina-ai" => {
            let (u, m, h, b) = build_jina_reader_request(
                url_to_fetch,
                format,
                if tok.is_empty() {
                    None
                } else {
                    Some(tok.as_str())
                },
            );
            (u, m, h, Some(b))
        }
        "tavily" => (
            "https://api.tavily.com/extract".into(),
            "POST",
            vec![("Authorization".into(), format!("Bearer {tok}"))],
            Some(json!({
                "urls": [url_to_fetch],
                "extract_depth": "basic",
                "format": format,
            })),
        ),
        "exa" => (
            "https://api.exa.ai/contents".into(),
            "POST",
            vec![("x-api-key".into(), tok)],
            Some(json!({ "ids": [url_to_fetch], "text": true })),
        ),
        "tinyfish" => {
            if !matches!(format, "markdown" | "html") {
                return Err((400, format!("Unsupported TinyFish format: {format}")));
            }
            let custom_base = creds
                .and_then(|c| c.psd_str("baseUrl"))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(cb) =
                custom_base.filter(|s| s.contains("agent.tinyfish.ai") || s.ends_with("run-sse"))
            {
                let sse_url = if cb.ends_with("run-sse") {
                    cb.to_string()
                } else {
                    format!("{}/v1/automation/run-sse", cb.trim_end_matches('/'))
                };
                (
                    sse_url,
                    "POST",
                    vec![
                        (
                            "Accept".into(),
                            "text/event-stream, application/json".into(),
                        ),
                        ("X-API-Key".into(), tok),
                    ],
                    Some(json!({
                        "url": url_to_fetch,
                        "goal": format!("Extract page title and full main content as {format} JSON {{title, text}}"),
                    })),
                )
            } else {
                let u = cfg
                    .as_ref()
                    .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
                    .unwrap_or("https://api.fetch.tinyfish.ai")
                    .to_string();
                (
                    u,
                    "POST",
                    vec![
                        (
                            "Accept".into(),
                            "application/json, text/event-stream".into(),
                        ),
                        ("X-API-Key".into(), tok),
                    ],
                    Some(json!({ "urls": [url_to_fetch], "format": format })),
                )
            }
        }
        "ollama" | "ollama-search" => {
            let u = cfg
                .as_ref()
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
                .unwrap_or("https://ollama.com/api/web_fetch")
                .to_string();
            let mut h = Vec::new();
            if !tok.is_empty() {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            (u, "POST", h, Some(json!({ "url": url_to_fetch })))
        }
        _ => return Err((400, format!("Unsupported fetch provider: {prov}"))),
    };

    let client = state.http.client_for(&ep, creds).map_err(|e| (502u16, e))?;
    let mut req = if method == "GET" {
        client.get(&ep)
    } else {
        client.post(&ep).header("Content-Type", "application/json")
    };
    for (k, v) in &hdrs {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(b) = body {
        req = req.body(serde_json::to_vec(&b).unwrap_or_default());
    }
    let up_start = Instant::now();
    let resp = tokio::time::timeout(Duration::from_millis(timeout_ms), req.send())
        .await
        .map_err(|_| (504u16, format!("{prov} web fetch timed out")))?
        .map_err(|e| (502u16, format!("{prov} web fetch failed: {e}")))?;
    let upstream_ms = up_start.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text_raw = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, text_raw));
    }

    let parsed_val: Option<Value> =
        if ct.contains("text/event-stream") || text_raw.starts_with("data:") {
            parse_tinyfish_sse_result(&text_raw)
                .or_else(|| serde_json::from_str::<Value>(&text_raw).ok())
        } else {
            serde_json::from_str::<Value>(&text_raw).ok()
        };

    if prov == "tinyfish" {
        if let Some(ref v) = parsed_val {
            if let Some(err_obj) = v.pointer("/errors/0") {
                let est = err_obj.get("status").and_then(Value::as_u64).unwrap_or(502) as u16;
                let emsg = err_obj
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                return Err((est, format!("TinyFish fetch failed: {emsg}")));
            }
        }
    }

    let (title, extracted, links, author, published_at, language) = if let Some(v) = parsed_val {
        let title = v
            .pointer("/data/metadata/title")
            .or_else(|| v.pointer("/data/title"))
            .or_else(|| v.pointer("/results/0/title"))
            .or_else(|| v.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let content = v
            .pointer(&format!("/data/{format}"))
            .or_else(|| v.pointer("/data/content"))
            .or_else(|| v.pointer("/data/markdown"))
            .or_else(|| v.pointer("/data/html"))
            .or_else(|| v.pointer("/results/0/raw_content"))
            .or_else(|| v.pointer("/results/0/text"))
            .or_else(|| v.get("content"))
            .or_else(|| v.get("text"))
            .and_then(Value::as_str)
            .unwrap_or(&text_raw)
            .to_string();
        let links = v
            .pointer("/results/0/links")
            .or_else(|| v.get("links"))
            .filter(|l| l.is_array())
            .cloned();
        let author = v
            .pointer("/results/0/author")
            .and_then(Value::as_str)
            .map(str::to_string);
        let pub_at = v
            .pointer("/results/0/published_date")
            .and_then(Value::as_str)
            .map(str::to_string);
        let lang = v
            .pointer("/results/0/language")
            .and_then(Value::as_str)
            .map(str::to_string);
        (title, content, links, author, pub_at, lang)
    } else {
        let title = if matches!(prov, "jina-reader" | "jina-ai") {
            parse_jina_title(&text_raw)
        } else {
            None
        };
        (title, text_raw, None, None, None, None)
    };

    let truncated: String = extracted.chars().take(max_chars).collect();
    let mut payload = json!({
        "provider": prov,
        "url": url_to_fetch,
        "title": title,
        "content": { "format": format, "text": truncated, "length": truncated.len() },
        "metadata": {
            "author": author,
            "published_at": published_at,
            "language": language,
        },
        "usage": { "fetch_cost_usd": cost_per_query },
        "metrics": {
            "response_time_ms": started.elapsed().as_millis() as u64,
            "upstream_latency_ms": upstream_ms,
        }
    });
    if let Some(l) = links {
        if let Some(o) = payload.as_object_mut() {
            o.insert("links".into(), l);
        }
    }
    Ok((payload, cost_per_query.unwrap_or(0.0)))
}

async fn handle_single_provider_fetch(
    state: &AppState,
    prov_raw: &str,
    url_to_fetch: &str,
    format: &str,
    max_chars: usize,
    api_key: Option<&str>,
) -> Option<Response> {
    let prov = registry::resolve_provider_alias(prov_raw.split('/').next().unwrap_or(prov_raw));
    if !matches!(
        prov.as_str(),
        "firecrawl"
            | "jina-reader"
            | "jina-ai"
            | "tavily"
            | "exa"
            | "tinyfish"
            | "ollama"
            | "ollama-search"
    ) {
        return None;
    }

    let lock_key = format!("webfetch:{prov}");
    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err: Option<String> = None;

    loop {
        let creds_opt = match state
            .credentials
            .get_provider_credentials(&state.db, &prov, &excluded, Some(&lock_key))
            .await
        {
            Ok(CredentialLookup::Found(c)) => Some(*c),
            Ok(CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                last_error: db_err,
                last_error_code,
            }) => {
                let msg = last_err
                    .or(db_err)
                    .unwrap_or_else(|| "Unavailable".to_string());
                let st = last_status.or(last_error_code).unwrap_or(503);
                return Some(unavailable_response(
                    st,
                    &format!("[{prov}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                ));
            }
            Ok(CredentialLookup::None) => {
                // `jina-reader` works without any DB connection (noAuth fallback)
                if excluded.is_empty() && matches!(prov.as_str(), "jina-reader" | "jina-ai") {
                    None
                } else if !excluded.is_empty() {
                    return Some(error_response(
                        last_status.unwrap_or(503),
                        last_err.as_deref().unwrap_or("All accounts unavailable"),
                        &[],
                    ));
                } else {
                    return None;
                }
            }
            Err(_) => return None,
        };

        let mut creds_mut = creds_opt;
        if let Some(ref mut c) = creds_mut {
            check_and_refresh_token(&state.db, &state.http, &prov, c).await;
        }
        let conn_id = creds_mut
            .as_ref()
            .and_then(|c| c.connection_id.clone())
            .unwrap_or_default();

        match execute_provider_fetch_once(
            state,
            &prov,
            url_to_fetch,
            format,
            max_chars,
            creds_mut.as_ref(),
        )
        .await
        {
            Ok((payload, cost)) => {
                if let Some(ref c) = creds_mut {
                    if !conn_id.is_empty() && conn_id != "noauth" {
                        let _ = clear_account_error(&state.db, c, Some(&lock_key)).await;
                    }
                }
                record_media_usage(
                    state,
                    &prov,
                    "webfetch",
                    if conn_id.is_empty() {
                        None
                    } else {
                        Some(conn_id.as_str())
                    },
                    api_key,
                    "/v1/fetch",
                    Map::new(),
                    cost,
                )
                .await;
                return Some(json_response(
                    200,
                    &payload,
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                ));
            }
            Err((st, msg)) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let should_fb = mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        st,
                        &msg,
                        Some(&prov),
                        Some(&lock_key),
                        None,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false);
                    if should_fb {
                        excluded.insert(conn_id);
                        last_status = Some(st);
                        last_err = Some(msg);
                        continue;
                    }
                }
                return Some(error_response(st, &msg, &[]));
            }
        }
    }
}

/// Dispatch `POST /v1/web/fetch` (and `/v1/fetch`) with combo expansion, key-access enforcement,
/// multi-account rotation, `webfetch:{id}` locks, `jina-reader` noAuth JSON support, and
/// auto-provider selection when `provider_opt` is `None`.
/// Returns `None` when caller should fall back to direct SSRF-safe HTTP fetch.
pub async fn dispatch_web_fetch_providers(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    url_to_fetch: &str,
    provider_opt: Option<&str>,
    format: &str,
    max_chars: usize,
) -> Option<Response> {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(headers, query);

    if let Some(prov_in) = provider_opt {
        if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
            if let Ok(Some(denied)) = ctx.enforce_provider(&state.db, prov_in).await {
                return Some(denied);
            }
        }
        // Combo expansion (`src/sse/handlers/fetch.js:93-114`)
        if let Ok(Some(combo_models)) = get_combo_models(&state.db, prov_in).await {
            let (strategy, sticky_limit) = resolve_combo_strategy(&settings, prov_in);
            let resp = handle_combo_chat(
                &state.combo_rotation,
                prov_in,
                &combo_models,
                &strategy,
                sticky_limit,
                |target_prov| {
                    let u = url_to_fetch.to_string();
                    let fmt = format.to_string();
                    let ak = api_key.clone();
                    async move {
                        handle_single_provider_fetch(
                            state,
                            &target_prov,
                            &u,
                            &fmt,
                            max_chars,
                            ak.as_deref(),
                        )
                        .await
                        .unwrap_or_else(|| {
                            error_response(
                                404,
                                &format!("No active credentials for fetch provider: {target_prov}"),
                                &[],
                            )
                        })
                    }
                },
            )
            .await;
            return Some(resp);
        }
        return handle_single_provider_fetch(
            state,
            prov_in,
            url_to_fetch,
            format,
            max_chars,
            api_key.as_deref(),
        )
        .await;
    }

    // Auto-select configured fetch provider when none explicitly specified
    let mut key_ctx = get_key_access_context(&state.db, headers, query)
        .await
        .ok()
        .flatten();
    for &cand in AUTO_FETCH_PROVIDERS {
        let lk = format!("webfetch:{cand}");
        let has_creds = matches!(
            state
                .credentials
                .get_provider_credentials(&state.db, cand, &HashSet::new(), Some(&lk))
                .await,
            Ok(CredentialLookup::Found(_))
        );
        if !has_creds {
            continue;
        }
        if let Some(ctx) = key_ctx.as_mut() {
            if let Ok(Some(_)) = ctx.enforce_provider(&state.db, cand).await {
                continue;
            }
        }
        if let Some(resp) = handle_single_provider_fetch(
            state,
            cand,
            url_to_fetch,
            format,
            max_chars,
            api_key.as_deref(),
        )
        .await
        {
            if resp.status().is_success() {
                return Some(resp);
            }
        }
    }
    None
}

/// Dispatch `POST /v1/web/fetch` to a named fetch provider (`firecrawl`, `jina-reader`,
/// `tavily`, `exa`, `ollama`, `tinyfish`), returning `None` when caller should fall back to
/// direct SSRF-safe HTTP fetch.
pub async fn try_provider_web_fetch(
    state: &AppState,
    url_to_fetch: &str,
    provider_name: &str,
    format: &str,
    max_chars: usize,
) -> Option<Response> {
    handle_single_provider_fetch(state, provider_name, url_to_fetch, format, max_chars, None).await
}

/// Multi-provider `POST /v1/audio/transcriptions` dispatcher for non-OpenAI STT providers
/// (Deepgram raw binary, AssemblyAI upload+poll, Gemini inline_data, HuggingFace ASR).
pub async fn try_specialized_stt(
    state: &AppState,
    provider: &str,
    model: &str,
    audio_bytes: &[u8],
    audio_mime: &str,
    creds: &Credentials,
) -> Option<Response> {
    try_specialized_stt_with_opts(
        state,
        provider,
        model,
        audio_bytes,
        audio_mime,
        None,
        None,
        creds,
    )
    .await
}

/// Multi-provider `POST /v1/audio/transcriptions` dispatcher with optional `language` and `prompt`.
#[allow(clippy::too_many_arguments)] // Mirrors handleStt options cleanly across specialized providers
pub async fn try_specialized_stt_with_opts(
    state: &AppState,
    provider: &str,
    model: &str,
    audio_bytes: &[u8],
    audio_mime: &str,
    language: Option<&str>,
    prompt: Option<&str>,
    creds: &Credentials,
) -> Option<Response> {
    let tok = creds.token().unwrap_or("");
    match provider {
        "deepgram" => {
            let mut url = format!(
                "https://api.deepgram.com/v1/listen?model={}&smart_format=true&punctuate=true",
                url::form_urlencoded::byte_serialize(model.as_bytes()).collect::<String>()
            );
            if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
                url.push_str("&language=");
                url.extend(url::form_urlencoded::byte_serialize(lang.as_bytes()));
            } else {
                url.push_str("&detect_language=true");
            }
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(60),
                client
                    .post(&url)
                    .header("Authorization", format!("Token {tok}"))
                    .header("Content-Type", audio_mime)
                    .body(audio_bytes.to_vec())
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let text = data
                .pointer("/results/channels/0/alternatives/0/transcript")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(json_response(200, &json!({ "text": text }), &[]))
        }
        "assemblyai" => {
            let client = state
                .http
                .client_for("https://api.assemblyai.com/v2/upload", Some(creds))
                .ok()?;
            let up = client
                .post("https://api.assemblyai.com/v2/upload")
                .header("Authorization", tok)
                .header("Content-Type", "application/octet-stream")
                .body(audio_bytes.to_vec())
                .send()
                .await
                .ok()?;
            if !up.status().is_success() {
                return Some(error_response(
                    up.status().as_u16(),
                    &up.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let upload_url = up
                .json::<Value>()
                .await
                .ok()?
                .get("upload_url")?
                .as_str()?
                .to_string();
            let mut sub_body = Map::new();
            sub_body.insert("audio_url".into(), json!(upload_url));
            if !model.trim().is_empty() {
                sub_body.insert("speech_models".into(), json!([model.trim()]));
            }
            if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
                sub_body.insert("language_code".into(), json!(lang));
            } else {
                sub_body.insert("language_detection".into(), json!(true));
            }
            let sub = client
                .post("https://api.assemblyai.com/v2/transcript")
                .header("Authorization", tok)
                .json(&Value::Object(sub_body))
                .send()
                .await
                .ok()?;
            if !sub.status().is_success() {
                return Some(error_response(
                    sub.status().as_u16(),
                    &sub.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let tid = sub
                .json::<Value>()
                .await
                .ok()?
                .get("id")?
                .as_str()?
                .to_string();
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(120) {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(poll) = client
                    .get(format!("https://api.assemblyai.com/v2/transcript/{tid}"))
                    .header("Authorization", tok)
                    .send()
                    .await
                {
                    if let Ok(r) = poll.json::<Value>().await {
                        match r.get("status").and_then(Value::as_str) {
                            Some("completed") => {
                                return Some(json_response(
                                    200,
                                    &json!({ "text": r.get("text").and_then(Value::as_str).unwrap_or("") }),
                                    &[],
                                ));
                            }
                            Some("error") => {
                                return Some(error_response(
                                    500,
                                    r.get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("AssemblyAI error"),
                                    &[],
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some(error_response(504, "AssemblyAI timeout after 120s", &[]))
        }
        "gemini" | "google_ai_studio" => {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent"
            );
            let b64 = base64::engine::general_purpose::STANDARD.encode(audio_bytes);
            let mut instruction =
                "Generate a transcript of the speech. Return only the transcribed text, no commentary."
                    .to_string();
            if let Some(lang) = language.map(str::trim).filter(|s| !s.is_empty()) {
                instruction.push_str(&format!(" Language: {lang}."));
            }
            if let Some(p) = prompt.map(str::trim).filter(|s| !s.is_empty()) {
                instruction.push_str(&format!(" Context: {p}"));
            }
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let mut req = client.post(&url);
            if creds.api_key_str().is_some() {
                req = req.header("x-goog-api-key", tok);
            } else if !tok.is_empty() {
                req = req.header("Authorization", format!("Bearer {tok}"));
            }
            let resp = req
                .json(&json!({
                    "contents": [{
                        "parts": [
                            { "inlineData": { "mimeType": audio_mime, "data": b64 } },
                            { "text": instruction }
                        ]
                    }]
                }))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let text = data
                .pointer("/candidates/0/content/parts/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(json_response(200, &json!({ "text": text.trim() }), &[]))
        }
        "huggingface" => {
            if model.contains("..") || model.contains("//") || model.starts_with('/') {
                return Some(error_response(
                    400,
                    "Invalid HuggingFace STT model identifier",
                    &[],
                ));
            }
            let url = format!("https://router.huggingface.co/hf-inference/models/{model}");
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let resp = client
                .post(&url)
                .header("Authorization", format!("Bearer {tok}"))
                .header("Content-Type", audio_mime)
                .body(audio_bytes.to_vec())
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            Some(json_response(
                200,
                &json!({ "text": data.get("text").and_then(Value::as_str).unwrap_or("") }),
                &[],
            ))
        }
        _ => None,
    }
}

/// Extract raw file bytes and Content-Type from a multipart/form-data body for field `"file"`.
pub fn extract_multipart_file_bytes(body: &[u8], boundary: &str) -> Option<(Vec<u8>, String)> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..]
        .windows(delim_bytes.len())
        .position(|w| w == delim_bytes)
    {
        let start = pos + rel + delim_bytes.len();
        if start >= body.len() || body[start..].starts_with(b"--") {
            break;
        }
        let next_rel = body[start..]
            .windows(delim_bytes.len())
            .position(|w| w == delim_bytes)?;
        let part = &body[start..start + next_rel];
        if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_str = String::from_utf8_lossy(&part[..hdr_end]);
            if hdr_str.contains("name=\"file\"") {
                let mime = hdr_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
                    .unwrap_or_else(|| "audio/wav".to_string());
                let mut payload = &part[hdr_end + 4..];
                if payload.ends_with(b"\r\n") {
                    payload = &payload[..payload.len() - 2];
                }
                return Some((payload.to_vec(), mime));
            }
        }
        pos = start + next_rel;
    }
    None
}

/// Resolve self-hosted TTS endpoint, refusing when `baseUrl` is missing (never falling back to `api.openai.com`).
pub fn resolve_selfhosted_tts_url(creds: &Credentials) -> Result<String, &'static str> {
    let raw = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("Base URL is required for self-hosted TTS")?;
    let base = raw
        .trim_end_matches('/')
        .trim_end_matches("/v1/audio/speech")
        .trim_end_matches("/v1");
    Ok(format!("{base}/v1/audio/speech"))
}

fn parse_selfhosted_tts_model_voice(model: &str, fallback_voice: &str) -> (String, String) {
    let parts: Vec<&str> = model.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        (parts[0].to_string(), parts[1..].join("/"))
    } else if parts.len() == 1 {
        let v = if fallback_voice.is_empty() || fallback_voice == "alloy" {
            "af_heart"
        } else {
            fallback_voice
        };
        (parts[0].to_string(), v.to_string())
    } else {
        ("kokoro".to_string(), "af_heart".to_string())
    }
}

/// Apply declared `input_type` embedding defaults (`open-sse/config/embeddingParams.js`)
/// ONLY when the model declares `"input_type"` in registry `models[].params`.
pub fn apply_nvidia_embedding_defaults(provider: &str, payload: &mut Map<String, Value>) {
    let Some(model) = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return;
    };
    let alias = registry::provider_alias(provider);
    let declared = registry::models::find_model(&alias, &model)
        .or_else(|| registry::models::find_model(provider, &model))
        .and_then(|m| m.params.as_ref())
        .is_some_and(|p| p.iter().any(|k| k == "input_type"));
    if declared {
        let resolved = payload
            .get("input_type")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "query" | "passage"))
            .unwrap_or_else(|| "query".to_string());
        payload.insert("input_type".into(), json!(resolved));
    } else {
        payload.remove("input_type");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_to_wav_writes_valid_44_byte_riff_header() {
        let pcm = vec![0u8; 480];
        let wav = pcm_to_wav(&pcm, 24_000, 1, 16);
        assert_eq!(wav.len(), 44 + 480);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
            480
        );
    }

    #[test]
    fn selfhosted_tts_refuses_missing_base_url() {
        let empty = Credentials::default();
        assert_eq!(
            resolve_selfhosted_tts_url(&empty),
            Err("Base URL is required for self-hosted TTS")
        );

        let mut ok_creds = Credentials::default();
        ok_creds
            .provider_specific_data
            .insert("baseUrl".into(), json!("http://localhost:8880/v1/"));
        assert_eq!(
            resolve_selfhosted_tts_url(&ok_creds),
            Ok("http://localhost:8880/v1/audio/speech".to_string())
        );
    }

    #[test]
    fn sdwebui_canonical_provider_parses_size_and_batch_size() {
        let creds = Credentials::default();
        let body = json!({
            "prompt": "mountain sunrise",
            "size": "768x512",
            "n": 3
        });
        let (url, _, payload) = build_image_request("sdwebui", "sdxl", &body, &creds).unwrap();
        assert_eq!(url, "http://127.0.0.1:7860/sdapi/v1/txt2img");
        assert_eq!(payload["width"], json!(768));
        assert_eq!(payload["height"], json!(512));
        assert_eq!(payload["batch_size"], json!(3));

        let normalized = normalize_image_response("sdwebui", json!({ "images": ["abc123"] }));
        assert_eq!(normalized["data"][0]["b64_json"], json!("abc123"));
    }

    #[test]
    fn edge_tts_sec_ms_gec_and_ssml_builder() {
        // Two timestamps within the same 5-minute window produce the exact same uppercase SHA-256 hex token
        let t1 = generate_sec_ms_gec(1_700_000_100);
        let t2 = generate_sec_ms_gec(1_700_000_299);
        let t3 = generate_sec_ms_gec(1_700_000_400);
        assert_eq!(t1.len(), 64);
        assert!(t1
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()));
        assert_eq!(t1, t2);
        assert_ne!(t1, t3);

        let ssml = build_edge_tts_ssml(
            "Cats & dogs <run> \"fast\" 'now'",
            "en-US-AriaNeural",
            "+0%",
            "+0Hz",
            "+0%",
        );
        assert!(ssml.contains("xml:lang='en-US'"));
        assert!(ssml.contains("name='en-US-AriaNeural'"));
        assert!(ssml.contains("Cats &amp; dogs &lt;run&gt; &quot;fast&quot; &apos;now&apos;"));
    }

    #[test]
    fn rfc6455_ws_accept_key_and_frame_mask_unmask() {
        // Standard RFC 6455 §1.3 test vector
        assert_eq!(
            ws_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        let mask = [0x37, 0xfa, 0x21, 0x3d];
        let payload = b"Hello Edge TTS";
        let frame = encode_ws_frame(0x1, payload, mask);
        assert_eq!(frame[0], 0x81); // FIN + text
        assert_eq!(frame[1], 0x80 | (payload.len() as u8)); // MASK + len
        assert_eq!(&frame[2..6], &mask);
        let mut unmasked = frame[6..].to_vec();
        assert_ne!(unmasked.as_slice(), payload);
        apply_ws_mask(&mut unmasked, mask);
        assert_eq!(unmasked.as_slice(), payload);

        // Extended 16-bit payload length encoding
        let medium = vec![0xABu8; 300];
        let med_frame = encode_ws_frame(0x2, &medium, mask);
        assert_eq!(med_frame[0], 0x82);
        assert_eq!(med_frame[1], 0x80 | 126);
        assert_eq!(u16::from_be_bytes([med_frame[2], med_frame[3]]), 300);
        let mut med_out = med_frame[8..].to_vec();
        apply_ws_mask(&mut med_out, mask);
        assert_eq!(med_out, medium);
    }

    #[test]
    fn openrouter_sse_pcm_chunks_assemble_valid_wav() {
        let chunk1 = base64::engine::general_purpose::STANDARD.encode([1u8, 2, 3, 4]);
        let chunk2 = base64::engine::general_purpose::STANDARD.encode([5u8, 6, 7, 8]);
        let sse = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{chunk1}\"}}}}}}]}}\n\n\
             data: {{\"choices\":[{{\"delta\":{{\"audio\":{{\"data\":\"{chunk2}\"}}}}}}]}}\n\n\
             data: [DONE]\n\n"
        );
        let pcm = parse_openrouter_audio_sse_pcm(&sse).unwrap();
        assert_eq!(pcm, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        let wav = pcm_to_wav(&pcm, 24_000, 1, 16);
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[44..], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn google_tts_chunk_splitter_and_minimax_base_resp() {
        let long_text = format!(
            "{} {} {}",
            "First sentence with plenty of words to fill a chunk.".repeat(3),
            "Second sentence continues after the boundary.",
            "A".repeat(250)
        );
        let chunks = split_google_tts_chunks(&long_text, 200);
        assert!(chunks.len() >= 3);
        for c in &chunks {
            assert!(
                c.chars().count() <= 200,
                "chunk exceeded 200 chars: {}",
                c.len()
            );
            assert!(!c.is_empty());
        }

        assert!(check_minimax_base_resp(
            &json!({ "base_resp": { "status_code": 0, "status_msg": "success" } })
        )
        .is_ok());
        let err = check_minimax_base_resp(
            &json!({ "base_resp": { "status_code": 1004, "status_msg": "invalid api key" } }),
        )
        .unwrap_err();
        assert!(err.contains("1004"));
        assert!(err.contains("invalid api key"));
        assert!(check_minimax_base_resp(
            &json!({ "baseResp": { "statusCode": 2013, "statusMsg": "rate limit" } })
        )
        .is_err());
    }

    #[test]
    fn search_adapters_glm_xquik_desearch_tinyfish_and_jina_fetch() {
        let creds = Credentials {
            api_key: Some(crate::secret::Secret::new("test-key-1234")),
            ..Default::default()
        };

        // GLM MCP JSON-RPC payload + normalizer
        let (glm_url, glm_method, glm_hdrs, glm_body) =
            build_dedicated_search_request("glm", "rust async", 7, &json!({}), &creds, None)
                .unwrap();
        assert_eq!(glm_url, "https://api.z.ai/api/mcp/web_search_prime/mcp");
        assert_eq!(glm_method, "POST");
        assert!(glm_hdrs
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer test-key-1234"));
        let gb = glm_body.unwrap();
        assert_eq!(gb["jsonrpc"], json!("2.0"));
        assert_eq!(gb["method"], json!("tools/call"));
        assert_eq!(gb["params"]["name"], json!("web_search_prime"));
        assert_eq!(
            gb["params"]["arguments"]["search_query"],
            json!("rust async")
        );
        assert_eq!(gb["params"]["arguments"]["count"], json!(7));

        let mcp_resp = json!({
            "result": {
                "content": [{
                    "type": "text",
                    "text": "{\"results\":[{\"title\":\"Tokio\",\"link\":\"https://tokio.rs\",\"content\":\"Async runtime\"}]}"
                }]
            }
        });
        let (glm_res, _, _) = normalize_dedicated_search_response("glm", &mcp_resp, "web");
        assert_eq!(glm_res.len(), 1);
        assert_eq!(glm_res[0]["url"], json!("https://tokio.rs"));

        // Xquik GET URL + x-api-key header + normalizer
        let (xq_url, xq_method, xq_hdrs, xq_body) = build_dedicated_search_request(
            "xquik",
            "rustlang",
            10,
            &json!({ "language": "en", "provider_options": { "queryType": "Latest" } }),
            &creds,
            None,
        )
        .unwrap();
        assert_eq!(xq_method, "GET");
        assert!(xq_body.is_none());
        assert!(xq_url.starts_with("https://xquik.com/api/v1/x/tweets/search?"));
        assert!(xq_url.contains("q=rustlang"));
        assert!(xq_url.contains("limit=10"));
        assert!(xq_url.contains("queryType=Latest"));
        assert!(xq_hdrs
            .iter()
            .any(|(k, v)| k == "x-api-key" && v == "test-key-1234"));

        // Desearch multi-vertical routing + raw Authorization header
        let (ds_url, ds_method, ds_hdrs, _) = build_dedicated_search_request(
            "desearch",
            "attention mechanism",
            5,
            &json!({ "search_type": "arxiv", "offset": 10 }),
            &creds,
            None,
        )
        .unwrap();
        assert_eq!(ds_method, "GET");
        assert!(ds_url.starts_with("https://api.desearch.ai/arxiv?"));
        assert!(ds_url.contains("start=10"));
        assert!(ds_hdrs
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "test-key-1234"));

        let (ds_tw, _, _, _) = build_dedicated_search_request(
            "desearch",
            "openai",
            5,
            &json!({ "search_type": "twitter" }),
            &creds,
            None,
        )
        .unwrap();
        assert!(ds_tw.starts_with("https://api.desearch.ai/twitter?"));

        // TinyFish SSE parser
        let tf_sse = "data: {\"type\":\"PROGRESS\"}\n\ndata: {\"type\":\"COMPLETE\",\"resultJson\":{\"results\":[{\"title\":\"Docs\",\"url\":\"https://example.com\",\"snippet\":\"Hello\"}]}}\n\n";
        let tf_parsed = parse_tinyfish_sse_result(tf_sse).unwrap();
        assert_eq!(tf_parsed["results"][0]["title"], json!("Docs"));

        // Jina Reader no-auth JSON request
        let (j_url, j_method, j_hdrs, j_body) =
            build_jina_reader_request("https://example.com", "markdown", None);
        assert_eq!(j_url, "https://r.jina.ai/");
        assert_eq!(j_method, "POST");
        assert_eq!(j_body["url"], json!("https://example.com"));
        assert!(j_hdrs
            .iter()
            .any(|(k, v)| k == "Accept" && v == "application/json"));
        assert!(!j_hdrs.iter().any(|(k, _)| k == "Authorization"));

        let (_, _, j_auth_hdrs, _) =
            build_jina_reader_request("https://example.com", "markdown", Some("jina_tok"));
        assert!(j_auth_hdrs
            .iter()
            .any(|(k, v)| k == "Authorization" && v == "Bearer jina_tok"));
    }

    #[test]
    fn bfl_fal_poll_codex_sse_stability_and_huggingface_routing() {
        // BFL poll parsing
        assert_eq!(
            parse_bfl_poll_status(&json!({ "status": "Pending" })).unwrap(),
            None
        );
        assert_eq!(
            parse_bfl_poll_status(&json!({
                "status": "Ready",
                "result": { "sample": "https://cdn.bfl.ai/img.png" }
            }))
            .unwrap()
            .as_deref(),
            Some("https://cdn.bfl.ai/img.png")
        );
        assert!(parse_bfl_poll_status(&json!({ "status": "Failed", "error": "NSFW" })).is_err());

        // Fal poll parsing
        assert!(!parse_fal_poll_status(&json!({ "status": "IN_PROGRESS" })).unwrap());
        assert!(parse_fal_poll_status(&json!({ "status": "COMPLETED" })).unwrap());
        assert!(parse_fal_poll_status(&json!({ "status": "FAILED", "error": "boom" })).is_err());

        // Codex Responses SSE image extraction
        let codex_sse = "event: response.image_generation_call.partial_image\n\
            data: {\"partial_image_b64\":\"PART1\",\"partial_image_index\":0}\n\n\
            event: response.output_item.done\n\
            data: {\"item\":{\"type\":\"image_generation_call\",\"result\":\"FINALB64\"}}\n\n\
            event: response.completed\n\
            data: {\"response\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":20,\"total_tokens\":30}}}\n\n";
        let (final_b64, partials, usage) = parse_codex_image_sse_text(codex_sse).unwrap();
        assert_eq!(final_b64, "FINALB64");
        assert_eq!(partials, vec![(0, "PART1".to_string())]);
        let (_, toks) = usage.unwrap();
        assert_eq!(toks["prompt_tokens"], json!(10));
        assert_eq!(toks["completion_tokens"], json!(20));

        // Stability v2beta endpoint segment never leaks raw model id
        let creds = Credentials::default();
        let (stab_url, _, _) = build_image_request(
            "stability-ai",
            "sd3.5-large",
            &json!({ "prompt": "a forest" }),
            &creds,
        )
        .unwrap();
        assert_eq!(
            stab_url,
            "https://api.stability.ai/v2beta/stable-image/generate/sd3"
        );

        // HuggingFace imageConfig.modelMap fal-ai router URL
        let (hf_url, _, hf_body) = build_image_request(
            "huggingface",
            "black-forest-labs/FLUX.1-schnell",
            &json!({ "prompt": "a cat", "size": "1024x768" }),
            &creds,
        )
        .unwrap();
        assert_eq!(
            hf_url,
            "https://router.huggingface.co/fal-ai/fal-ai/flux/schnell"
        );
        assert_eq!(hf_body["prompt"], json!("a cat"));
        assert_eq!(hf_body["sync_mode"], json!(true));
        assert_eq!(
            hf_body["image_size"],
            json!({ "width": 1024, "height": 768 })
        );

        // AWS SigV4 signing produces required headers
        let sig_hdrs = sign_aws_sigv4(
            "POST",
            "polly.us-east-1.amazonaws.com",
            "/v1/speech",
            "",
            "application/json",
            b"{\"Text\":\"hi\"}",
            "us-east-1",
            "polly",
            "AKIAIOSFODNN7EXAMPLE",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            None,
            chrono::Utc::now(),
        )
        .unwrap();
        assert!(sig_hdrs.iter().any(|(k, v)| k == "Authorization"
            && v.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/")));
    }
}

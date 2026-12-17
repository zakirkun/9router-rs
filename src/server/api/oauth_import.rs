//! OAuth / token / PAT / cookie credential import and local IDE auto-import endpoints
//! (reference: `src/app/api/oauth/*/route.js`, `src/lib/oauth/services/{kiro,cursor}.js`,
//! `src/lib/oauth/kiroExternalIdp.js`, `src/lib/oauth/utils/zedCredentials.js`,
//! `src/lib/mimoLoginSession.js`, `open-sse/utils/cursorSession.js`,
//! `open-sse/shared/{mimoAccount,zedAuth,kiroIdentity}.js`).

use crate::auth::session::extract_cookie;
use crate::db::{now_iso, ConnectionFilter};
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap};
use axum::response::Response;
use base64::Engine;
use regex::Regex;
use rusqlite::{Connection as SqlConnection, OpenFlags};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path as FsPath, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

// ─────────────────────────────────────────────────────────────────────────────
// Shared Constants & Helpers (also reused by `oauth_engine.rs`)
// ─────────────────────────────────────────────────────────────────────────────

const KIRO_AUTH_SERVICE: &str = "https://prod.us-east-1.auth.desktop.kiro.dev";
const KIRO_SOCIAL_REDIRECT_URI: &str = "kiro://kiro.kiroAgent/authenticate-success";
const KIRO_IDE_VERSION: &str = "1.4.154";
const KIRO_SDK_VERSION: &str = "1.0.0";
const KIRO_AGENT_OS: &str = "windows";
const KIRO_AGENT_OS_VERSION: &str = "10.0.26200";
const KIRO_NODE_VERSION: &str = "22.21.1";

const GITLAB_DEFAULT_BASE: &str = "https://gitlab.com";
const ZED_DEFAULT_CREDENTIALS_URL: &str = "https://zed.dev";
const ZED_KEYRING_LABEL: &str = "zed-github-account";
const ZED_CLOUD_BASE_URL: &str = "https://cloud.zed.dev";
const ZED_HEADER_SYSTEM_ID: &str = "x-zed-system-id";

const CURSOR_SAFE_STORAGE_PREFIX: &str = "cursor-safe-storage:v1:";
const CURSOR_SESSION_REFRESH_PREFIX: &str = "session_rt_";
const CURSOR_ACCESS_TOKEN_KEYS: &[&str] = &["cursorAuth/accessToken", "cursorAuth/token"];
const CURSOR_REFRESH_TOKEN_KEY: &str = "cursorAuth/refreshToken";
const CURSOR_DPOP_KEY: &str = "cursorAuth/dpopKey";
const CURSOR_MACHINE_ID_KEYS: &[&str] = &[
    "storage.serviceMachineId",
    "storage.machineId",
    "telemetry.machineId",
];

const MICROSOFT_TOKEN_ENDPOINT_HOSTS: &[&str] = &[
    "login.microsoftonline.com",
    "login.microsoft.com",
    "login.windows.net",
];

const MIMO_SESSION_COOKIE: &str = "9r_mimo_login";
const MIMO_SESSION_TTL_MS: i64 = 15 * 60 * 1000;
const MIMO_ACCOUNT_HOST: &str = "account.xiaomi.com";
const MIMO_API_UA: &str = "miNative PC/Normal Windows_NT/10.0.19045 SDKV/1.0.0 DEVT/PC DEVS/Windows APP/miaccount_desktop APPV/0.1.0";
const MIMO_SSO_UA: &str = "MiClaw/1.0";
const MIMO_LOCAL_PROXY_PORTS: &[u16] = &[10808, 10809, 7890, 7891, 1080, 1081, 8080, 8888];
const MIMO_COOKIE_JSON_BUDGET: usize = 2800;

static AWS_REGION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[a-z]{2}-[a-z]+-\d{1,2}$").ok());
static KIRO_ARN_REGION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"arn:aws:codewhisperer:[^:]+:").ok());
static CURSOR_UUID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[a-f0-9-]{32,}$").ok());
static IFLOW_BXAUTH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"BXAuth=([^;]+)").ok());
static MIMO_KEEP_COOKIE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(passToken|userId|cUserId|serviceToken|.*_serviceToken|.*_ph|.*_slh|deviceId)$")
        .ok()
});

#[derive(Debug, Clone, Default)]
pub(crate) struct CodexAccountInfo {
    pub email: Option<String>,
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_plan_type: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct DesktopPassToken {
    pub pass_token: String,
    pub user_id: Option<String>,
    pub c_user_id: Option<String>,
}

pub(crate) fn rand_b64url(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn sha256_b64url(data: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(data))
}

/// Generate PKCE pair (`codeVerifier`, `codeChallenge`, `state`) matching `utils/pkce.js`.
pub(crate) fn generate_pkce(verifier_bytes: usize) -> (String, String, String) {
    let verifier = rand_b64url(verifier_bytes);
    let challenge = sha256_b64url(verifier.as_bytes());
    let state = rand_b64url(32);
    (verifier, challenge, state)
}

/// Decode unverified JWT payload JSON for display metadata extraction (`decodeJwtPayload`).
pub(crate) fn decode_jwt_payload(token: &str) -> Option<Value> {
    let mut parts = token.split('.');
    let _hdr = parts.next()?;
    let payload_b64 = parts.next()?;
    let _sig = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| {
            let std_b64 = payload_b64.replace('-', "+").replace('_', "/");
            let pad = (4 - (std_b64.len() % 4)) % 4;
            base64::engine::general_purpose::STANDARD
                .decode(format!("{std_b64}{}", "=".repeat(pad)))
        })
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

/// `extractCodexAccountInfo(idToken)` (`src/lib/oauth/providerHelpers.js`).
pub(crate) fn extract_codex_account_info(token: &str) -> CodexAccountInfo {
    let Some(payload) = decode_jwt_payload(token) else {
        return CodexAccountInfo::default();
    };
    let chatgpt = payload.get("https://api.openai.com/auth");
    let email = payload
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let chatgpt_account_id = chatgpt
        .and_then(|c| c.get("chatgpt_account_id"))
        .or_else(|| payload.get("account_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let chatgpt_plan_type = chatgpt
        .and_then(|c| c.get("chatgpt_plan_type"))
        .or_else(|| payload.get("plan_type"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    CodexAccountInfo {
        email,
        chatgpt_account_id,
        chatgpt_plan_type,
    }
}

/// `decodeXaiIdTokenEmail(idToken)` (`src/lib/oauth/providerHelpers.js`).
pub(crate) fn decode_xai_id_token_email(id_token: Option<&str>) -> Option<String> {
    let tok = id_token?.trim();
    if tok.is_empty() {
        return None;
    }
    let payload = decode_jwt_payload(tok)?;
    payload
        .get("email")
        .or_else(|| payload.get("preferred_username"))
        .or_else(|| payload.get("sub"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `extractEmailFromAccessToken(accessToken)` (`src/lib/oauth/providerHelpers.js`).
pub(crate) fn extract_email_from_access_token(access_token: &str) -> Option<String> {
    let payload = decode_jwt_payload(access_token)?;
    payload
        .get("email")
        .or_else(|| payload.get("preferred_username"))
        .or_else(|| payload.get("sub"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `assertValidAwsRegion(region)` (`src/lib/oauth/constants/oauth.js` — GHSA-6mwv-4mrm-5p3m).
pub(crate) fn assert_valid_aws_region(region: &str) -> Result<&str, String> {
    let valid = AWS_REGION_RE.as_ref().is_some_and(|re| re.is_match(region));
    if !valid {
        return Err("Invalid region".to_string());
    }
    Ok(region)
}

/// `buildKiroIdentityHeaders(credentials, client)` (`open-sse/shared/kiroIdentity.js`).
pub(crate) fn build_kiro_identity_headers(seed: &str, client: &str) -> [(&'static str, String); 2] {
    let effective_seed = if seed.is_empty() {
        "kiro-anonymous"
    } else {
        seed
    };
    let machine_id = hex::encode(Sha256::digest(effective_seed.as_bytes()));
    let (api, metrics) = if client == "streaming" {
        ("codewhispererstreaming", "E")
    } else {
        ("codewhispererruntime", "N,E")
    };
    let identity = format!("KiroIDE-{KIRO_IDE_VERSION}-{machine_id}");
    let ua = format!(
        "aws-sdk-js/{KIRO_SDK_VERSION} ua/2.1 os/{KIRO_AGENT_OS}#{KIRO_AGENT_OS_VERSION} lang/js md/nodejs#{KIRO_NODE_VERSION} api/{api}#{KIRO_SDK_VERSION} m/{metrics} {identity}"
    );
    let amz_ua = format!("aws-sdk-js/{KIRO_SDK_VERSION} {identity}");
    [("User-Agent", ua), ("x-amz-user-agent", amz_ua)]
}

/// `isDpopPrivateJwk(jwk)` (`open-sse/utils/dpop.js`).
pub(crate) fn is_dpop_private_jwk(val: &Value) -> bool {
    let Some(obj) = val.as_object() else {
        return false;
    };
    obj.get("kty").and_then(Value::as_str) == Some("EC")
        && obj.get("crv").and_then(Value::as_str) == Some("P-256")
        && obj.get("x").and_then(Value::as_str).is_some()
        && obj.get("y").and_then(Value::as_str).is_some()
        && obj.get("d").and_then(Value::as_str).is_some()
}

/// Format an epoch-ms or seconds-from-now timestamp as ISO-8601 (`toISOString()`).
pub(crate) fn iso_from_now_secs(secs: i64) -> String {
    (chrono::Utc::now() + chrono::Duration::seconds(secs))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Extract displayName from a `Connection` matching JS `connection.displayName` (`null` if missing).
fn conn_display_name(conn: &crate::db::Connection) -> Value {
    conn.get("displayName").cloned().unwrap_or(Value::Null)
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust Safe Crypto Primitives (SHA-1, PBKDF2-HMAC-SHA1, AES-128-CBC, AES-256-GCM)
// Used by Cursor safeStorage decrypt (macOS) and Xiaomi MiMo OAuth callback decrypt.
// ─────────────────────────────────────────────────────────────────────────────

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

const AES_INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const AES_RCON: [u8; 11] = [
    0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36,
];

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    p
}

fn aes_expand_key(key: &[u8]) -> Vec<[u8; 4]> {
    let nk = key.len() / 4;
    let nr = nk + 6;
    let total_words = 4 * (nr + 1);
    let mut w = vec![[0u8; 4]; total_words];
    for (i, word) in w.iter_mut().enumerate().take(nk) {
        let base = i * 4;
        if base + 4 <= key.len() {
            word[0] = key[base];
            word[1] = key[base + 1];
            word[2] = key[base + 2];
            word[3] = key[base + 3];
        }
    }
    for i in nk..total_words {
        let mut temp = w[i - 1];
        if i % nk == 0 {
            temp = [
                AES_SBOX[temp[1] as usize] ^ AES_RCON[i / nk],
                AES_SBOX[temp[2] as usize],
                AES_SBOX[temp[3] as usize],
                AES_SBOX[temp[0] as usize],
            ];
        } else if nk > 6 && i % nk == 4 {
            temp = [
                AES_SBOX[temp[0] as usize],
                AES_SBOX[temp[1] as usize],
                AES_SBOX[temp[2] as usize],
                AES_SBOX[temp[3] as usize],
            ];
        }
        let prev = w[i - nk];
        w[i] = [
            prev[0] ^ temp[0],
            prev[1] ^ temp[1],
            prev[2] ^ temp[2],
            prev[3] ^ temp[3],
        ];
    }
    w
}

fn aes_add_round_key(state: &mut [u8; 16], rk: &[[u8; 4]]) {
    for (col, word) in rk.iter().enumerate().take(4) {
        state[col * 4] ^= word[0];
        state[col * 4 + 1] ^= word[1];
        state[col * 4 + 2] ^= word[2];
        state[col * 4 + 3] ^= word[3];
    }
}

fn aes_encrypt_block(block: &[u8; 16], rk: &[[u8; 4]], nr: usize) -> [u8; 16] {
    let mut s = *block;
    aes_add_round_key(&mut s, &rk[0..4]);
    for round in 1..=nr {
        for b in &mut s {
            *b = AES_SBOX[*b as usize];
        }
        // ShiftRows
        let t = s;
        s[1] = t[5];
        s[5] = t[9];
        s[9] = t[13];
        s[13] = t[1];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[15];
        s[7] = t[3];
        s[11] = t[7];
        s[15] = t[11];
        if round < nr {
            for col in 0..4 {
                let i = col * 4;
                let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                s[i] = gf_mul(a0, 2) ^ gf_mul(a1, 3) ^ a2 ^ a3;
                s[i + 1] = a0 ^ gf_mul(a1, 2) ^ gf_mul(a2, 3) ^ a3;
                s[i + 2] = a0 ^ a1 ^ gf_mul(a2, 2) ^ gf_mul(a3, 3);
                s[i + 3] = gf_mul(a0, 3) ^ a1 ^ a2 ^ gf_mul(a3, 2);
            }
        }
        aes_add_round_key(&mut s, &rk[round * 4..(round + 1) * 4]);
    }
    s
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn aes_decrypt_block(block: &[u8; 16], rk: &[[u8; 4]], nr: usize) -> [u8; 16] {
    let mut s = *block;
    aes_add_round_key(&mut s, &rk[nr * 4..(nr + 1) * 4]);
    for round in (0..nr).rev() {
        // InvShiftRows
        let t = s;
        s[1] = t[13];
        s[5] = t[1];
        s[9] = t[5];
        s[13] = t[9];
        s[2] = t[10];
        s[6] = t[14];
        s[10] = t[2];
        s[14] = t[6];
        s[3] = t[7];
        s[7] = t[11];
        s[11] = t[15];
        s[15] = t[3];
        for b in &mut s {
            *b = AES_INV_SBOX[*b as usize];
        }
        aes_add_round_key(&mut s, &rk[round * 4..(round + 1) * 4]);
        if round > 0 {
            for col in 0..4 {
                let i = col * 4;
                let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                s[i] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
                s[i + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
                s[i + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
                s[i + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
            }
        }
    }
    s
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn hmac_sha1(key: &[u8], data: &[u8]) -> [u8; 20] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha1_digest(key);
        k_block[..20].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + data.len());
    for b in k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(data);
    let inner_hash = sha1_digest(&inner);

    let mut outer = Vec::with_capacity(64 + 20);
    for b in k_block {
        outer.push(b ^ 0x5c);
    }
    outer.extend_from_slice(&inner_hash);
    sha1_digest(&outer)
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn pbkdf2_hmac_sha1_16(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 16] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha1(password, &salt_block);
    let mut t = u;
    for _ in 1..iterations {
        u = hmac_sha1(password, &u);
        for (tb, ub) in t.iter_mut().zip(u.iter()) {
            *tb ^= *ub;
        }
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&t[..16]);
    out
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn aes_128_cbc_decrypt_pkcs7(
    key: &[u8; 16],
    iv: &[u8; 16],
    ciphertext: &[u8],
) -> Result<Vec<u8>, String> {
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err("Invalid AES-128-CBC ciphertext length".to_string());
    }
    let rk = aes_expand_key(key);
    let mut prev = *iv;
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.chunks_exact(16) {
        let mut block = [0u8; 16];
        block.copy_from_slice(chunk);
        let dec = aes_decrypt_block(&block, &rk, 10);
        for i in 0..16 {
            out.push(dec[i] ^ prev[i]);
        }
        prev = block;
    }
    let pad = *out
        .last()
        .ok_or_else(|| "Empty decrypted block".to_string())? as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return Err("Invalid PKCS#7 padding".to_string());
    }
    let start = out.len() - pad;
    if out[start..].iter().any(|&b| b as usize != pad) {
        return Err("Invalid PKCS#7 padding".to_string());
    }
    out.truncate(start);
    Ok(out)
}

fn gf128_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        if ((x >> (127 - i)) & 1) != 0 {
            z ^= v;
        }
        let lsb = (v & 1) != 0;
        v >>= 1;
        if lsb {
            v ^= 0xe100_0000_0000_0000_0000_0000_0000_0000u128;
        }
    }
    z
}

/// AES-256-GCM authenticated decryption (no AAD) for Xiaomi MiMo callback decryption.
pub(crate) fn aes_256_gcm_decrypt(
    key: &[u8; 32],
    nonce: &[u8; 12],
    ciphertext: &[u8],
    tag: &[u8; 16],
) -> Result<Vec<u8>, String> {
    let rk = aes_expand_key(key);
    let h_bytes = aes_encrypt_block(&[0u8; 16], &rk, 14);
    let h = u128::from_be_bytes(h_bytes);

    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let s0 = aes_encrypt_block(&j0, &rk, 14);

    // Compute GHASH over ciphertext (empty AAD)
    let mut y = 0u128;
    for chunk in ciphertext.chunks(16) {
        let mut blk = [0u8; 16];
        blk[..chunk.len()].copy_from_slice(chunk);
        y = gf128_mul(y ^ u128::from_be_bytes(blk), h);
    }
    let mut len_blk = [0u8; 16];
    let ct_bits = (ciphertext.len() as u64) * 8;
    len_blk[8..16].copy_from_slice(&ct_bits.to_be_bytes());
    y = gf128_mul(y ^ u128::from_be_bytes(len_blk), h);

    let y_bytes = y.to_be_bytes();
    let mut expected_tag = [0u8; 16];
    for i in 0..16 {
        expected_tag[i] = y_bytes[i] ^ s0[i];
    }
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= expected_tag[i] ^ tag[i];
    }
    if diff != 0 {
        return Err("Unsupported state or unable to authenticate data".to_string());
    }

    // Decrypt via GCTR starting from inc32(J0)
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut ctr = 2u32;
    for chunk in ciphertext.chunks(16) {
        let mut cb = j0;
        cb[12..16].copy_from_slice(&ctr.to_be_bytes());
        ctr = ctr.wrapping_add(1);
        let ks = aes_encrypt_block(&cb, &rk, 14);
        for (i, &b) in chunk.iter().enumerate() {
            out.push(b ^ ks[i]);
        }
    }
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Local Auto-Import Endpoints (5 exact reference routes — read-only, no DB write)
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/oauth/commandcode/auto-import`
/// (reference: `src/app/api/oauth/commandcode/auto-import/route.js`).
pub async fn commandcode_auto_import() -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let home = dirs::home_dir().ok_or_else(|| "Cannot determine home directory".to_string())?;
        let mut candidates = vec![home.join(".commandcode").join("auth.json")];
        if cfg!(windows) {
            let app_data = std::env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData").join("Roaming"));
            candidates.push(app_data.join("commandcode").join("auth.json"));
        }

        let mut auth_path: Option<PathBuf> = None;
        for cand in &candidates {
            if std::fs::File::open(cand).is_ok() {
                auth_path = Some(cand.clone());
                break;
            }
        }

        let Some(path) = auth_path else {
            let checked = candidates
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(json!({
                "found": false,
                "error": format!("Command Code auth file not found. Checked:\n{checked}\n\nRun 'commandcode login' in your terminal first."),
            }));
        };

        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let Ok(auth) = serde_json::from_str::<Value>(&raw) else {
            return Ok(json!({
                "found": false,
                "error": "auth.json is not valid JSON. Please run 'commandcode login' again.",
            }));
        };

        let api_key = auth
            .get("apiKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if api_key.is_empty() {
            return Ok(json!({
                "found": false,
                "error": "No apiKey found in ~/.commandcode/auth.json. Please run 'commandcode login'.",
            }));
        }

        Ok(json!({
            "found": true,
            "apiKey": api_key,
            "userId": auth.get("userId").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            "userName": auth.get("userName").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            "keyName": auth.get("keyName").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            "authenticatedAt": auth.get("authenticatedAt").filter(|v| !v.is_null()).cloned().unwrap_or(Value::Null),
            "source": path.to_string_lossy(),
        }))
    })
    .await;

    match res {
        Ok(Ok(payload)) => json_response(200, &payload, &[]),
        Ok(Err(e)) => json_response(500, &json!({ "found": false, "error": e }), &[]),
        Err(e) => json_response(500, &json!({ "found": false, "error": e.to_string() }), &[]),
    }
}

fn cursor_candidate_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    if cfg!(target_os = "macos") {
        return vec![
            home.join("Library/Application Support/Cursor/User/globalStorage/state.vscdb"),
            home.join(
                "Library/Application Support/Cursor - Insiders/User/globalStorage/state.vscdb",
            ),
        ];
    }
    if cfg!(windows) {
        let app_data = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Roaming"));
        let local_app_data = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Local"));
        return vec![
            app_data
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
            app_data
                .join("Cursor - Insiders")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
            local_app_data
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
            local_app_data
                .join("Programs")
                .join("Cursor")
                .join("User")
                .join("globalStorage")
                .join("state.vscdb"),
        ];
    }
    vec![
        home.join(".config/Cursor/User/globalStorage/state.vscdb"),
        home.join(".config/cursor/User/globalStorage/state.vscdb"),
    ]
}

fn normalize_cursor_sqlite_val(raw: String) -> String {
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::String(s)) => s,
        _ => raw,
    }
}

struct CursorExtracted {
    access_token: Option<String>,
    refresh_token: Option<String>,
    dpop_key: Option<String>,
    machine_id: Option<String>,
}

fn extract_cursor_tokens_sqlite(db_path: &FsPath) -> Result<CursorExtracted, String> {
    let conn = SqlConnection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    let query_key = |key: &str| -> Option<String> {
        conn.query_row(
            "SELECT value FROM itemTable WHERE key = ?1 LIMIT 1",
            [key],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .filter(|s| !s.is_empty())
    };

    let mut access_token = None;
    for key in CURSOR_ACCESS_TOKEN_KEYS {
        if let Some(raw) = query_key(key) {
            access_token = Some(normalize_cursor_sqlite_val(raw));
            break;
        }
    }
    let mut machine_id = None;
    for key in CURSOR_MACHINE_ID_KEYS {
        if let Some(raw) = query_key(key) {
            machine_id = Some(normalize_cursor_sqlite_val(raw));
            break;
        }
    }
    let refresh_token = query_key(CURSOR_REFRESH_TOKEN_KEY).map(normalize_cursor_sqlite_val);
    let dpop_key = query_key(CURSOR_DPOP_KEY);

    Ok(CursorExtracted {
        access_token,
        refresh_token,
        dpop_key,
        machine_id,
    })
}

fn is_encrypted_cursor_secret(val: Option<&str>) -> bool {
    val.is_some_and(|s| s.starts_with(CURSOR_SAFE_STORAGE_PREFIX))
}

fn cursor_dpop_jwk_from_material(material: &Value) -> Option<Value> {
    if is_dpop_private_jwk(material) {
        let o = material.as_object()?;
        return Some(json!({
            "kty": o.get("kty"),
            "crv": o.get("crv"),
            "x": o.get("x"),
            "y": o.get("y"),
            "d": o.get("d"),
        }));
    }
    if material.get("kind").and_then(Value::as_str) == Some("webcrypto-p256") {
        let pub_jwk = material.get("publicJwk")?.as_object()?;
        let d = material.get("privateKeyD")?.as_str()?;
        let candidate = json!({
            "kty": pub_jwk.get("kty"),
            "crv": pub_jwk.get("crv"),
            "x": pub_jwk.get("x"),
            "y": pub_jwk.get("y"),
            "d": d,
        });
        if is_dpop_private_jwk(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn decrypt_electron_safe_storage(blob: &[u8], password: &str) -> Result<String, String> {
    if blob.len() < 3 || (&blob[..3] != b"v10" && &blob[..3] != b"v11") {
        return Err("Cursor safe-storage value is not an Electron secret".to_string());
    }
    let key = pbkdf2_hmac_sha1_16(password.as_bytes(), b"saltysalt", 1003);
    let iv = [0x20u8; 16];
    let plain = aes_128_cbc_decrypt_pkcs7(&key, &iv, &blob[3..])?;
    String::from_utf8(plain).map_err(|e| format!("Invalid UTF-8 in Cursor secret: {e}"))
}

#[allow(dead_code)] // Used on macOS safeStorage decrypt and unit tests.
fn decrypt_cursor_safe_storage(wrapped: &str, password: &str) -> Result<String, String> {
    let Some(b64) = wrapped.strip_prefix(CURSOR_SAFE_STORAGE_PREFIX) else {
        return Err("Cursor secret is not a cursor-safe-storage value".to_string());
    };
    let blob = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("Invalid base64 in Cursor secret: {e}"))?;
    decrypt_electron_safe_storage(&blob, password)
}

fn decode_stored_dpop_key(
    raw: Option<&str>,
    password: Option<&str>,
) -> Result<Option<Value>, String> {
    let Some(s) = raw.filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let Ok(mut val) = serde_json::from_str::<Value>(s) else {
        return Ok(None);
    };
    if val.get("type").and_then(Value::as_str) == Some("Buffer") {
        if let Some(arr) = val.get("data").and_then(Value::as_array) {
            let pw = password.ok_or_else(|| "Cursor DPoP key is encrypted at rest".to_string())?;
            let bytes: Vec<u8> = arr
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as u8))
                .collect();
            let decrypted = decrypt_electron_safe_storage(&bytes, pw)?;
            val = serde_json::from_str::<Value>(&decrypted).map_err(|e| e.to_string())?;
        }
    }
    Ok(cursor_dpop_jwk_from_material(&val))
}

/// `GET /api/oauth/cursor/auto-import`
/// (reference: `src/app/api/oauth/cursor/auto-import/route.js`).
pub async fn cursor_auto_import() -> Response {
    let candidates = cursor_candidate_paths();
    let db_path = candidates
        .iter()
        .find(|p| std::fs::File::open(p).is_ok())
        .cloned();

    let Some(db_path) = db_path else {
        let checked = candidates
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect::<Vec<_>>()
            .join("\n");
        return json_response(
            200,
            &json!({
                "found": false,
                "error": format!("Cursor database not found. Checked locations:\n{checked}\n\nMake sure Cursor IDE is installed and opened at least once."),
            }),
            &[],
        );
    };

    if cfg!(target_os = "linux") {
        let which_ok = tokio::process::Command::new("which")
            .arg("cursor")
            .output()
            .await
            .is_ok_and(|o| o.status.success());
        let desktop_ok = dirs::home_dir().is_some_and(|h| {
            std::fs::File::open(h.join(".local/share/applications/cursor.desktop")).is_ok()
        });
        if !which_ok && !desktop_ok {
            return json_response(
                200,
                &json!({
                    "found": false,
                    "error": "Cursor config files found but Cursor IDE does not appear to be installed. Skipping auto-import.",
                }),
                &[],
            );
        }
    }

    let db_clone = db_path.clone();
    let extracted = tokio::task::spawn_blocking(move || extract_cursor_tokens_sqlite(&db_clone))
        .await
        .ok()
        .and_then(Result::ok);

    let Some(ext) = extracted else {
        return json_response(
            200,
            &json!({
                "found": false,
                "windowsManual": true,
                "dbPath": db_path.to_string_lossy(),
            }),
            &[],
        );
    };

    let (Some(raw_at), Some(machine_id)) = (ext.access_token.as_deref(), ext.machine_id.as_deref())
    else {
        return json_response(
            200,
            &json!({
                "found": false,
                "windowsManual": true,
                "dbPath": db_path.to_string_lossy(),
            }),
            &[],
        );
    };

    let encrypted = is_encrypted_cursor_secret(Some(raw_at))
        || is_encrypted_cursor_secret(ext.refresh_token.as_deref());

    let (access_token, refresh_token, dpop_jwk) = if !encrypted {
        let dpop = decode_stored_dpop_key(ext.dpop_key.as_deref(), None)
            .ok()
            .flatten();
        (raw_at.to_string(), ext.refresh_token.clone(), dpop)
    } else if !cfg!(target_os = "macos") {
        return json_response(
            500,
            &json!({
                "found": false,
                "error": "This Cursor login is encrypted at rest. Decrypt it on the Mac that holds the Cursor Safe Storage keychain item.",
            }),
            &[],
        );
    } else {
        let out = match tokio::time::timeout(
            Duration::from_secs(20),
            tokio::process::Command::new("security")
                .args([
                    "find-generic-password",
                    "-s",
                    "Cursor Safe Storage",
                    "-a",
                    "Cursor",
                    "-w",
                ])
                .output(),
        )
        .await
        {
            Ok(Ok(o)) if o.status.success() => o,
            Ok(Ok(o)) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                return json_response(500, &json!({ "found": false, "error": err }), &[]);
            }
            Ok(Err(e)) => {
                return json_response(500, &json!({ "found": false, "error": e.to_string() }), &[]);
            }
            Err(_) => {
                return json_response(
                    500,
                    &json!({ "found": false, "error": "Cursor Safe Storage keychain lookup timed out" }),
                    &[],
                );
            }
        };
        let password = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if password.is_empty() {
            return json_response(
                500,
                &json!({ "found": false, "error": "Cursor Safe Storage keychain item is empty" }),
                &[],
            );
        }
        let at = if is_encrypted_cursor_secret(Some(raw_at)) {
            match decrypt_cursor_safe_storage(raw_at, &password) {
                Ok(v) => v,
                Err(e) => return json_response(500, &json!({ "found": false, "error": e }), &[]),
            }
        } else {
            raw_at.to_string()
        };
        let rt = match ext.refresh_token.as_deref() {
            Some(r) if is_encrypted_cursor_secret(Some(r)) => {
                match decrypt_cursor_safe_storage(r, &password) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        return json_response(500, &json!({ "found": false, "error": e }), &[])
                    }
                }
            }
            other => other.map(str::to_string),
        };
        let dpop = match decode_stored_dpop_key(ext.dpop_key.as_deref(), Some(&password)) {
            Ok(v) => v,
            Err(e) => return json_response(500, &json!({ "found": false, "error": e }), &[]),
        };
        (at, rt, dpop)
    };

    let mut out = Map::new();
    out.insert("found".into(), json!(true));
    out.insert("accessToken".into(), json!(access_token));
    out.insert("machineId".into(), json!(machine_id));
    if let Some(rt) = refresh_token.filter(|s| !s.is_empty()) {
        out.insert("refreshToken".into(), json!(rt));
    }
    if let Some(jwk) = dpop_jwk {
        out.insert("dpopJwk".into(), jwk);
    }
    json_response(200, &Value::Object(out), &[])
}

/// `GET /api/oauth/kiro/auto-import`
/// (reference: `src/app/api/oauth/kiro/auto-import/route.js`).
pub async fn kiro_auto_import() -> Response {
    let res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let home = dirs::home_dir().ok_or_else(|| "Cannot determine home directory".to_string())?;
        let cache_path = home.join(".aws").join("sso").join("cache");
        let entries = match std::fs::read_dir(&cache_path) {
            Ok(rd) => rd,
            Err(_) => {
                return Ok(json!({
                    "found": false,
                    "error": "AWS SSO cache not found. Please login to Kiro IDE first.",
                }));
            }
        };

        let files: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();

        let mut refresh_token: Option<String> = None;
        let mut found_file: Option<String> = None;
        let mut token_data: Option<Value> = None;

        // First try kiro-auth-token.json
        let kiro_file = "kiro-auth-token.json";
        if files.iter().any(|f| f == kiro_file) {
            if let Ok(content) = std::fs::read_to_string(cache_path.join(kiro_file)) {
                if let Ok(data) = serde_json::from_str::<Value>(&content) {
                    if let Some(rt) = data
                        .get("refreshToken")
                        .and_then(Value::as_str)
                        .filter(|s| s.starts_with("aorAAAAAG"))
                    {
                        refresh_token = Some(rt.to_string());
                        found_file = Some(kiro_file.to_string());
                        token_data = Some(data);
                    }
                }
            }
        }

        // Fallback: scan all .json files
        if refresh_token.is_none() {
            for file in &files {
                if !file.ends_with(".json") {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(cache_path.join(file)) {
                    if let Ok(data) = serde_json::from_str::<Value>(&content) {
                        if let Some(rt) = data
                            .get("refreshToken")
                            .and_then(Value::as_str)
                            .filter(|s| s.starts_with("aorAAAAAG"))
                        {
                            refresh_token = Some(rt.to_string());
                            found_file = Some(file.clone());
                            token_data = Some(data);
                            break;
                        }
                    }
                }
            }
        }

        let Some(rt) = refresh_token else {
            return Ok(json!({
                "found": false,
                "error": "Kiro token not found in AWS SSO cache. Please login to Kiro IDE first.",
            }));
        };

        let mut client_id: Option<String> = None;
        let mut client_secret: Option<String> = None;
        let region = token_data
            .as_ref()
            .and_then(|d| d.get("region"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let auth_method = token_data
            .as_ref()
            .and_then(|d| d.get("authMethod"))
            .and_then(Value::as_str)
            .map(str::to_string);

        if let Some(hash) = token_data
            .as_ref()
            .and_then(|d| d.get("clientIdHash"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let client_file = format!("{hash}.json");
            if let Ok(content) = std::fs::read_to_string(cache_path.join(client_file)) {
                if let Ok(cdata) = serde_json::from_str::<Value>(&content) {
                    if let (Some(cid), Some(csec)) = (
                        cdata
                            .get("clientId")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty()),
                        cdata
                            .get("clientSecret")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty()),
                    ) {
                        client_id = Some(cid.to_string());
                        client_secret = Some(csec.to_string());
                    }
                }
            }
        }

        // Read profileArn from Kiro IDE profile.json & normalize region to us-east-1
        let app_data = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Roaming"));
        let profile_paths = [
            app_data
                .join("Kiro")
                .join("User")
                .join("globalStorage")
                .join("kiro.kiroagent")
                .join("profile.json"),
            home.join(".config")
                .join("Kiro")
                .join("User")
                .join("globalStorage")
                .join("kiro.kiroagent")
                .join("profile.json"),
        ];
        let mut profile_arn: Option<String> = None;
        for p in &profile_paths {
            if let Ok(content) = std::fs::read_to_string(p) {
                if let Ok(pdata) = serde_json::from_str::<Value>(&content) {
                    if let Some(arn) = pdata
                        .get("arn")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let normalized = KIRO_ARN_REGION_RE
                            .as_ref()
                            .map(|re| {
                                re.replace(arn, "arn:aws:codewhisperer:us-east-1:")
                                    .into_owned()
                            })
                            .unwrap_or_else(|| arn.to_string());
                        profile_arn = Some(normalized);
                        break;
                    }
                }
            }
        }

        Ok(json!({
            "found": true,
            "refreshToken": rt,
            "source": found_file,
            "clientId": client_id,
            "clientSecret": client_secret,
            "region": region,
            "authMethod": auth_method,
            "profileArn": profile_arn,
        }))
    })
    .await;

    match res {
        Ok(Ok(payload)) => json_response(200, &payload, &[]),
        Ok(Err(e)) => json_response(500, &json!({ "found": false, "error": e }), &[]),
        Err(e) => json_response(500, &json!({ "found": false, "error": e.to_string() }), &[]),
    }
}

fn mimo_desktop_cookie_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    if cfg!(windows) {
        Some(
            home.join("AppData")
                .join("Roaming")
                .join("Xiaomi MiMo")
                .join("Partitions")
                .join("xiaomi-account")
                .join("Network")
                .join("Cookies"),
        )
    } else if cfg!(target_os = "macos") {
        Some(
            home.join("Library")
                .join("Application Support")
                .join("Xiaomi MiMo")
                .join("Partitions")
                .join("xiaomi-account")
                .join("Network")
                .join("Cookies"),
        )
    } else {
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

/// Read passToken + userId + cUserId from MiMo Desktop's Electron cookie SQLite DB
/// (`readDesktopPassToken` in `open-sse/shared/mimoAccount.js`).
pub(crate) async fn read_desktop_pass_token() -> Option<DesktopPassToken> {
    tokio::task::spawn_blocking(move || {
        let src = mimo_desktop_cookie_path()?;
        if !src.exists() {
            return None;
        }
        let mut rnd = [0u8; 4];
        rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
        let tmp = std::env::temp_dir().join(format!(
            "9r-mimo-cookies-{}-{}.db",
            std::process::id(),
            hex::encode(rnd)
        ));
        if std::fs::copy(&src, &tmp).is_err() {
            return None;
        }
        let result = (|| {
            let conn =
                SqlConnection::open_with_flags(&tmp, OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
            let mut stmt = conn
                .prepare("SELECT name, value FROM cookies WHERE host_key = ?1")
                .ok()?;
            let host = format!(".{MIMO_ACCOUNT_HOST}");
            let rows = stmt
                .query_map([host], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .ok()?;
            let mut jar = HashMap::new();
            for row in rows.flatten() {
                jar.insert(row.0, row.1);
            }
            let pass_token = jar.get("passToken").filter(|s| !s.is_empty())?.clone();
            Some(DesktopPassToken {
                pass_token,
                user_id: jar.get("userId").filter(|s| !s.is_empty()).cloned(),
                c_user_id: jar.get("cUserId").filter(|s| !s.is_empty()).cloned(),
            })
        })();
        let _ = std::fs::remove_file(&tmp);
        result
    })
    .await
    .ok()
    .flatten()
}

/// `GET /api/oauth/xiaomi-mimo/auto-import`
/// (reference: `src/app/api/oauth/xiaomi-mimo/auto-import/route.js`).
pub async fn xiaomi_mimo_auto_import() -> Response {
    let read_res = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let home = dirs::home_dir().ok_or_else(|| "Cannot determine home directory".to_string())?;
        let mut candidates = vec![home
            .join(".local")
            .join("share")
            .join("mimocode")
            .join("auth.json")];
        if cfg!(windows) {
            let app_data = std::env::var("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| home.join("AppData").join("Roaming"));
            candidates.push(app_data.join("Xiaomi MiMo").join("auth.json"));
        }
        if cfg!(target_os = "macos") {
            candidates.push(
                home.join("Library")
                    .join("Application Support")
                    .join("mimocode")
                    .join("auth.json"),
            );
        }

        let auth_path = candidates
            .iter()
            .find(|p| std::fs::File::open(p).is_ok())
            .cloned();

        let Some(path) = auth_path else {
            let checked = candidates
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(json!({
                "found": false,
                "error": format!("Xiaomi MiMo Desktop auth file not found. Checked:\n{checked}\n\nMake sure Xiaomi MiMo Desktop is installed and you are signed in."),
            }));
        };

        let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let Ok(auth) = serde_json::from_str::<Value>(&raw) else {
            return Ok(json!({
                "found": false,
                "error": "auth.json is not valid JSON. Please sign in to Xiaomi MiMo Desktop again.",
            }));
        };

        let Some(xiaomi) = auth.get("xiaomi").filter(|v| !v.is_null()) else {
            return Ok(json!({
                "found": false,
                "error": "No Xiaomi credentials found in auth.json. Please sign in to Xiaomi MiMo Desktop.",
            }));
        };
        let key_raw = match xiaomi.get("key") {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(v) if !v.is_null() => v.to_string().trim().to_string(),
            _ => String::new(),
        };
        if key_raw.is_empty() {
            return Ok(json!({
                "found": false,
                "error": "No Xiaomi credentials found in auth.json. Please sign in to Xiaomi MiMo Desktop.",
            }));
        }
        if !key_raw.starts_with("sk-") {
            return Ok(json!({
                "found": false,
                "error": "Xiaomi key does not appear to be a valid API key (expected sk- prefix).",
            }));
        }

        let metadata = xiaomi.get("metadata");
        let uid = metadata
            .and_then(|m| m.get("uid"))
            .filter(|v| !v.is_null())
            .cloned()
            .unwrap_or(Value::Null);
        let base_url = metadata
            .and_then(|m| m.get("base_url"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.xiaomimimo.com/v1");

        Ok(json!({
            "found": true,
            "apiKey": key_raw,
            "uid": uid,
            "baseUrl": base_url,
            "source": path.to_string_lossy(),
        }))
    })
    .await;

    let mut payload = match read_res {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return json_response(500, &json!({ "found": false, "error": e }), &[]),
        Err(e) => {
            return json_response(500, &json!({ "found": false, "error": e.to_string() }), &[])
        }
    };

    if payload.get("found") != Some(&Value::Bool(true)) {
        return json_response(200, &payload, &[]);
    }

    let pt = read_desktop_pass_token().await;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "mimoPassToken".into(),
            pt.as_ref()
                .map(|p| json!(p.pass_token))
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "mimoUserId".into(),
            pt.as_ref()
                .and_then(|p| p.user_id.as_ref())
                .map(|v| json!(v))
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "mimoCUserId".into(),
            pt.as_ref()
                .and_then(|p| p.c_user_id.as_ref())
                .map(|v| json!(v))
                .unwrap_or(Value::Null),
        );
    }
    json_response(200, &payload, &[])
}

fn resolve_zed_credentials_url() -> String {
    let Some(home) = dirs::home_dir() else {
        return ZED_DEFAULT_CREDENTIALS_URL.to_string();
    };
    let settings_path = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Zed/settings.json")
    } else if cfg!(windows) {
        let local = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Local"));
        local.join("Zed").join("settings.json")
    } else {
        let xdg = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".config"));
        xdg.join("zed").join("settings.json")
    };
    if let Ok(raw) = std::fs::read_to_string(settings_path) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            if let Some(url) = v
                .get("credentials_url")
                .or_else(|| v.get("server_url"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return url.trim_end_matches('/').to_string();
            }
        }
    }
    ZED_DEFAULT_CREDENTIALS_URL.to_string()
}

fn read_zed_system_id_blocking() -> Option<String> {
    let home = dirs::home_dir()?;
    let base = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Zed/db")
    } else if cfg!(windows) {
        let local = std::env::var("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join("AppData").join("Local"));
        local.join("Zed").join("db")
    } else {
        let xdg = std::env::var("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| home.join(".local").join("share"));
        xdg.join("zed").join("db")
    };
    for channel in ["0-global", "0-stable", "0-preview"] {
        let db_path = base.join(channel).join("db.sqlite");
        if !db_path.exists() {
            continue;
        }
        if let Ok(conn) = SqlConnection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        {
            if let Ok(val) = conn.query_row(
                "SELECT value FROM kv_store WHERE key = 'system_id' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            ) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_string());
                }
            }
        }
    }
    None
}

async fn read_zed_keyring_credentials(credentials_url: &str) -> Result<(String, String), String> {
    if cfg!(windows) {
        let target = format!("zed:url={credentials_url}");
        let target_json = serde_json::to_string(&target).unwrap_or_else(|_| "\"\"".to_string());
        let script = format!(
            r#"$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
using System.Text;
public class ZedCred {{
  [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
  public struct CREDENTIAL {{
    public uint Flags; public uint Type; public string TargetName; public string Comment;
    public System.Runtime.InteropServices.ComTypes.FILETIME LastWritten;
    public uint CredentialBlobSize; public IntPtr CredentialBlob; public uint Persist;
    public uint AttributeCount; public IntPtr Attributes; public string TargetAlias; public string UserName;
  }}
  [DllImport("advapi32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
  public static extern bool CredRead(string target, uint type, uint reservedFlag, out IntPtr credentialPtr);
  [DllImport("advapi32.dll", SetLastError = true)]
  public static extern void CredFree(IntPtr buffer);
  public static string Read(string target) {{
    IntPtr p;
    if (!CredRead(target, 1, 0, out p)) return null;
    try {{
      var c = (CREDENTIAL)Marshal.PtrToStructure(p, typeof(CREDENTIAL));
      string secret = "";
      if (c.CredentialBlob != IntPtr.Zero && c.CredentialBlobSize > 0) {{
        byte[] bytes = new byte[c.CredentialBlobSize];
        Marshal.Copy(c.CredentialBlob, bytes, 0, (int)c.CredentialBlobSize);
        secret = Encoding.UTF8.GetString(bytes);
      }}
      return (c.UserName ?? "") + "\n" + secret;
    }} finally {{ CredFree(p); }}
  }}
}}
"@
$r = [ZedCred]::Read({target_json})
if ($null -eq $r) {{ exit 2 }}
Write-Output $r"#
        );
        let out = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output(),
        )
        .await
        .map_err(|_| "Timed out reading Windows Credential Manager".to_string())?
        .map_err(|e| format!("Failed to read Windows credentials: {e}"))?;
        if !out.status.success() {
            if out.status.code() == Some(2) {
                return Err("Zed credentials not found in Windows Credential Manager".to_string());
            }
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "Failed to read Windows credentials".to_string()
            } else {
                err
            });
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let Some((u, s)) = text.split_once('\n') else {
            return Err("Malformed Windows credential payload".to_string());
        };
        let user_id = u.trim().to_string();
        let access_token = s.trim_end_matches(&['\r', '\n'][..]).to_string();
        if user_id.is_empty() || access_token.is_empty() {
            return Err("Windows Credential Manager entry missing username or secret".to_string());
        }
        return Ok((user_id, access_token));
    }

    if cfg!(target_os = "macos") {
        let stripped = credentials_url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let mut servers = vec![credentials_url.to_string()];
        if !stripped.is_empty() && !servers.iter().any(|s| s == stripped) {
            servers.push(stripped.to_string());
        }
        if !servers.iter().any(|s| s == "zed.dev") {
            servers.push("zed.dev".to_string());
        }
        let mut last_err: Option<String> = None;
        let pw_re = Regex::new(r#"(?m)password:\s*"(.*)"\s*$"#).ok();
        let acct_re = Regex::new(r#""acct"<blob>="([^"]*)""#).ok();
        let acct_hex_re = Regex::new(r#""acct"<blob>=0x[0-9A-Fa-f]+\s+"([^"]*)""#).ok();
        for server in servers {
            let out = tokio::time::timeout(
                Duration::from_secs(8),
                tokio::process::Command::new("security")
                    .args(["find-internet-password", "-s", &server, "-g"])
                    .output(),
            )
            .await;
            let Ok(Ok(o)) = out else { continue };
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            );
            let password = pw_re
                .as_ref()
                .and_then(|re| re.captures(&combined))
                .and_then(|c| c.get(1))
                .map(|m| {
                    let mut out = String::new();
                    let mut chars = m.as_str().chars();
                    while let Some(ch) = chars.next() {
                        if ch == '\\' {
                            if let Some(next) = chars.next() {
                                out.push(next);
                            }
                        } else {
                            out.push(ch);
                        }
                    }
                    out
                });
            let account = acct_re
                .as_ref()
                .and_then(|re| re.captures(&combined))
                .and_then(|c| c.get(1))
                .or_else(|| {
                    acct_hex_re
                        .as_ref()
                        .and_then(|re| re.captures(&combined))
                        .and_then(|c| c.get(1))
                })
                .map(|m| m.as_str().to_string());
            if let (Some(pw), Some(acct)) = (&password, &account) {
                if !pw.is_empty() && !acct.is_empty() {
                    return Ok((acct.clone(), pw.clone()));
                }
            }
            if password.is_some() && account.is_none() {
                last_err = Some("Found Zed keychain password but missing account (user id)".into());
            } else if !o.status.success() {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                if !err.is_empty() {
                    last_err = Some(err);
                }
            }
        }
        return Err(
            last_err.unwrap_or_else(|| "Zed credentials not found in macOS Keychain".into())
        );
    }

    if cfg!(target_os = "linux") {
        let parse_secret_tool =
            |text: &str| -> Option<(Option<String>, Option<String>, Option<String>)> {
                let username = Regex::new(r"attribute\.username\s*=\s*(\S+)")
                    .ok()
                    .and_then(|re| re.captures(text))
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().to_string());
                let label = Regex::new(r"(?m)^\s*label\s*=\s*(.+)$")
                    .ok()
                    .and_then(|re| re.captures(text))
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().trim().to_string());
                let secret = Regex::new(r"(?m)^\s*secret\s*=\s*(.*)$")
                    .ok()
                    .and_then(|re| re.captures(text))
                    .and_then(|c| c.get(1))
                    .map(|m| m.as_str().trim().to_string());
                if username.is_none() && secret.is_none() && label.is_none() {
                    None
                } else {
                    Some((label, username, secret))
                }
            };
        let search_out = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::process::Command::new("secret-tool")
                .args(["search", "--all", "url", credentials_url])
                .output(),
        )
        .await
        .map_err(|_| "Timed out reading Linux keyring".to_string())?;
        match search_out {
            Ok(o) => {
                let merged = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&o.stderr),
                    String::from_utf8_lossy(&o.stdout)
                );
                // Split multi-entry secret-tool output on entry headers while still
                // handling single-entry stderr+stdout merged output like zedCredentials.js.
                let mut candidates: Vec<(Option<String>, String, String)> = Vec::new();
                for chunk in merged.split("\n[/") {
                    if let Some((label, Some(user), Some(sec))) = parse_secret_tool(chunk) {
                        if !user.is_empty() && !sec.is_empty() {
                            candidates.push((label, user, sec));
                        }
                    }
                }
                if candidates.is_empty() {
                    if let Some((label, Some(user), Some(sec))) = parse_secret_tool(&merged) {
                        if !user.is_empty() && !sec.is_empty() {
                            candidates.push((label, user, sec));
                        }
                    }
                }
                if let Some((_, user, sec)) = candidates
                    .iter()
                    .find(|(lbl, _, _)| lbl.as_deref() == Some(ZED_KEYRING_LABEL))
                    .or_else(|| candidates.first())
                {
                    return Ok((user.clone(), sec.clone()));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err("secret-tool not found (install libsecret / secret-tools)".to_string());
            }
            Err(_) => {}
        }
        let lookup_out = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::process::Command::new("secret-tool")
                .args(["lookup", "url", credentials_url])
                .output(),
        )
        .await
        .map_err(|_| "Timed out reading Linux keyring".to_string())?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "secret-tool not found (install libsecret / secret-tools)".to_string()
            } else {
                e.to_string()
            }
        })?;
        let access_token = String::from_utf8_lossy(&lookup_out.stdout)
            .trim()
            .to_string();
        if access_token.is_empty() {
            return Err("Empty Zed keyring secret".to_string());
        }
        let search2 = tokio::time::timeout(
            Duration::from_secs(8),
            tokio::process::Command::new("secret-tool")
                .args(["search", "--all", "url", credentials_url])
                .output(),
        )
        .await
        .map_err(|_| "Timed out reading Linux keyring".to_string())?
        .map_err(|e| e.to_string())?;
        let merged2 = format!(
            "{}\n{}",
            String::from_utf8_lossy(&search2.stderr),
            String::from_utf8_lossy(&search2.stdout)
        );
        let user_id = parse_secret_tool(&merged2)
            .and_then(|(_, u, _)| u)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Zed keyring entry missing username (user id)".to_string())?;
        return Ok((user_id, access_token));
    }

    Err(format!(
        "Zed auto-import is not supported on platform {}",
        std::env::consts::OS
    ))
}

/// `GET /api/oauth/zed/auto-import`
/// (reference: `src/app/api/oauth/zed/auto-import/route.js`).
pub async fn zed_auto_import() -> Response {
    let credentials_url = tokio::task::spawn_blocking(resolve_zed_credentials_url)
        .await
        .unwrap_or_else(|_| ZED_DEFAULT_CREDENTIALS_URL.to_string());

    match read_zed_keyring_credentials(&credentials_url).await {
        Ok((user_id, access_token)) => {
            let system_id = tokio::task::spawn_blocking(read_zed_system_id_blocking)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            json_response(
                200,
                &json!({
                    "found": true,
                    "userId": user_id,
                    "accessToken": access_token,
                    "systemId": system_id,
                    "credentialsUrl": credentials_url,
                }),
                &[],
            )
        }
        Err(err) => json_response(
            200,
            &json!({
                "found": false,
                "error": err,
                "credentialsUrl": credentials_url,
            }),
            &[],
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Codex Import Routes
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/codex/import-token`
/// (reference: `src/app/api/oauth/codex/import-token/route.js`).
pub async fn codex_import_token(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(raw_token) = body
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Access token is required" }), &[]);
    };
    let token = raw_token.trim();

    let mut email: Option<String> = None;
    let mut psd = Map::new();
    psd.insert("authMethod".into(), json!("access_token"));

    if let Some(payload) = decode_jwt_payload(token) {
        let auth = payload.get("https://api.openai.com/auth");
        let profile = payload.get("https://api.openai.com/profile");
        email = profile
            .and_then(|p| p.get("email"))
            .or_else(|| payload.get("email"))
            .or_else(|| payload.get("preferred_username"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if let Some(acct) = auth
            .and_then(|a| a.get("chatgpt_account_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            psd.insert("chatgptAccountId".into(), json!(acct));
        }
        if let Some(plan) = auth
            .and_then(|a| a.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            psd.insert("chatgptPlanType".into(), json!(plan));
        }
        if let Some(exp) = payload.get("exp").filter(|v| !v.is_null()) {
            psd.insert("jwtExp".into(), exp.clone());
        }
    }

    if email.is_none() {
        let info = extract_codex_account_info(token);
        if let Some(em) = info.email {
            email = Some(em);
        }
        if let Some(acct) = info.chatgpt_account_id {
            psd.insert("chatgptAccountId".into(), json!(acct));
        }
        if let Some(plan) = info.chatgpt_plan_type {
            psd.insert("chatgptPlanType".into(), json!(plan));
        }
    }

    let name = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| email.clone())
        .unwrap_or_else(|| "ChatGPT Access Token".to_string());

    let workspace = psd
        .get("chatgptAccountId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan = psd
        .get("chatgptPlanType")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut data = Map::new();
    data.insert("provider".into(), json!("codex"));
    data.insert("authType".into(), json!("access_token"));
    data.insert("accessToken".into(), json!(token));
    data.insert("name".into(), json!(name));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                    "name": conn.name,
                    "workspace": workspace,
                    "plan": plan,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/oauth/codex/bulk-import`
/// (reference: `src/app/api/oauth/codex/bulk-import/route.js`).
pub async fn codex_bulk_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                400,
                &json!({ "error": format!("Invalid JSON body: {e}") }),
                &[],
            );
        }
    };

    let accounts: Vec<Value> = match &body {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => {
            if let Some(Value::Array(arr)) = obj.get("accounts") {
                arr.clone()
            } else {
                vec![body.clone()]
            }
        }
        _ => Vec::new(),
    };

    if accounts.is_empty() {
        return json_response(400, &json!({ "error": "No accounts provided" }), &[]);
    }

    let mut results = Vec::with_capacity(accounts.len());
    let mut success = 0usize;
    let mut failed = 0usize;

    for (i, raw) in accounts.into_iter().enumerate() {
        let Some(mut item) = raw.as_object().cloned() else {
            results.push(json!({ "index": i, "ok": false, "error": "Item is not an object" }));
            failed += 1;
            continue;
        };

        for server_field in ["id", "provider", "authType", "createdAt", "updatedAt"] {
            item.remove(server_field);
        }

        let access_token = item
            .get("accessToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let Some(access_token) = access_token else {
            results.push(json!({ "index": i, "ok": false, "error": "Missing accessToken" }));
            failed += 1;
            continue;
        };

        let mut psd = item
            .get("providerSpecificData")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let needs_email = item
            .get("email")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());
        let needs_account_id = psd
            .get("chatgptAccountId")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());
        let needs_plan_type = psd
            .get("chatgptPlanType")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());

        if needs_email || needs_account_id || needs_plan_type {
            let source_tok = item
                .get("idToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(access_token.as_str());
            let info = extract_codex_account_info(source_tok);
            if needs_email {
                if let Some(em) = info.email {
                    item.insert("email".into(), json!(em));
                }
            }
            if needs_account_id {
                if let Some(acct) = info.chatgpt_account_id {
                    psd.insert("chatgptAccountId".into(), json!(acct));
                }
            }
            if needs_plan_type {
                if let Some(plan) = info.chatgpt_plan_type {
                    psd.insert("chatgptPlanType".into(), json!(plan));
                }
            }
        }
        if !psd.is_empty() {
            item.insert("providerSpecificData".into(), Value::Object(psd));
        }

        let has_expires_at = item
            .get("expiresAt")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if !has_expires_at {
            if let Some(exp_in) = item
                .get("expiresIn")
                .and_then(Value::as_f64)
                .filter(|&v| v > 0.0)
            {
                item.insert("expiresAt".into(), json!(iso_from_now_secs(exp_in as i64)));
            }
        }

        if !item.contains_key("testStatus") {
            item.insert("testStatus".into(), json!("active"));
        }
        if !item.contains_key("isActive") {
            item.insert("isActive".into(), json!(true));
        }
        if item
            .get("lastRefreshAt")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
        {
            item.insert("lastRefreshAt".into(), json!(now_iso()));
        }

        let mut data = Map::new();
        data.insert("provider".into(), json!("codex"));
        data.insert("authType".into(), json!("oauth"));
        for (k, v) in item {
            data.insert(k, v);
        }

        match state.db.create_provider_connection(data).await {
            Ok(created) => {
                results.push(json!({ "index": i, "ok": true, "id": created.id }));
                success += 1;
            }
            Err(e) => {
                results.push(json!({ "index": i, "ok": false, "error": e.to_string() }));
                failed += 1;
            }
        }
    }

    json_response(
        200,
        &json!({
            "success": success,
            "failed": failed,
            "results": results,
        }),
        &[],
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Grok CLI Bulk Import
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/grok-cli/bulk-import`
/// (reference: `src/app/api/oauth/grok-cli/bulk-import/route.js`).
pub async fn grok_cli_bulk_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return json_response(
                400,
                &json!({ "error": format!("Invalid JSON body: {e}") }),
                &[],
            );
        }
    };

    let accounts: Vec<Value> = match &body {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => {
            if let Some(Value::Array(arr)) = obj.get("accounts") {
                arr.clone()
            } else {
                vec![body.clone()]
            }
        }
        _ => Vec::new(),
    };

    if accounts.is_empty() {
        return json_response(400, &json!({ "error": "No accounts provided" }), &[]);
    }

    let total = accounts.len();
    let mut results = Vec::with_capacity(total);
    let mut success = 0usize;
    let mut failed = 0usize;

    for (i, raw) in accounts.into_iter().enumerate() {
        let Some(obj) = raw.as_object() else {
            failed += 1;
            results.push(json!({ "index": i, "ok": false, "error": "Item is not an object" }));
            continue;
        };

        let access_token = obj
            .get("access_token")
            .or_else(|| obj.get("accessToken"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let Some(access_token) = access_token else {
            failed += 1;
            results.push(
                json!({ "index": i, "ok": false, "error": "Missing access_token / accessToken" }),
            );
            continue;
        };

        let refresh_token = obj
            .get("refresh_token")
            .or_else(|| obj.get("refreshToken"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let id_token = obj
            .get("id_token")
            .or_else(|| obj.get("idToken"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let email = obj
            .get("email")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| decode_xai_id_token_email(id_token))
            .or_else(|| extract_email_from_access_token(access_token));

        let mut expires_at = obj
            .get("expires_at")
            .or_else(|| obj.get("expiresAt"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if expires_at.is_none() {
            if let Some(exp_in) = obj
                .get("expires_in")
                .or_else(|| obj.get("expiresIn"))
                .and_then(Value::as_f64)
                .filter(|&v| v > 0.0)
            {
                expires_at = Some(iso_from_now_secs(exp_in as i64));
            }
        }

        let mut psd = Map::new();
        psd.insert("authMethod".into(), json!("device_code"));
        if let Some(idt) = id_token {
            psd.insert("idToken".into(), json!(idt));
        }
        if let Some(em) = &email {
            psd.insert("email".into(), json!(em));
        }
        if let Some(extra_psd) = obj.get("providerSpecificData").and_then(Value::as_object) {
            for (k, v) in extra_psd {
                psd.insert(k.clone(), v.clone());
            }
        }

        let mut data = Map::new();
        data.insert("provider".into(), json!("grok-cli"));
        data.insert("authType".into(), json!("oauth"));
        data.insert("accessToken".into(), json!(access_token));
        data.insert("refreshToken".into(), json!(refresh_token));
        data.insert("expiresAt".into(), json!(expires_at));
        data.insert("email".into(), json!(email));
        if let Some(dn) = obj
            .get("displayName")
            .or_else(|| obj.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            data.insert("displayName".into(), json!(dn));
        }
        data.insert("providerSpecificData".into(), Value::Object(psd));
        data.insert("testStatus".into(), json!("active"));

        match state.db.create_provider_connection(data).await {
            Ok(created) => {
                success += 1;
                results.push(json!({
                    "index": i,
                    "ok": true,
                    "id": created.id,
                    "email": created.email,
                }));
            }
            Err(e) => {
                failed += 1;
                results.push(json!({ "index": i, "ok": false, "error": e.to_string() }));
            }
        }
    }

    json_response(
        200,
        &json!({
            "total": total,
            "success": success,
            "failed": failed,
            "results": results,
        }),
        &[],
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. Kiro Static Routes (api-key, import, import-cli-proxy, social-authorize, social-exchange)
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/kiro/api-key`
/// (reference: `src/app/api/oauth/kiro/api-key/route.js`, `src/lib/oauth/services/kiro.js`).
pub async fn kiro_api_key(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "API key validation failed" }), &[]);
    };
    let Some(api_key) = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "API key is required" }), &[]);
    };
    let region = body
        .get("region")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1");

    // SSRF guard: region must match AWS region allowlist
    if assert_valid_aws_region(region).is_err() {
        return json_response(500, &json!({ "error": "API key validation failed" }), &[]);
    }

    // Live validation against Amazon Q ListAvailableModels (TokenType=API_KEY)
    let endpoint = format!("https://q.{region}.amazonaws.com/ListAvailableModels?origin=AI_EDITOR");
    let client = match state.http.client_for(&endpoint, None) {
        Ok(c) => c,
        Err(_) => return json_response(500, &json!({ "error": "API key validation failed" }), &[]),
    };
    let id_headers = build_kiro_identity_headers(api_key, "runtime");
    let mut req = client
        .get(&endpoint)
        .header("Authorization", format!("Bearer {api_key}"))
        .header("TokenType", "API_KEY")
        .header("Accept", "application/json");
    for (k, v) in &id_headers {
        req = req.header(*k, v.as_str());
    }
    let resp = match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
        Ok(Ok(r)) if r.status().is_success() => r,
        _ => return json_response(500, &json!({ "error": "API key validation failed" }), &[]),
    };
    let models_json: Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return json_response(500, &json!({ "error": "API key validation failed" }), &[]),
    };
    let models_len = models_json
        .get("models")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if models_len == 0 {
        return json_response(500, &json!({ "error": "API key validation failed" }), &[]);
    }

    let email = extract_email_from_access_token(api_key);
    let expires = iso_from_now_secs(365 * 24 * 60 * 60);

    let mut psd = Map::new();
    psd.insert("region".into(), json!(region));
    psd.insert("authMethod".into(), json!("api_key"));
    psd.insert("provider".into(), json!("API Key"));

    let mut data = Map::new();
    data.insert("provider".into(), json!("kiro"));
    data.insert("authType".into(), json!("api_key"));
    data.insert("accessToken".into(), json!(api_key));
    data.insert("refreshToken".into(), Value::Null);
    data.insert("expiresAt".into(), json!(expires));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "API key validation failed" }), &[]),
    }
}

/// `POST /api/oauth/kiro/import`
/// (reference: `src/app/api/oauth/kiro/import/route.js`, `src/lib/oauth/services/kiro.js`).
pub async fn kiro_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(raw_refresh) = body
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Refresh token is required" }), &[]);
    };
    let refresh_token = raw_refresh.trim();
    let client_id = body
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let client_secret = body
        .get("clientSecret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let region = body
        .get("region")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1");
    let profile_arn_in = body
        .get("profileArn")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let is_idc = client_id.is_some() && client_secret.is_some();

    let (access_token, next_refresh, refreshed_profile_arn, expires_in) =
        if let (Some(cid), Some(csec)) = (client_id, client_secret) {
            if let Err(e) = assert_valid_aws_region(region) {
                return json_response(500, &json!({ "error": e }), &[]);
            }
            let endpoint = format!("https://oidc.{region}.amazonaws.com/token");
            let client = match state.http.client_for(&endpoint, None) {
                Ok(c) => c,
                Err(e) => return json_response(500, &json!({ "error": e }), &[]),
            };
            let resp = match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&endpoint)
                    .header("Content-Type", "application/json")
                    .json(&json!({
                        "clientId": cid,
                        "clientSecret": csec,
                        "refreshToken": refresh_token,
                        "grantType": "refresh_token",
                    }))
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
                Err(_) => {
                    return json_response(500, &json!({ "error": "Token refresh timed out" }), &[])
                }
            };
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return json_response(
                    500,
                    &json!({ "error": format!("Token refresh failed: {err}") }),
                    &[],
                );
            }
            let data: Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
            };
            let at = data
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let rt = data
                .get("refreshToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(refresh_token)
                .to_string();
            let arn = data
                .get("profileArn")
                .and_then(Value::as_str)
                .map(str::to_string);
            let exp = data
                .get("expiresIn")
                .and_then(Value::as_i64)
                .unwrap_or(3600);
            (at, rt, arn, exp)
        } else {
            let endpoint = format!("{KIRO_AUTH_SERVICE}/refreshToken");
            let client = match state.http.client_for(&endpoint, None) {
                Ok(c) => c,
                Err(e) => return json_response(500, &json!({ "error": e }), &[]),
            };
            let resp = match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&endpoint)
                    .header("Content-Type", "application/json")
                    .json(&json!({ "refreshToken": refresh_token }))
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
                Err(_) => {
                    return json_response(500, &json!({ "error": "Token refresh timed out" }), &[])
                }
            };
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return json_response(
                    500,
                    &json!({ "error": format!("Token refresh failed: {err}") }),
                    &[],
                );
            }
            let data: Value = match resp.json().await {
                Ok(v) => v,
                Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
            };
            let at = data
                .get("accessToken")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let rt = data
                .get("refreshToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(refresh_token)
                .to_string();
            let arn = data
                .get("profileArn")
                .and_then(Value::as_str)
                .map(str::to_string);
            let exp = data
                .get("expiresIn")
                .and_then(Value::as_i64)
                .unwrap_or(3600);
            (at, rt, arn, exp)
        };

    let email = extract_email_from_access_token(&access_token);
    let resolved_auth_method = if is_idc { "idc" } else { "imported" };
    let provider_label = if is_idc { "Enterprise" } else { "Imported" };
    let resolved_profile_arn = profile_arn_in.map(str::to_string).or(refreshed_profile_arn);

    let mut psd = Map::new();
    psd.insert("profileArn".into(), json!(resolved_profile_arn));
    psd.insert("authMethod".into(), json!(resolved_auth_method));
    psd.insert("provider".into(), json!(provider_label));
    if let (Some(cid), Some(csec)) = (client_id, client_secret) {
        psd.insert("clientId".into(), json!(cid));
        psd.insert("clientSecret".into(), json!(csec));
        psd.insert("region".into(), json!(region));
    }

    let mut data = Map::new();
    data.insert("provider".into(), json!("kiro"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(access_token));
    data.insert("refreshToken".into(), json!(next_refresh));
    data.insert("expiresAt".into(), json!(iso_from_now_secs(expires_in)));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

fn validate_microsoft_token_endpoint(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("token_endpoint is required".to_string());
    }
    let parsed =
        url::Url::parse(trimmed).map_err(|_| "token_endpoint must be a valid URL".to_string())?;
    if parsed.scheme() != "https" {
        return Err("token_endpoint must use https".to_string());
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    if !MICROSOFT_TOKEN_ENDPOINT_HOSTS.contains(&host.as_str()) {
        return Err("token_endpoint must be a Microsoft login endpoint".to_string());
    }
    Ok(parsed.to_string())
}

fn normalize_scope_value(val: Option<&Value>) -> String {
    match val {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(s)) => s.trim().to_string(),
        _ => String::new(),
    }
}

fn resolve_kiro_external_idp_expires_at(input: &Map<String, Value>, access_token: &str) -> String {
    for key in ["expired", "expires_at", "expiresAt"] {
        if let Some(v) = input.get(key) {
            if let Some(s) = v.as_str() {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
                    return dt
                        .with_timezone(&chrono::Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string();
                }
            } else if let Some(ms) = v.as_i64() {
                if let Some(dt) = chrono::DateTime::from_timestamp_millis(ms) {
                    return dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
                }
            }
        }
    }
    let expires_in = input
        .get("expires_in")
        .or_else(|| input.get("expiresIn"))
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.0);
    if expires_in.is_finite() && expires_in > 0.0 {
        return iso_from_now_secs(expires_in as i64);
    }
    if let Some(exp) =
        decode_jwt_payload(access_token).and_then(|p| p.get("exp").and_then(Value::as_i64))
    {
        if let Some(dt) = chrono::DateTime::from_timestamp(exp, 0) {
            return dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        }
    }
    iso_from_now_secs(3600)
}

/// `POST /api/oauth/kiro/import-cli-proxy`
/// (reference: `src/app/api/oauth/kiro/import-cli-proxy/route.js`, `src/lib/oauth/kiroExternalIdp.js`).
pub async fn kiro_import_cli_proxy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = match serde_json::from_slice::<Value>(&body_bytes) {
        Ok(v) => v,
        Err(e) => return json_response(400, &json!({ "error": e.to_string() }), &[]),
    };
    let raw_auth = body
        .get("cliProxyAuth")
        .filter(|v| !v.is_null())
        .or_else(|| body.get("auth").filter(|v| !v.is_null()))
        .or_else(|| body.get("json").filter(|v| !v.is_null()))
        .unwrap_or(&body);

    let parsed_val: Value = match raw_auth {
        Value::String(s) => match serde_json::from_str(s) {
            Ok(v) => v,
            Err(_) => {
                return json_response(
                    400,
                    &json!({ "error": "CLIProxyAPI auth JSON is invalid" }),
                    &[],
                );
            }
        },
        other => other.clone(),
    };
    let Some(input) = parsed_val.as_object() else {
        return json_response(
            400,
            &json!({ "error": "CLIProxyAPI auth JSON is required" }),
            &[],
        );
    };

    let get_str = |k1: &str, k2: &str| -> String {
        input
            .get(k1)
            .or_else(|| input.get(k2))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string()
    };

    let auth_method = get_str("auth_method", "authMethod");
    if !auth_method.is_empty() && auth_method != "external_idp" {
        return json_response(
            400,
            &json!({ "error": "Only external_idp Kiro auth is supported by this importer" }),
            &[],
        );
    }

    let access_token = get_str("access_token", "accessToken");
    let refresh_token = get_str("refresh_token", "refreshToken");
    let client_id = get_str("client_id", "clientId");
    let token_endpoint_raw = get_str("token_endpoint", "tokenEndpoint");
    let token_endpoint = match validate_microsoft_token_endpoint(&token_endpoint_raw) {
        Ok(u) => u,
        Err(e) => return json_response(400, &json!({ "error": e }), &[]),
    };
    let profile_arn = get_str("profile_arn", "profileArn");
    let region_raw = input
        .get("region")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let region = if region_raw.is_empty() {
        "us-east-1"
    } else {
        region_raw
    };
    let scope = normalize_scope_value(input.get("scopes").or_else(|| input.get("scope")));

    if access_token.is_empty() {
        return json_response(400, &json!({ "error": "access_token is required" }), &[]);
    }
    if refresh_token.is_empty() {
        return json_response(400, &json!({ "error": "refresh_token is required" }), &[]);
    }
    if client_id.is_empty() {
        return json_response(400, &json!({ "error": "client_id is required" }), &[]);
    }
    if scope.is_empty() {
        return json_response(400, &json!({ "error": "scopes is required" }), &[]);
    }
    if profile_arn.is_empty() {
        return json_response(400, &json!({ "error": "profile_arn is required" }), &[]);
    }

    let payload = decode_jwt_payload(&access_token);
    let email = input
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            payload.as_ref().and_then(|p| {
                p.get("email")
                    .or_else(|| p.get("preferred_username"))
                    .or_else(|| p.get("upn"))
                    .or_else(|| p.get("sub"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
        });
    let expires_at = resolve_kiro_external_idp_expires_at(input, &access_token);

    let mut psd = Map::new();
    psd.insert("profileArn".into(), json!(profile_arn));
    psd.insert("region".into(), json!(region));
    psd.insert("authMethod".into(), json!("external_idp"));
    psd.insert("provider".into(), json!("CLIProxyAPI"));
    psd.insert("clientId".into(), json!(client_id));
    psd.insert("tokenEndpoint".into(), json!(token_endpoint));
    psd.insert("scope".into(), json!(scope));

    let mut data = Map::new();
    data.insert("provider".into(), json!("kiro"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(access_token));
    data.insert("refreshToken".into(), json!(refresh_token));
    data.insert("expiresAt".into(), json!(expires_at));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(e) => json_response(400, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `GET /api/oauth/kiro/social-authorize`
/// (reference: `src/app/api/oauth/kiro/social-authorize/route.js`).
pub async fn kiro_social_authorize(OriginalUri(uri): OriginalUri) -> Response {
    let q: HashMap<String, String> = uri
        .query()
        .map(|s| {
            url::form_urlencoded::parse(s.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let provider = q.get("provider").map(String::as_str).unwrap_or("");
    if provider != "google" && provider != "github" {
        return json_response(
            400,
            &json!({ "error": "Invalid provider. Use 'google' or 'github'" }),
            &[],
        );
    }

    let (code_verifier, code_challenge, state) = generate_pkce(32);
    let idp = if provider == "google" {
        "Google"
    } else {
        "Github"
    };
    let encoded_redirect: String =
        url::form_urlencoded::byte_serialize(KIRO_SOCIAL_REDIRECT_URI.as_bytes()).collect();
    let auth_url = format!(
        "{KIRO_AUTH_SERVICE}/login?idp={idp}&redirect_uri={encoded_redirect}&code_challenge={code_challenge}&code_challenge_method=S256&state={state}&prompt=select_account"
    );

    json_response(
        200,
        &json!({
            "authUrl": auth_url,
            "state": state,
            "codeVerifier": code_verifier,
            "codeChallenge": code_challenge,
            "provider": provider,
        }),
        &[],
    )
}

/// `POST /api/oauth/kiro/social-exchange`
/// (reference: `src/app/api/oauth/kiro/social-exchange/route.js`).
pub async fn kiro_social_exchange(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let code_verifier = body
        .get("codeVerifier")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let (Some(code), Some(code_verifier)) = (code, code_verifier) else {
        return json_response(400, &json!({ "error": "Missing required fields" }), &[]);
    };
    let provider = body.get("provider").and_then(Value::as_str).unwrap_or("");
    if provider != "google" && provider != "github" {
        return json_response(400, &json!({ "error": "Invalid provider" }), &[]);
    }

    let endpoint = format!("{KIRO_AUTH_SERVICE}/oauth/token");
    let client = match state.http.client_for(&endpoint, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(20),
        client
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .json(&json!({
                "code": code,
                "code_verifier": code_verifier,
                "redirect_uri": KIRO_SOCIAL_REDIRECT_URI,
            }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "Token exchange timed out" }), &[]),
    };
    if !resp.status().is_success() {
        let err = resp.text().await.unwrap_or_default();
        return json_response(
            500,
            &json!({ "error": format!("Token exchange failed: {err}") }),
            &[],
        );
    }
    let tok: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let access_token = tok
        .get("accessToken")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let refresh_token = tok
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::to_string);
    let profile_arn = tok.get("profileArn").cloned().unwrap_or(Value::Null);
    let expires_in = tok.get("expiresIn").and_then(Value::as_i64).unwrap_or(3600);
    let email = extract_email_from_access_token(&access_token);
    let provider_cap = if provider == "google" {
        "Google"
    } else {
        "Github"
    };

    let mut psd = Map::new();
    psd.insert("profileArn".into(), profile_arn);
    psd.insert("authMethod".into(), json!(provider));
    psd.insert("provider".into(), json!(provider_cap));

    let mut data = Map::new();
    data.insert("provider".into(), json!("kiro"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(access_token));
    data.insert("refreshToken".into(), json!(refresh_token));
    data.insert("expiresAt".into(), json!(iso_from_now_secs(expires_in)));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 5. Cursor Import (GET instructions + POST validate & save)
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/oauth/cursor/import`
/// (reference: `src/app/api/oauth/cursor/import/route.js`, `src/lib/oauth/services/cursor.js`).
pub async fn cursor_import_get() -> Response {
    json_response(
        200,
        &json!({
            "provider": "cursor",
            "method": "import_token",
            "instructions": {
                "title": "How to get your Cursor token",
                "steps": [
                    "1. Open Cursor IDE and make sure you're logged in",
                    "2. Find the state.vscdb file:",
                    "   - Linux: ~/.config/Cursor/User/globalStorage/state.vscdb",
                    "   - macOS: /Users/<user>/Library/Application Support/Cursor/User/globalStorage/state.vscdb",
                    "   - Windows: %APPDATA%\\Cursor\\User\\globalStorage\\state.vscdb",
                    "3. Open the database with SQLite browser or CLI:",
                    "   sqlite3 state.vscdb \"SELECT value FROM itemTable WHERE key='cursorAuth/accessToken'\"",
                    "4. Also get the machine ID:",
                    "   sqlite3 state.vscdb \"SELECT value FROM itemTable WHERE key='storage.serviceMachineId'\"",
                    "5. Paste both values in the form below",
                ],
                "alternativeMethod": [
                    "Or use this one-liner to get both values:",
                    "sqlite3 state.vscdb \"SELECT key, value FROM itemTable WHERE key IN ('cursorAuth/accessToken', 'storage.serviceMachineId')\"",
                ],
            },
            "requiredFields": [
                {
                    "name": "accessToken",
                    "label": "Access Token",
                    "description": "From cursorAuth/accessToken in state.vscdb",
                    "type": "textarea",
                },
                {
                    "name": "machineId",
                    "label": "Machine ID",
                    "description": "From storage.serviceMachineId in state.vscdb",
                    "type": "text",
                },
            ],
        }),
        &[],
    )
}

/// `POST /api/oauth/cursor/import`
/// (reference: `src/app/api/oauth/cursor/import/route.js`, `src/lib/oauth/services/cursor.js`).
pub async fn cursor_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(raw_at) = body
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Access token is required" }), &[]);
    };
    let Some(raw_mid) = body
        .get("machineId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Machine ID is required" }), &[]);
    };
    let dpop_jwk = body.get("dpopJwk").filter(|v| !v.is_null());
    if let Some(jwk) = dpop_jwk {
        if !is_dpop_private_jwk(jwk) {
            return json_response(
                400,
                &json!({ "error": "Cursor DPoP key must be a P-256 private JWK" }),
                &[],
            );
        }
    }

    let access_token = raw_at.trim();
    let machine_id = raw_mid.trim();

    if access_token.starts_with("cursor-safe-storage:") {
        return json_response(
            500,
            &json!({ "error": "This Cursor login is encrypted at rest. Auto-import decrypts the Cursor Safe Storage keychain item; pasting the database value will not work." }),
            &[],
        );
    }
    if access_token.len() < 50 {
        return json_response(
            500,
            &json!({ "error": "Invalid token format. Token appears too short." }),
            &[],
        );
    }
    let stripped_mid = machine_id.replace('-', "");
    if !CURSOR_UUID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&stripped_mid))
    {
        return json_response(
            500,
            &json!({ "error": "Invalid machine ID format. Expected UUID format." }),
            &[],
        );
    }

    let jwt = decode_jwt_payload(access_token);
    let email = jwt
        .as_ref()
        .and_then(|p| p.get("email").or_else(|| p.get("sub")))
        .and_then(Value::as_str)
        .map(str::to_string);
    let user_id = jwt
        .as_ref()
        .and_then(|p| p.get("sub").or_else(|| p.get("user_id")))
        .and_then(Value::as_str)
        .map(str::to_string);

    let refresh_token = body
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with(CURSOR_SESSION_REFRESH_PREFIX))
        .map(str::to_string);

    let mut psd = Map::new();
    psd.insert("machineId".into(), json!(machine_id));
    psd.insert("authMethod".into(), json!("imported"));
    psd.insert("provider".into(), json!("Imported"));
    if let Some(uid) = user_id {
        psd.insert("userId".into(), json!(uid));
    }
    if let Some(jwk) = dpop_jwk.filter(|v| is_dpop_private_jwk(v)) {
        psd.insert("dpopJwk".into(), jwk.clone());
        psd.insert("tokenType".into(), json!("DPoP"));
    }

    let mut data = Map::new();
    data.insert("provider".into(), json!("cursor"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(access_token));
    data.insert("refreshToken".into(), json!(refresh_token));
    data.insert("expiresAt".into(), json!(iso_from_now_secs(86400)));
    data.insert("email".into(), json!(email));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 6. iFlow Cookie Auth
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/iflow/cookie`
/// (reference: `src/app/api/oauth/iflow/cookie/route.js`).
pub async fn iflow_cookie(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(cookie) = body
        .get("cookie")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Cookie is required" }), &[]);
    };
    let trimmed = cookie.trim();
    if !trimmed.contains("BXAuth=") {
        return json_response(
            400,
            &json!({ "error": "Cookie must contain BXAuth field" }),
            &[],
        );
    }
    let normalized_cookie = if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    };

    const IFLOW_URL: &str = "https://platform.iflow.cn/api/openapi/apikey";
    const CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/91.0.4472.124 Safari/537.36";

    let client = match state.http.client_for(IFLOW_URL, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    // Step 1: GET API key info to get the name
    let get_resp = match tokio::time::timeout(
        Duration::from_secs(20),
        client
            .get(IFLOW_URL)
            .header("Cookie", &normalized_cookie)
            .header("Accept", "application/json, text/plain, */*")
            .header("User-Agent", CHROME_UA)
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .header("Sec-Fetch-Dest", "empty")
            .header("Sec-Fetch-Mode", "cors")
            .header("Sec-Fetch-Site", "same-origin")
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "iFlow API key info request timed out" }),
                &[],
            )
        }
    };
    if !get_resp.status().is_success() {
        let status = get_resp.status().as_u16();
        let err_text = get_resp.text().await.unwrap_or_default();
        return json_response(
            status,
            &json!({ "error": format!("Failed to fetch API key info: {err_text}") }),
            &[],
        );
    }
    let get_result: Value = match get_resp.json().await {
        Ok(v) => v,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    if get_result.get("success") != Some(&Value::Bool(true)) {
        let msg = get_result
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown error");
        return json_response(
            400,
            &json!({ "error": format!("API key fetch failed: {msg}") }),
            &[],
        );
    }
    let Some(key_name) = get_result
        .get("data")
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(
            400,
            &json!({ "error": "Missing name in API key info" }),
            &[],
        );
    };

    // Step 2: POST to refresh API key
    let post_resp = match tokio::time::timeout(
        Duration::from_secs(20),
        client
            .post(IFLOW_URL)
            .header("Cookie", &normalized_cookie)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/plain, */*")
            .header("User-Agent", CHROME_UA)
            .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
            .header("Origin", "https://platform.iflow.cn")
            .header("Referer", "https://platform.iflow.cn/")
            .json(&json!({ "name": key_name }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "iFlow API key refresh request timed out" }),
                &[],
            )
        }
    };
    if !post_resp.status().is_success() {
        let status = post_resp.status().as_u16();
        let err_text = post_resp.text().await.unwrap_or_default();
        return json_response(
            status,
            &json!({ "error": format!("Failed to refresh API key: {err_text}") }),
            &[],
        );
    }
    let post_result: Value = match post_resp.json().await {
        Ok(v) => v,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    if post_result.get("success") != Some(&Value::Bool(true)) {
        let msg = post_result
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("Unknown error");
        return json_response(
            400,
            &json!({ "error": format!("API key refresh failed: {msg}") }),
            &[],
        );
    }
    let refreshed = post_result.get("data");
    let Some(refreshed_api_key) = refreshed
        .and_then(|d| d.get("apiKey"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Missing API key in response" }), &[]);
    };
    let refreshed_name = refreshed
        .and_then(|d| d.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(key_name);
    let expire_time = refreshed
        .and_then(|d| d.get("expireTime"))
        .cloned()
        .unwrap_or(Value::Null);

    let bx_auth = IFLOW_BXAUTH_RE
        .as_ref()
        .and_then(|re| re.captures(&normalized_cookie))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
        .unwrap_or("");
    let cookie_to_save = if bx_auth.is_empty() {
        String::new()
    } else {
        format!("BXAuth={bx_auth};")
    };

    let mut psd = Map::new();
    psd.insert("cookie".into(), json!(cookie_to_save));
    psd.insert("expireTime".into(), expire_time.clone());

    let mut data = Map::new();
    data.insert("provider".into(), json!("iflow"));
    data.insert("authType".into(), json!("cookie"));
    data.insert("name".into(), json!(refreshed_name));
    data.insert("email".into(), json!(refreshed_name));
    data.insert("apiKey".into(), json!(refreshed_api_key));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));
    data.insert("isActive".into(), json!(true));

    let masked_key: String = refreshed_api_key.chars().take(10).collect();

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                    "apiKey": format!("{masked_key}..."),
                    "expireTime": expire_time,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 7. GitLab PAT Auth
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/gitlab/pat`
/// (reference: `src/app/api/oauth/gitlab/pat/route.js`).
pub async fn gitlab_pat(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid request body" }), &[]);
    };
    let Some(token) = body
        .get("token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(
            400,
            &json!({ "error": "Personal Access Token is required" }),
            &[],
        );
    };
    let base = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(GITLAB_DEFAULT_BASE)
        .trim_end_matches('/');
    let user_url = format!("{base}/api/v4/user");
    let Ok(parsed_url) = url::Url::parse(&user_url) else {
        return json_response(400, &json!({ "error": "Invalid GitLab baseUrl" }), &[]);
    };
    if parsed_url.scheme() != "http" && parsed_url.scheme() != "https" {
        return json_response(
            400,
            &json!({ "error": "Invalid GitLab baseUrl scheme" }),
            &[],
        );
    }

    let client = match state.http.client_for(&user_url, None) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };
    let user_res = match tokio::time::timeout(
        Duration::from_secs(20),
        client
            .get(&user_url)
            .header("Private-Token", token)
            .header("Accept", "application/json")
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "GitLab token verification timed out" }),
                &[],
            )
        }
    };
    if !user_res.status().is_success() {
        let err = user_res.text().await.unwrap_or_default();
        return json_response(
            401,
            &json!({ "error": format!("GitLab token verification failed: {err}") }),
            &[],
        );
    }
    let user: Value = match user_res.json().await {
        Ok(v) => v,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            user.get("public_email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("");
    let username = user.get("username").and_then(Value::as_str).unwrap_or("");
    let name = user.get("name").and_then(Value::as_str).unwrap_or("");
    let display_name = if !name.is_empty() {
        name
    } else if !username.is_empty() {
        username
    } else {
        email
    };

    let mut psd = Map::new();
    psd.insert("username".into(), json!(username));
    psd.insert("email".into(), json!(email));
    psd.insert("name".into(), json!(name));
    psd.insert("baseUrl".into(), json!(base));
    psd.insert("authKind".into(), json!("personal_access_token"));

    let mut data = Map::new();
    data.insert("provider".into(), json!("gitlab"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(token));
    data.insert("refreshToken".into(), Value::Null);
    data.insert("expiresAt".into(), Value::Null);
    data.insert("email".into(), json!(email));
    data.insert("displayName".into(), json!(display_name));
    data.insert("testStatus".into(), json!("active"));
    data.insert("providerSpecificData".into(), Value::Object(psd));

    match state.db.create_provider_connection(data).await {
        Ok(_) => json_response(200, &json!({ "success": true }), &[]),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 8. Zed Import & Shared Auth Helpers
// ─────────────────────────────────────────────────────────────────────────────

/// `fetchZedAuthenticatedUser(credentials)` (`open-sse/shared/zedAuth.js`).
pub(crate) async fn fetch_zed_authenticated_user(
    state: &AppState,
    user_id: &str,
    access_token: &str,
    system_id: Option<&str>,
) -> Result<Value, String> {
    if user_id.is_empty() || access_token.is_empty() {
        return Err("Zed credential is missing userId or accessToken".to_string());
    }
    let url = format!("{ZED_CLOUD_BASE_URL}/client/users/me");
    let client = state.http.client_for(&url, None)?;
    let mut req = client
        .get(&url)
        .header("Accept", "application/json")
        .header("Authorization", format!("{user_id} {access_token}"));
    if let Some(sid) = system_id.filter(|s| !s.is_empty()) {
        req = req.header(ZED_HEADER_SYSTEM_ID, sid);
    }
    let res = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .map_err(|_| "Zed token validation timed out".to_string())?
        .map_err(|e| e.to_string())?;
    let status = res.status().as_u16();
    let ok = res.status().is_success();
    let text = res.text().await.unwrap_or_default();
    let data: Value = if text.is_empty() {
        Value::Null
    } else {
        serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }))
    };
    if !ok {
        let msg = data
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| {
                data.get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(Value::as_str)
            })
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                if text.is_empty() {
                    format!("HTTP {status}")
                } else {
                    text
                }
            });
        return Err(msg);
    }
    Ok(data)
}

fn normalize_zed_org_id(val: Option<&Value>) -> String {
    let Some(v) = val else {
        return String::new();
    };
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .first()
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        Value::Object(obj) => obj
            .get("0")
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default(),
        other => other.to_string(),
    }
}

/// `resolveZedOrganizationId(credentials, userInfo)` (`open-sse/shared/zedAuth.js`).
pub(crate) fn resolve_zed_organization_id(
    psd: Option<&Map<String, Value>>,
    user_info: Option<&Value>,
) -> String {
    if let Some(m) = psd {
        let explicit = normalize_zed_org_id(
            m.get("organizationId")
                .or_else(|| m.get("defaultOrganizationId")),
        );
        if !explicit.is_empty() {
            return explicit;
        }
    }
    let Some(ui) = user_info else {
        return String::new();
    };
    let from_user = normalize_zed_org_id(
        ui.get("default_organization_id")
            .or_else(|| ui.get("defaultOrganizationId")),
    );
    if !from_user.is_empty() {
        return from_user;
    }
    let orgs = ui
        .get("organizations")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let org = orgs
        .iter()
        .find(|item| item.get("is_personal") == Some(&Value::Bool(true)))
        .or_else(|| orgs.first());
    normalize_zed_org_id(org.and_then(|o| o.get("id")))
}

/// `POST /api/oauth/zed/import`
/// (reference: `src/app/api/oauth/zed/import/route.js`).
pub async fn zed_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let access_token = body
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let user_id = match body.get("userId") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let system_id = body
        .get("systemId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    if access_token.is_empty() {
        return json_response(400, &json!({ "error": "Access token is required" }), &[]);
    }
    if user_id.is_empty() {
        return json_response(400, &json!({ "error": "User id is required" }), &[]);
    }

    let user_info = match fetch_zed_authenticated_user(
        &state,
        &user_id,
        access_token,
        Some(&system_id),
    )
    .await
    {
        Ok(ui) => ui,
        Err(e) => {
            return json_response(
                401,
                &json!({ "error": if e.is_empty() { "Zed token validation failed".to_string() } else { e } }),
                &[],
            );
        }
    };

    let organization_id = resolve_zed_organization_id(None, Some(&user_info));
    let email = user_info
        .get("email")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let display_name = user_info
        .get("name")
        .or_else(|| user_info.get("display_name"))
        .or_else(|| user_info.get("username"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Zed {user_id}"));

    let mut psd = Map::new();
    psd.insert("authMethod".into(), json!("imported"));
    psd.insert("userId".into(), json!(user_id));
    psd.insert("systemId".into(), json!(system_id));
    psd.insert("organizationId".into(), json!(organization_id));

    let mut data = Map::new();
    data.insert("provider".into(), json!("zed"));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(access_token));
    data.insert("refreshToken".into(), Value::Null);
    data.insert("expiresAt".into(), Value::Null);
    data.insert("email".into(), json!(email));
    data.insert("displayName".into(), json!(display_name));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                    "displayName": conn_display_name(&conn),
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// 9. Xiaomi MiMo API Key + Session Login (start / status)
// ─────────────────────────────────────────────────────────────────────────────

/// `POST /api/oauth/xiaomi-mimo/api-key`
/// (reference: `src/app/api/oauth/xiaomi-mimo/api-key/route.js`).
pub async fn xiaomi_mimo_api_key(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(500, &json!({ "error": "API key import failed" }), &[]);
    };
    let key = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let mimo_pass_token = body
        .get("mimoPassToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mimo_user_id = body
        .get("mimoUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mimo_c_user_id = body
        .get("mimoCUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let uid = match body.get("uid") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    let norm_region = body
        .get("region")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());

    let session_only = key.is_empty() && mimo_pass_token.is_some();
    if key.is_empty() && mimo_pass_token.is_none() {
        return json_response(400, &json!({ "error": "API key is required" }), &[]);
    }
    if !key.is_empty() && !key.starts_with("sk-") {
        return json_response(
            400,
            &json!({ "error": "Invalid key format — expected sk- prefix" }),
            &[],
        );
    }

    let effective_base = body
        .get("baseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("https://api.xiaomimimo.com/v1")
        .trim_end_matches('/');

    // Soft-validate API key against /models (10s timeout)
    let mut validated = false;
    let mut model_count = 0usize;
    if !key.is_empty() {
        let models_url = format!("{effective_base}/models");
        if let Ok(client) = state.http.client_for(&models_url, None) {
            if let Ok(Ok(resp)) = tokio::time::timeout(
                Duration::from_secs(10),
                client
                    .get(&models_url)
                    .header("Authorization", format!("Bearer {key}"))
                    .header("X-Mimo-Source", "mimocode-cli")
                    .send(),
            )
            .await
            {
                if resp.status().is_success() {
                    if let Ok(data) = resp.json::<Value>().await {
                        model_count = data
                            .get("data")
                            .and_then(Value::as_array)
                            .map_or(0, Vec::len);
                    }
                    validated = true;
                }
            }
        }
    }

    // Dedup against existing xiaomi-mimo connections
    let all_mimo = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some("xiaomi-mimo".into()),
            is_active: None,
        })
        .await
        .unwrap_or_default();

    let expected_email = uid.as_ref().map(|u| format!("{u}@xiaomi"));
    let existing = all_mimo.into_iter().find(|c| {
        if let Some(em) = &expected_email {
            if c.email.as_deref() == Some(em.as_str()) {
                return true;
            }
        }
        if !key.is_empty() && c.access_token() == Some(key) {
            return true;
        }
        if session_only {
            if let Some(muid) = mimo_user_id {
                let cpsd = c.provider_specific_data();
                if cpsd.get("mimoUserId").and_then(Value::as_str) == Some(muid) {
                    let existing_reg = cpsd.get("region").and_then(Value::as_str).unwrap_or("cn");
                    if norm_region.is_none_or(|nr| existing_reg == nr) {
                        return true;
                    }
                }
            }
        }
        false
    });

    if let Some(existing) = existing {
        let mut merged_psd = existing.provider_specific_data();
        let existing_uid = merged_psd.get("uid").cloned().unwrap_or(Value::Null);
        let existing_base = merged_psd
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or(effective_base)
            .to_string();
        let existing_region = merged_psd
            .get("region")
            .and_then(Value::as_str)
            .unwrap_or("cn")
            .to_string();
        let existing_method = merged_psd
            .get("authMethod")
            .and_then(Value::as_str)
            .unwrap_or("api_key")
            .to_string();
        let existing_pt = merged_psd
            .get("mimoPassToken")
            .cloned()
            .unwrap_or(Value::Null);
        let existing_muid = merged_psd.get("mimoUserId").cloned().unwrap_or(Value::Null);
        let existing_mcuid = merged_psd
            .get("mimoCUserId")
            .or_else(|| merged_psd.get("mimoUserId"))
            .cloned()
            .unwrap_or(Value::Null);

        merged_psd.insert(
            "uid".into(),
            uid.as_ref().map(|u| json!(u)).unwrap_or(existing_uid),
        );
        merged_psd.insert(
            "baseUrl".into(),
            if !key.is_empty() {
                json!(effective_base)
            } else {
                json!(existing_base)
            },
        );
        merged_psd.insert(
            "region".into(),
            json!(norm_region.unwrap_or(&existing_region)),
        );
        merged_psd.insert(
            "authMethod".into(),
            json!(if session_only {
                "session"
            } else {
                &existing_method
            }),
        );
        merged_psd.insert(
            "mimoPassToken".into(),
            mimo_pass_token.map(|v| json!(v)).unwrap_or(existing_pt),
        );
        merged_psd.insert(
            "mimoUserId".into(),
            mimo_user_id.map(|v| json!(v)).unwrap_or(existing_muid),
        );
        merged_psd.insert(
            "mimoCUserId".into(),
            mimo_c_user_id.map(|v| json!(v)).unwrap_or(existing_mcuid),
        );
        merged_psd.insert("modelCount".into(), json!(model_count));

        let mut patch = Map::new();
        patch.insert(
            "accessToken".into(),
            if !key.is_empty() {
                json!(key)
            } else {
                existing
                    .access_token()
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null)
            },
        );
        patch.insert("providerSpecificData".into(), Value::Object(merged_psd));
        if validated {
            patch.insert("testStatus".into(), json!("active"));
        } else if let Some(ts) = existing.get("testStatus") {
            patch.insert("testStatus".into(), ts.clone());
        }

        let _ = state
            .db
            .update_provider_connection(&existing.id, patch)
            .await;
        return json_response(
            200,
            &json!({
                "success": true,
                "validated": validated,
                "modelCount": model_count,
                "updated": true,
                "connection": {
                    "id": existing.id,
                    "provider": existing.provider,
                    "email": existing.email,
                    "displayName": conn_display_name(&existing),
                }
            }),
            &[],
        );
    }

    let display_name = match &uid {
        Some(u) if session_only => format!("Xiaomi {u} (Session)"),
        Some(u) => format!("Xiaomi {u}"),
        None => "Xiaomi MiMo".to_string(),
    };

    let mut psd = Map::new();
    psd.insert("uid".into(), json!(uid));
    psd.insert("baseUrl".into(), json!(effective_base));
    psd.insert(
        "authMethod".into(),
        json!(if session_only { "session" } else { "api_key" }),
    );
    psd.insert(
        "provider".into(),
        json!(if session_only {
            "Session Login"
        } else {
            "API Key"
        }),
    );
    psd.insert("region".into(), json!(norm_region.unwrap_or("cn")));
    psd.insert("modelCount".into(), json!(model_count));
    psd.insert("mimoPassToken".into(), json!(mimo_pass_token));
    psd.insert("mimoUserId".into(), json!(mimo_user_id));
    psd.insert("mimoCUserId".into(), json!(mimo_c_user_id));

    let mut data = Map::new();
    data.insert("provider".into(), json!("xiaomi-mimo"));
    data.insert(
        "authType".into(),
        json!(if session_only { "oauth" } else { "api_key" }),
    );
    data.insert(
        "accessToken".into(),
        if !key.is_empty() {
            json!(key)
        } else {
            Value::Null
        },
    );
    data.insert("refreshToken".into(), Value::Null);
    data.insert(
        "expiresAt".into(),
        json!(iso_from_now_secs(365 * 24 * 60 * 60)),
    );
    data.insert("email".into(), json!(expected_email));
    data.insert("displayName".into(), json!(display_name));
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert(
        "testStatus".into(),
        json!(if validated || session_only {
            "active"
        } else {
            "untested"
        }),
    );

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "validated": validated,
                "modelCount": model_count,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                    "displayName": conn_display_name(&conn),
                }
            }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "API key import failed" }), &[]),
    }
}

// ── Xiaomi MiMo session cookie + proxy helpers (`src/lib/mimoLoginSession.js`) ──

fn resolve_mimo_region_base(region: &str) -> &'static str {
    match region {
        "cn" => "https://mimo-server-cn.xiaomimimo.com",
        "sgp" => "https://mimo-server-sgp.xiaomimimo.com",
        "ams" => "https://mimo-server-ams.xiaomimimo.com",
        "ru" => "https://mimo-server-ru.xiaomimimo.com",
        "in" => "https://mimo-server-in.xiaomimimo.com",
        _ => "https://mimo-server-sgp.xiaomimimo.com",
    }
}

const ALL_MIMO_BASES: &[&str] = &[
    "https://mimo-server-cn.xiaomimimo.com",
    "https://mimo-server-sgp.xiaomimimo.com",
    "https://mimo-server-ams.xiaomimimo.com",
    "https://mimo-server-ru.xiaomimimo.com",
    "https://mimo-server-in.xiaomimimo.com",
];

#[derive(Debug, Clone)]
struct MimoCookie {
    name: String,
    value: String,
    domain: String,
    path: String,
}

#[derive(Debug, Clone)]
struct MimoLoginSession {
    state: String,
    region: String,
    proxy_url: Option<String>,
    jar: HashMap<String, MimoCookie>,
    created_at: i64,
    upstream_base: &'static str,
}

fn mimo_origin_of(headers: &HeaderMap, fallback: &str) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    if let Some(host) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return format!("{proto}://{host}");
    }
    fallback.trim_end_matches('/').to_string()
}

fn mimo_encode_cookie(sess: &MimoLoginSession) -> String {
    let entries: Vec<Value> = sess
        .jar
        .values()
        .map(|c| json!([c.name, c.value, c.domain, c.path]))
        .collect();
    let make_payload = |j: &[Value]| {
        json!({
            "s": sess.state,
            "r": sess.region,
            "t": sess.created_at,
            "p": sess.proxy_url.as_deref().unwrap_or(""),
            "j": j,
        })
        .to_string()
    };
    let mut payload = make_payload(&entries);
    if payload.len() > MIMO_COOKIE_JSON_BUDGET {
        let kept: Vec<Value> = sess
            .jar
            .values()
            .filter(|c| {
                MIMO_KEEP_COOKIE_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(&c.name))
            })
            .map(|c| json!([c.name, c.value, c.domain, c.path]))
            .collect();
        payload = make_payload(&kept);
    }
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.as_bytes());
    format!("v2.{encoded}")
}

fn mimo_decode_cookie(value: &str) -> Option<MimoLoginSession> {
    let json_str = if let Some(b64) = value.strip_prefix("v2.") {
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(b64)
            .or_else(|_| {
                let std_b64 = b64.replace('-', "+").replace('_', "/");
                let pad = (4 - (std_b64.len() % 4)) % 4;
                base64::engine::general_purpose::STANDARD
                    .decode(format!("{std_b64}{}", "=".repeat(pad)))
            })
            .ok()?;
        String::from_utf8(bytes).ok()?
    } else if let Some(raw) = value.strip_prefix("v1.") {
        url::form_urlencoded::parse(format!("v={raw}").as_bytes())
            .next()
            .map(|(_, v)| v.into_owned())?
    } else {
        return None;
    };

    let payload: Value = serde_json::from_str(&json_str).ok()?;
    let created_at = payload.get("t").and_then(Value::as_i64)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    if now_ms - created_at > MIMO_SESSION_TTL_MS {
        return None;
    }
    let state = payload.get("s").and_then(Value::as_str)?.to_string();
    let r = payload.get("r").and_then(Value::as_str).unwrap_or("sgp");
    let region = match r {
        "cn" | "sgp" | "ams" | "ru" | "in" => r.to_string(),
        _ => "sgp".to_string(),
    };
    let proxy_url = payload
        .get("p")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut jar = HashMap::new();
    if let Some(arr) = payload.get("j").and_then(Value::as_array) {
        for raw in arr {
            if let Some(items) = raw.as_array() {
                if items.len() >= 4 {
                    if let (Some(n), Some(v), Some(d), Some(p)) = (
                        items[0].as_str(),
                        items[1].as_str(),
                        items[2].as_str(),
                        items[3].as_str(),
                    ) {
                        let key = format!("{n}|{d}|{p}");
                        jar.insert(
                            key,
                            MimoCookie {
                                name: n.to_string(),
                                value: v.to_string(),
                                domain: d.to_string(),
                                path: p.to_string(),
                            },
                        );
                    }
                }
            }
        }
    }
    let upstream_base = resolve_mimo_region_base(&region);
    Some(MimoLoginSession {
        state,
        region,
        proxy_url,
        jar,
        created_at,
        upstream_base,
    })
}

fn mimo_domain_match(cookie_domain: &str, host: &str) -> bool {
    let d = cookie_domain.trim_start_matches('.').to_ascii_lowercase();
    let h = host.to_ascii_lowercase();
    h == d || h.ends_with(&format!(".{d}"))
}

fn mimo_absorb_set_cookies(sess: &mut MimoLoginSession, resp: &reqwest::Response, req_url: &str) {
    let Ok(parsed_url) = url::Url::parse(req_url) else {
        return;
    };
    let default_domain = parsed_url.host_str().unwrap_or("").to_string();
    let p = parsed_url.path();
    let default_path = match p.rfind('/') {
        Some(idx) if idx > 0 => p[..=idx].to_string(),
        _ => "/".to_string(),
    };
    for hdr in resp.headers().get_all(header::SET_COOKIE) {
        let Ok(raw) = hdr.to_str() else { continue };
        let mut parts = raw.split(';');
        let Some(first) = parts.next() else { continue };
        let Some((n, v)) = first.trim().split_once('=') else {
            continue;
        };
        let name = n.trim().to_string();
        let value = v.trim().to_string();
        let mut domain = default_domain.clone();
        let mut path = default_path.clone();
        let mut expired = value == "EXPIRED";
        for attr in parts {
            let attr = attr.trim();
            let (ak, av) = match attr.split_once('=') {
                Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim()),
                None => (attr.to_ascii_lowercase(), ""),
            };
            if ak == "domain" && !av.is_empty() {
                domain = av.trim_start_matches('.').to_string();
            } else if ak == "path" && !av.is_empty() {
                path = av.to_string();
            } else if ak == "max-age" {
                if let Ok(sec) = av.parse::<i64>() {
                    if sec <= 0 {
                        expired = true;
                    }
                }
            } else if ak == "expires" && av.to_ascii_lowercase().contains("expired") {
                expired = true;
            }
        }
        let key = format!("{name}|{domain}|{path}");
        if expired || value.is_empty() {
            sess.jar.remove(&key);
        } else {
            sess.jar.insert(
                key,
                MimoCookie {
                    name,
                    value,
                    domain,
                    path,
                },
            );
        }
    }
}

fn mimo_read_session_identity(sess: &MimoLoginSession) -> Option<Value> {
    let pick = |name: &str| -> Option<String> {
        sess.jar
            .values()
            .find(|c| c.name == name && mimo_domain_match(&c.domain, MIMO_ACCOUNT_HOST))
            .map(|c| c.value.clone())
    };
    let pass_token = pick("passToken")?;
    if pass_token.is_empty() || pass_token == "EXPIRED" {
        return None;
    }
    Some(json!({
        "passToken": pass_token,
        "userId": pick("userId"),
        "cUserId": pick("cUserId"),
    }))
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let ok = matches!(
            *b,
            b'A'..=b'Z'
                | b'a'..=b'z'
                | b'0'..=b'9'
                | b'-'
                | b'_'
                | b'.'
                | b'!'
                | b'~'
                | b'*'
                | b'\''
                | b'('
                | b')'
        );
        if ok {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn encoding_variants(s: &str) -> [String; 4] {
    let v0 = s.to_string();
    let v1 = encode_uri_component(&v0);
    let v2 = encode_uri_component(&v1);
    let v3 = encode_uri_component(&v2);
    [v0, v1, v2, v3]
}

fn rewrite_mimo_bases_to_proxy(text: &str, origin: &str) -> String {
    let mut out = text.to_string();
    let proxy_base = format!("{origin}/__mimo_login/mimo");
    for &from_base in ALL_MIMO_BASES {
        let http_from = from_base.replacen("https://", "http://", 1);
        let proto_rel = from_base.trim_start_matches("https:");
        let escaped_from = from_base.replace('/', "\\/");
        let http_escaped_from = http_from.replace('/', "\\/");
        let to_http = proxy_base.replacen("https://", "http://", 1);
        let to_escaped = proxy_base.replace('/', "\\/");
        let pairs = [
            (from_base, proxy_base.as_str()),
            (http_from.as_str(), to_http.as_str()),
            (proto_rel, proxy_base.as_str()),
            (escaped_from.as_str(), to_escaped.as_str()),
            (http_escaped_from.as_str(), to_escaped.as_str()),
        ];
        for (f, t) in pairs {
            let fl = encoding_variants(f);
            let tl = encoding_variants(t);
            for i in 0..4 {
                out = out.replace(&fl[i], &tl[i]);
            }
        }
    }
    let to_l = encoding_variants(origin);
    for acct in [
        "https://account.xiaomi.com",
        "http://account.xiaomi.com",
        "//account.xiaomi.com",
    ] {
        let from_l = encoding_variants(acct);
        for i in 0..4 {
            out = out.replace(&from_l[i], &to_l[i]);
        }
    }
    out
}

async fn probe_local_http_proxy() -> Option<String> {
    let mut handles = Vec::with_capacity(MIMO_LOCAL_PROXY_PORTS.len());
    for &port in MIMO_LOCAL_PROXY_PORTS {
        handles.push(tokio::spawn(async move {
            let res = tokio::time::timeout(Duration::from_millis(500), async {
                let mut stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
                let req = "CONNECT account.xiaomi.com:443 HTTP/1.1\r\nHost: account.xiaomi.com:443\r\n\r\n";
                stream.write_all(req.as_bytes()).await.ok()?;
                let mut buf = [0u8; 64];
                let n = stream.read(&mut buf).await.ok()?;
                let line = String::from_utf8_lossy(&buf[..n]);
                if line.contains(" 200 ") || line.contains(" 202 ") {
                    Some(format!("http://127.0.0.1:{port}"))
                } else {
                    None
                }
            })
            .await;
            res.ok().flatten()
        }));
    }
    for h in handles {
        if let Ok(Some(url)) = h.await {
            return Some(url);
        }
    }
    None
}

fn build_manual_redirect_client(proxy_url: Option<&str>) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
    if let Some(p) = proxy_url {
        let proxy = reqwest::Proxy::all(p).map_err(|e| e.to_string())?;
        b = b.proxy(proxy);
    } else {
        b = b.no_proxy();
    }
    b.build().map_err(|e| e.to_string())
}

/// `POST /api/oauth/xiaomi-mimo/login/start`
/// (reference: `src/app/api/oauth/xiaomi-mimo/login/start/route.js`).
pub async fn xiaomi_mimo_login_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let mut region = "cn".to_string();
    if let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) {
        if let Some(r) = body.get("region").and_then(Value::as_str) {
            let low = r.to_ascii_lowercase();
            if matches!(low.as_str(), "cn" | "sgp" | "ams" | "ru" | "in") {
                region = low;
            }
        }
    }

    let egress = if region != "cn" {
        probe_local_http_proxy().await
    } else {
        None
    };

    let mut sess = MimoLoginSession {
        state: uuid::Uuid::new_v4().to_string(),
        region: region.clone(),
        proxy_url: egress.clone(),
        jar: HashMap::new(),
        created_at: chrono::Utc::now().timestamp_millis(),
        upstream_base: resolve_mimo_region_base(&region),
    };

    let client = match build_manual_redirect_client(egress.as_deref()) {
        Ok(c) => c,
        Err(e) => return json_response(500, &json!({ "error": e }), &[]),
    };

    // Hop 1: me -> account.xiaomi.com SSO redirect
    let me_url = format!("{}/api/user/xiaomi/me", sess.upstream_base);
    let me_res = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(&me_url)
            .header("User-Agent", MIMO_API_UA)
            .header("Accept", "text/html,application/json,*/*")
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "login start timed out" }), &[]),
    };
    mimo_absorb_set_cookies(&mut sess, &me_res, &me_url);
    let sso_loc = me_res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let Some(sso_loc) = sso_loc.filter(|s| s.contains(MIMO_ACCOUNT_HOST)) else {
        return json_response(
            502,
            &json!({
                "error": format!("Unexpected me response ({}) — no account redirect", me_res.status().as_u16()),
            }),
            &[],
        );
    };

    // Hop 2: serviceLogin -> /fe/service/login SPA
    let login_res = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(&sso_loc)
            .header("User-Agent", MIMO_SSO_UA)
            .header("Accept", "text/html,application/json,*/*")
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        Err(_) => return json_response(500, &json!({ "error": "login start timed out" }), &[]),
    };
    mimo_absorb_set_cookies(&mut sess, &login_res, &sso_loc);
    let Some(page_loc) = login_res
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
    else {
        return json_response(
            502,
            &json!({
                "error": format!("Unexpected serviceLogin response ({})", login_res.status().as_u16()),
            }),
            &[],
        );
    };

    let base_acct = url::Url::parse("https://account.xiaomi.com");
    let page_url = match base_acct.and_then(|b| b.join(&page_loc)) {
        Ok(u) => u,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };
    let origin = mimo_origin_of(&headers, &state.config.base_url);
    let path_and_query = match page_url.query() {
        Some(q) => format!("{}?{q}", page_url.path()),
        None => page_url.path().to_string(),
    };
    let proxied_path = rewrite_mimo_bases_to_proxy(&path_and_query, &origin);
    let cookie_val = format!(
        "{MIMO_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        mimo_encode_cookie(&sess),
        15 * 60
    );

    json_response(
        200,
        &json!({
            "success": true,
            "state": sess.state,
            "pageUrl": proxied_path,
            "region": region,
        }),
        &[("set-cookie".to_string(), cookie_val)],
    )
}

/// `GET /api/oauth/xiaomi-mimo/login/status`
/// (reference: `src/app/api/oauth/xiaomi-mimo/login/status/route.js`).
pub async fn xiaomi_mimo_login_status(
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let state_param = uri
        .query()
        .and_then(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .find(|(k, _)| k == "state")
                .map(|(_, v)| v.into_owned())
        })
        .unwrap_or_default();

    let sess =
        extract_cookie(&headers, MIMO_SESSION_COOKIE).and_then(|raw| mimo_decode_cookie(&raw));
    let Some(sess) = sess else {
        return json_response(404, &json!({ "status": "expired" }), &[]);
    };
    if !state_param.is_empty() && sess.state != state_param {
        return json_response(404, &json!({ "status": "expired" }), &[]);
    }

    let cookie_rearm = format!(
        "{MIMO_SESSION_COOKIE}={}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}",
        mimo_encode_cookie(&sess),
        MIMO_SESSION_TTL_MS / 1000
    );

    let Some(id_val) = mimo_read_session_identity(&sess) else {
        return json_response(
            200,
            &json!({ "status": "pending", "region": sess.region }),
            &[("set-cookie".to_string(), cookie_rearm)],
        );
    };

    let mut payload = Map::new();
    payload.insert("status".into(), json!("done"));
    payload.insert("region".into(), json!(sess.region));
    if let Some(id_obj) = id_val.as_object() {
        for (k, v) in id_obj {
            payload.insert(k.clone(), v.clone());
        }
    }
    let clear_cookie = format!("{MIMO_SESSION_COOKIE}=; Path=/; HttpOnly; Max-Age=0");
    json_response(
        200,
        &Value::Object(payload),
        &[("set-cookie".to_string(), clear_cookie)],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_and_pbkdf2_known_vectors() {
        let d = sha1_digest(b"abc");
        assert_eq!(hex::encode(d), "a9993e364706816aba3e25717850c26c9cd0d89d");
        // RFC 6070 PBKDF2-HMAC-SHA1("password", "salt", 1, 20)[..16]
        let k = pbkdf2_hmac_sha1_16(b"password", b"salt", 1);
        assert_eq!(hex::encode(k), "0c60c80f961f0e71f3a9b524af601206");
    }

    #[test]
    fn aes_256_gcm_known_vector() {
        // NIST SP 800-38D Test Case 13 (empty plaintext, zero key/nonce)
        let key = [0u8; 32];
        let nonce = [0u8; 12];
        let tag = hex::decode("530f8afbc74536b9a963b4f1c4cb738b").unwrap();
        let mut tag_arr = [0u8; 16];
        tag_arr.copy_from_slice(&tag);
        let plain = aes_256_gcm_decrypt(&key, &nonce, &[], &tag_arr).unwrap();
        assert!(plain.is_empty());
    }

    #[test]
    fn aws_region_guard_blocks_ssrf() {
        assert!(assert_valid_aws_region("us-east-1").is_ok());
        assert!(assert_valid_aws_region("eu-central-1").is_ok());
        assert!(assert_valid_aws_region("us-east-1.evil.com#").is_err());
        assert!(assert_valid_aws_region("../169.254.169.254").is_err());
    }

    #[test]
    fn mimo_session_cookie_roundtrip() {
        let mut sess = MimoLoginSession {
            state: "st-1".into(),
            region: "sgp".into(),
            proxy_url: Some("http://127.0.0.1:7890".into()),
            jar: HashMap::new(),
            created_at: chrono::Utc::now().timestamp_millis(),
            upstream_base: resolve_mimo_region_base("sgp"),
        };
        sess.jar.insert(
            "passToken|account.xiaomi.com|/".into(),
            MimoCookie {
                name: "passToken".into(),
                value: "pt-xyz".into(),
                domain: "account.xiaomi.com".into(),
                path: "/".into(),
            },
        );
        let enc = mimo_encode_cookie(&sess);
        assert!(enc.starts_with("v2."));
        let dec = mimo_decode_cookie(&enc).unwrap();
        assert_eq!(dec.state, "st-1");
        assert_eq!(dec.region, "sgp");
        let id = mimo_read_session_identity(&dec).unwrap();
        assert_eq!(id["passToken"], json!("pt-xyz"));
    }
}

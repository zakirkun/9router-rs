//! Dynamic interactive OAuth engine (`GET, POST /api/oauth/{provider}/{action}`)
//! with full per-provider authorization, token exchange, post-exchange enrichment,
//! RFC 8628 & custom device-code flows, reconnect-in-place, IDE detection,
//! MiniMax desktop auth-lease protocol, and loopback callback proxy servers
//! (reference: `src/app/api/oauth/[provider]/[action]/route.js`, `src/lib/oauth/*`,
//! `open-sse/services/{minimaxCodeLease,googleAiPlanAuth}.js`, `open-sse/config/chatgpt.js`,
//! `open-sse/shared/zedAuth.js`).

use crate::db::{now_iso, Connection, ConnectionFilter};
use crate::error::json_response;
use crate::registry;
use crate::server::api::oauth_import::{
    aes_256_gcm_decrypt, assert_valid_aws_region, build_kiro_identity_headers, decode_jwt_payload,
    decode_xai_id_token_email, extract_codex_account_info, extract_email_from_access_token,
    fetch_zed_authenticated_user, generate_pkce, iso_from_now_secs, rand_b64url,
    read_desktop_pass_token, resolve_zed_organization_id, sha256_b64url,
};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::response::Response;
use base64::Engine;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

// ─────────────────────────────────────────────────────────────────────────────
// Constants matching `_reference_9router/src/lib/oauth/constants/*` & `open-sse/*`
// ─────────────────────────────────────────────────────────────────────────────

const ANTIGRAVITY_CLIENT_ID: &str =
    "1071006060591-tmhssin2h21lcre235vtolojh4g403ep.apps.googleusercontent.com";
const ANTIGRAVITY_CLIENT_SECRET: &str = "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";
const GOOGLE_CLI_CLIENT_ID: &str =
    "681255809395-oo8ft2oprdrnp9e3aqf6av3hmdib135j.apps.googleusercontent.com";
const GOOGLE_CLI_CLIENT_SECRET: &str = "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";
const GOOGLE_AI_PLAN_CLIENT_ID: &str =
    "680186431664-n77kagmc2shlutibutg718vdv027dpl1.apps.googleusercontent.com";
const GOOGLE_AI_PLAN_CLIENT_SECRET: &str = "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";
const IFLOW_CLIENT_ID: &str = "10009311001";
const IFLOW_CLIENT_SECRET: &str = "4Z3YjXycVsQvyGF1etiNlIBB4RsqSDtW";

/// Public CLI OAuth client `(client_id, client_secret)` fallbacks for providers whose
/// credentials are stripped from `assets/registry.json` (`open-sse/providers/shared.js`,
/// `registry/{antigravity,gemini-cli,gemini,google-ai-plan,iflow}.js`).
pub(crate) fn fallback_oauth_client(provider: &str) -> Option<(&'static str, &'static str)> {
    match provider {
        "antigravity" => Some((ANTIGRAVITY_CLIENT_ID, ANTIGRAVITY_CLIENT_SECRET)),
        "gemini-cli" | "gemini" => Some((GOOGLE_CLI_CLIENT_ID, GOOGLE_CLI_CLIENT_SECRET)),
        "google-ai-plan" => Some((GOOGLE_AI_PLAN_CLIENT_ID, GOOGLE_AI_PLAN_CLIENT_SECRET)),
        "iflow" => Some((IFLOW_CLIENT_ID, IFLOW_CLIENT_SECRET)),
        _ => None,
    }
}
const GOOGLE_AI_PLAN_QUOTA_SCOPE: &str =
    "https://www.googleapis.com/auth/generative-language.peruserquota";

const CHATGPT_ISSUER: &str = "https://auth.openai.com";
const CHATGPT_AUTHORIZE_URL: &str = "https://auth.openai.com/api/accounts/authorize";
const CHATGPT_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const CHATGPT_JWKS_URL: &str = "https://auth.openai.com/.well-known/jwks.json";
const CHATGPT_RESOURCE: &str = "https://api.openai.com/v1";
const CHATGPT_PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const CHATGPT_SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const CHATGPT_CLIENT_ID: &str = "dynamic_agent_client";
const CHATGPT_AGENT_NAME: &str = "ChatGPT";
const CHATGPT_FIXED_PORT: u16 = 1456;

const CODEX_FIXED_PORT: u16 = 1455;
const XAI_FIXED_PORT: u16 = 56121;
const XAI_DEFAULT_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";
const XAI_DISCOVERY_URL: &str = "https://auth.x.ai/.well-known/openid-configuration";
const XAI_AUTHORIZE_URL: &str = "https://auth.x.ai/oauth2/authorize";
const XAI_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";
const XAI_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

const GROK_CLI_VERSION: &str = "1.0.44";
const GROK_CLI_PAGER_UA: &str = "grok-pager/1.0.44 grok-shell/1.0.44 (linux; x86_64)";

const MUSE_KEY_URL: &str = "https://api.meta.ai/muse-code/key";
const MUSE_API_VERSION: &str = "1.0.0";

const OPENDESIGN_API_BASE: &str = "https://amr-api.open-design.ai/api/v1";
const OPENDESIGN_UA: &str = "open-design-cli/1.0.0";

const TRAE_CLIENT_ID: &str = "ono9krqynydwx5";
const TRAE_CLIENT_SECRET: &str = "-";
const TRAE_UA: &str = "Trae/1.0.0 antigravity-cockpit-tools";
const TRAE_APP_VERSION: &str = "3.5.54";
const TRAE_LOGIN_GUIDANCE_URLS: &[&str] = &[
    "https://api.marscode.com/cloudide/api/v3/trae/GetLoginGuidance",
    "https://api.trae.ai/cloudide/api/v3/trae/GetLoginGuidance",
    "https://www.trae.ai/cloudide/api/v3/trae/GetLoginGuidance",
];
const TRAE_API_ORIGINS: &[&str] = &[
    "https://api.marscode.com",
    "https://api.trae.ai",
    "https://www.trae.ai",
    "https://www.marscode.com",
];

const WINDSURF_CLIENT_ID: &str = "3GUryQ7ldAeKEuD2obYnppsnmj58eP5u";
const WINDSURF_AUTH_BASE: &str = "https://www.windsurf.com";
const WINDSURF_REGISTER_BASE: &str = "https://register.windsurf.com";
const WINDSURF_DEFAULT_API_SERVER: &str = "https://server.codeium.com";
const WINDSURF_CALLBACK_PATH: &str = "/windsurf-auth-callback";
const WINDSURF_UA: &str = "antigravity-cockpit-tools";

const ZED_WEB_BASE: &str = "https://zed.dev";
const ZED_DEFAULT_NATIVE_PORT: u16 = 58443;
const ZED_PRIVATE_KEY_PREFIX: &str = "zed-rsa-pkcs1:";

const XIAOMI_DEFAULT_PLATFORM_URL: &str = "https://platform.xiaomimimo.com";
const XIAOMI_DEFAULT_BASE_URL: &str = "https://api.xiaomimimo.com/v1";
const XIAOMI_KN: &str = "mimocode";

const GOOGLE_AI_PLAN_CALLBACK_PATH: &str = "/oauth2callback";
const NOUS_INFERENCE_BASE: &str = "https://inference-api.nousresearch.com/v1";

const AUTH_LEASE_PROTOCOL_VERSION: u32 = 1;
const AUTH_LEASE_MAX_FRAME_BYTES: usize = 64 * 1024;
const AUTH_LEASE_MAX_MIN_VALIDITY_MS: i64 = 5 * 60 * 1000;

static LOOPBACK_ORIGIN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^http://(127\.0\.0\.1|localhost)(:\d+)?$").ok());
static CHATGPT_CLIENT_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^oaiapp_[A-Za-z0-9_-]+$").ok());
static LEASE_CAP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{43}$").ok());

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust Safe X25519 (RFC 7748) for Xiaomi MiMo ECDH Callback Decryption
// ─────────────────────────────────────────────────────────────────────────────

type Fe = [i64; 16];

fn fe_zero() -> Fe {
    [0; 16]
}

fn fe_one() -> Fe {
    let mut o = [0i64; 16];
    o[0] = 1;
    o
}

fn fe_carry(o: &mut Fe) {
    for i in 0..16 {
        o[i] += 1 << 16;
        let c = o[i] >> 16;
        o[(i + 1) * usize::from(i < 15)] += c - 1 + 37 * (c - 1) * i64::from(i == 15);
        o[i] -= c << 16;
    }
}

fn fe_cswap(p: &mut Fe, q: &mut Fe, b: i64) {
    let c = !(b - 1);
    for i in 0..16 {
        let t = c & (p[i] ^ q[i]);
        p[i] ^= t;
        q[i] ^= t;
    }
}

fn fe_from_bytes(n: &[u8; 32]) -> Fe {
    let mut o = [0i64; 16];
    for i in 0..16 {
        o[i] = i64::from(n[2 * i]) + (i64::from(n[2 * i + 1]) << 8);
    }
    o[15] &= 0x7fff;
    o
}

fn fe_to_bytes(n: &Fe) -> [u8; 32] {
    let mut t = *n;
    fe_carry(&mut t);
    fe_carry(&mut t);
    fe_carry(&mut t);
    let mut m = [0i64; 16];
    for _ in 0..2 {
        m[0] = t[0] - 0xffed;
        for i in 1..15 {
            m[i] = t[i] - 0xffff - ((m[i - 1] >> 16) & 1);
            m[i - 1] &= 0xffff;
        }
        m[15] = t[15] - 0x7fff - ((m[14] >> 16) & 1);
        let b = (m[15] >> 16) & 1;
        m[14] &= 0xffff;
        fe_cswap(&mut t, &mut m, 1 - b);
    }
    let mut o = [0u8; 32];
    for i in 0..16 {
        o[2 * i] = (t[i] & 0xff) as u8;
        o[2 * i + 1] = ((t[i] >> 8) & 0xff) as u8;
    }
    o
}

fn fe_add(a: &Fe, b: &Fe) -> Fe {
    let mut o = [0i64; 16];
    for i in 0..16 {
        o[i] = a[i] + b[i];
    }
    o
}

fn fe_sub(a: &Fe, b: &Fe) -> Fe {
    let mut o = [0i64; 16];
    for i in 0..16 {
        o[i] = a[i] - b[i];
    }
    o
}

fn fe_mul(a: &Fe, b: &Fe) -> Fe {
    let mut t = [0i64; 31];
    for i in 0..16 {
        for j in 0..16 {
            t[i + j] += a[i] * b[j];
        }
    }
    for i in 0..15 {
        t[i] += 38 * t[i + 16];
    }
    let mut o = [0i64; 16];
    o.copy_from_slice(&t[..16]);
    fe_carry(&mut o);
    fe_carry(&mut o);
    o
}

fn fe_sq(a: &Fe) -> Fe {
    fe_mul(a, a)
}

fn fe_inv(i: &Fe) -> Fe {
    let mut c = *i;
    for a in (0..=253).rev() {
        c = fe_sq(&c);
        if a != 2 && a != 4 {
            c = fe_mul(&c, i);
        }
    }
    c
}

fn x25519_scalarmult(scalar: &[u8; 32], point: &[u8; 32]) -> [u8; 32] {
    let mut z = *scalar;
    z[0] &= 248;
    z[31] = (z[31] & 127) | 64;

    let x = fe_from_bytes(point);
    let mut a = fe_one();
    let mut b = x;
    let mut c = fe_zero();
    let mut d = fe_one();
    let mut a121665 = fe_zero();
    a121665[0] = 0xdb41;
    a121665[1] = 1;

    for i in (0..=254).rev() {
        let r = i64::from((z[i >> 3] >> (i & 7)) & 1);
        fe_cswap(&mut a, &mut b, r);
        fe_cswap(&mut c, &mut d, r);
        let e = fe_add(&a, &c);
        a = fe_sub(&a, &c);
        c = fe_add(&b, &d);
        b = fe_sub(&b, &d);
        d = fe_sq(&e);
        let f = fe_sq(&a);
        a = fe_mul(&c, &a);
        c = fe_mul(&b, &e);
        e_and_b(&mut a, &mut c, &mut b, &mut d, &f, &x, &a121665);
        fe_cswap(&mut a, &mut b, r);
        fe_cswap(&mut c, &mut d, r);
    }

    let c_inv = fe_inv(&c);
    let res = fe_mul(&a, &c_inv);
    fe_to_bytes(&res)
}

fn e_and_b(a: &mut Fe, c: &mut Fe, b: &mut Fe, d: &mut Fe, f: &Fe, x: &Fe, a121665: &Fe) {
    let e = fe_add(a, c);
    *a = fe_sub(a, c);
    *b = fe_sq(a);
    *c = fe_sub(d, f);
    *a = fe_mul(c, a121665);
    *a = fe_add(a, d);
    *c = fe_mul(c, a);
    *a = fe_mul(d, f);
    *d = fe_mul(b, x);
    *b = fe_sq(&e);
}

fn x25519_generate_keypair() -> (String, [u8; 32]) {
    let mut priv_key = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut priv_key);
    let mut basepoint = [0u8; 32];
    basepoint[0] = 9;
    let pub_raw = x25519_scalarmult(&priv_key, &basepoint);
    // SPKI DER prefix for X25519: 302a300506032b656e032100 + 32-byte raw pubkey
    let mut spki = Vec::with_capacity(44);
    spki.extend_from_slice(&[
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x03, 0x21, 0x00,
    ]);
    spki.extend_from_slice(&pub_raw);
    let pub_b64 = base64::engine::general_purpose::STANDARD.encode(&spki);
    (pub_b64, priv_key)
}

fn xiaomi_mimo_decrypt_callback(priv_key: &[u8; 32], encrypted_b64: &str) -> Result<Value, String> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(encrypted_b64.trim())
        .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encrypted_b64.trim()))
        .map_err(|e| format!("Invalid base64 payload: {e}"))?;
    if raw.len() < 12 + 32 + 16 + 1 {
        return Err(format!("Encrypted payload too short: {} bytes", raw.len()));
    }
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&raw[0..12]);
    let mut eph_pub = [0u8; 32];
    eph_pub.copy_from_slice(&raw[12..44]);
    let ct_and_tag = &raw[44..];
    let split = ct_and_tag.len() - 16;
    let ciphertext = &ct_and_tag[..split];
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&ct_and_tag[split..]);

    let shared = x25519_scalarmult(priv_key, &eph_pub);
    let derived: [u8; 32] = Sha256::digest(shared).into();
    let decrypted = aes_256_gcm_decrypt(&derived, &nonce, ciphertext, &tag)?;
    let parsed: Value = serde_json::from_slice(&decrypted)
        .map_err(|e| format!("Decrypted payload is not valid JSON: {e}"))?;
    if !parsed.is_object() {
        return Err("Decrypted payload is not a valid object".to_string());
    }
    Ok(parsed)
}

fn xiaomi_mimo_key_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    let platform = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        std::env::consts::OS
    };
    let h = hex::encode(Sha256::digest(format!("{platform}-{host}").as_bytes()));
    let short: String = h.chars().take(8).collect();
    format!("9router-xmd-{short}")
}

fn xiaomi_mimo_build_authorize_url(public_key: &str, redirect_uri: &str, key_name: &str) -> String {
    let platform_url = std::env::var("MIMO_PLATFORM_URL")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| XIAOMI_DEFAULT_PLATFORM_URL.to_string());
    let base = format!("{}/authorize", platform_url.trim_end_matches('/'));
    if let Ok(mut url) = url::Url::parse(&base)
        .or_else(|_| url::Url::parse("https://platform.xiaomimimo.com/authorize"))
    {
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("pk", public_key);
            qp.append_pair("redirect_uri", redirect_uri);
            qp.append_pair("kn", XIAOMI_KN);
            if !key_name.is_empty() {
                qp.append_pair("key_name", key_name);
            }
        }
        return url.to_string();
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("pk", public_key);
    ser.append_pair("redirect_uri", redirect_uri);
    ser.append_pair("kn", XIAOMI_KN);
    if !key_name.is_empty() {
        ser.append_pair("key_name", key_name);
    }
    format!("https://platform.xiaomimimo.com/authorize?{}", ser.finish())
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust Safe NIST P-256 ECDSA (DPoP RFC 9449 ES256 for Google AI Ultra)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct U256([u64; 4]);

const P256_P: U256 = U256([
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
]);
const P256_N: U256 = U256([
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
]);
const P256_GX: U256 = U256([
    0xf4a1_3945_d898_c296,
    0x7703_7d81_2deb_33a0,
    0xf8bc_e6e5_63a4_40f2,
    0x6b17_d1f2_e12c_4247,
]);
const P256_GY: U256 = U256([
    0xcbb6_4068_37bf_51f5,
    0x2bce_3357_6b31_5ece,
    0x8ee7_eb4a_7c0f_9e16,
    0x4fe3_42e2_fe1a_7f9b,
]);

impl U256 {
    const ZERO: Self = Self([0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0]);

    fn from_be_bytes(b: &[u8; 32]) -> Self {
        Self([
            u64::from_be_bytes([b[24], b[25], b[26], b[27], b[28], b[29], b[30], b[31]]),
            u64::from_be_bytes([b[16], b[17], b[18], b[19], b[20], b[21], b[22], b[23]]),
            u64::from_be_bytes([b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]]),
            u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        ])
    }

    fn to_be_bytes(self) -> [u8; 32] {
        let mut out = [0u8; 32];
        out[0..8].copy_from_slice(&self.0[3].to_be_bytes());
        out[8..16].copy_from_slice(&self.0[2].to_be_bytes());
        out[16..24].copy_from_slice(&self.0[1].to_be_bytes());
        out[24..32].copy_from_slice(&self.0[0].to_be_bytes());
        out
    }

    fn is_zero(self) -> bool {
        self.0 == [0, 0, 0, 0]
    }

    fn cmp_val(self, other: Self) -> std::cmp::Ordering {
        for i in (0..4).rev() {
            match self.0[i].cmp(&other.0[i]) {
                std::cmp::Ordering::Equal => continue,
                ord => return ord,
            }
        }
        std::cmp::Ordering::Equal
    }

    fn adc(self, other: Self) -> (Self, bool) {
        let mut out = [0u64; 4];
        let mut carry = 0u128;
        for (i, slot) in out.iter_mut().enumerate() {
            let sum = u128::from(self.0[i]) + u128::from(other.0[i]) + carry;
            *slot = sum as u64;
            carry = sum >> 64;
        }
        (Self(out), carry != 0)
    }

    fn sbb(self, other: Self) -> (Self, bool) {
        let mut out = [0u64; 4];
        let mut borrow = 0u128;
        for (i, slot) in out.iter_mut().enumerate() {
            let lhs = u128::from(self.0[i]);
            let rhs = u128::from(other.0[i]) + borrow;
            if lhs >= rhs {
                *slot = (lhs - rhs) as u64;
                borrow = 0;
            } else {
                *slot = ((1u128 << 64) + lhs - rhs) as u64;
                borrow = 1;
            }
        }
        (Self(out), borrow != 0)
    }

    fn bit(self, idx: usize) -> bool {
        ((self.0[idx / 64] >> (idx % 64)) & 1) != 0
    }

    fn add_mod(self, other: Self, m: Self) -> Self {
        let (sum, carry) = self.adc(other);
        if carry || sum.cmp_val(m) != std::cmp::Ordering::Less {
            sum.sbb(m).0
        } else {
            sum
        }
    }

    fn sub_mod(self, other: Self, m: Self) -> Self {
        let (diff, borrow) = self.sbb(other);
        if borrow {
            diff.adc(m).0
        } else {
            diff
        }
    }

    fn mul_mod(self, other: Self, m: Self) -> Self {
        let mut res = Self::ZERO;
        let mut cur = if self.cmp_val(m) != std::cmp::Ordering::Less {
            self.sbb(m).0
        } else {
            self
        };
        for i in 0..256 {
            if other.bit(i) {
                res = res.add_mod(cur, m);
            }
            cur = cur.add_mod(cur, m);
        }
        res
    }

    fn pow_mod(self, exp: Self, m: Self) -> Self {
        let mut res = Self::ONE;
        let mut base = self;
        for i in 0..256 {
            if exp.bit(i) {
                res = res.mul_mod(base, m);
            }
            base = base.mul_mod(base, m);
        }
        res
    }

    fn inv_mod(self, m: Self) -> Self {
        let exp = m.sbb(Self([2, 0, 0, 0])).0;
        self.pow_mod(exp, m)
    }
}

#[derive(Debug, Clone, Copy)]
struct JacPoint {
    x: U256,
    y: U256,
    z: U256,
}

impl JacPoint {
    const INFINITY: Self = Self {
        x: U256::ZERO,
        y: U256::ONE,
        z: U256::ZERO,
    };

    fn from_affine(x: U256, y: U256) -> Self {
        Self { x, y, z: U256::ONE }
    }

    fn double(self) -> Self {
        if self.z.is_zero() || self.y.is_zero() {
            return Self::INFINITY;
        }
        let p = P256_P;
        let delta = self.z.mul_mod(self.z, p);
        let gamma = self.y.mul_mod(self.y, p);
        let beta = self.x.mul_mod(gamma, p);
        let x_minus = self.x.sub_mod(delta, p);
        let x_plus = self.x.add_mod(delta, p);
        let prod = x_minus.mul_mod(x_plus, p);
        let alpha = prod.add_mod(prod, p).add_mod(prod, p);
        let beta2 = beta.add_mod(beta, p);
        let beta4 = beta2.add_mod(beta2, p);
        let beta8 = beta4.add_mod(beta4, p);
        let x3 = alpha.mul_mod(alpha, p).sub_mod(beta8, p);
        let yz = self.y.add_mod(self.z, p);
        let z3 = yz.mul_mod(yz, p).sub_mod(gamma, p).sub_mod(delta, p);
        let gamma_sq = gamma.mul_mod(gamma, p);
        let g2 = gamma_sq.add_mod(gamma_sq, p);
        let g4 = g2.add_mod(g2, p);
        let g8 = g4.add_mod(g4, p);
        let y3 = alpha.mul_mod(beta4.sub_mod(x3, p), p).sub_mod(g8, p);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn add(self, other: Self) -> Self {
        if self.z.is_zero() {
            return other;
        }
        if other.z.is_zero() {
            return self;
        }
        let p = P256_P;
        let z1z1 = self.z.mul_mod(self.z, p);
        let z2z2 = other.z.mul_mod(other.z, p);
        let u1 = self.x.mul_mod(z2z2, p);
        let u2 = other.x.mul_mod(z1z1, p);
        let s1 = self.y.mul_mod(other.z, p).mul_mod(z2z2, p);
        let s2 = other.y.mul_mod(self.z, p).mul_mod(z1z1, p);
        if u1 == u2 {
            return if s1 == s2 {
                self.double()
            } else {
                Self::INFINITY
            };
        }
        let h = u2.sub_mod(u1, p);
        let two_h = h.add_mod(h, p);
        let i = two_h.mul_mod(two_h, p);
        let j = h.mul_mod(i, p);
        let s_diff = s2.sub_mod(s1, p);
        let r = s_diff.add_mod(s_diff, p);
        let v = u1.mul_mod(i, p);
        let x3 = r.mul_mod(r, p).sub_mod(j, p).sub_mod(v.add_mod(v, p), p);
        let s1j = s1.mul_mod(j, p);
        let y3 = r
            .mul_mod(v.sub_mod(x3, p), p)
            .sub_mod(s1j.add_mod(s1j, p), p);
        let z1z2 = self.z.add_mod(other.z, p);
        let z3 = z1z2
            .mul_mod(z1z2, p)
            .sub_mod(z1z1, p)
            .sub_mod(z2z2, p)
            .mul_mod(h, p);
        Self {
            x: x3,
            y: y3,
            z: z3,
        }
    }

    fn scalar_mul(self, k: U256) -> Self {
        let mut res = Self::INFINITY;
        let mut cur = self;
        for i in 0..256 {
            if k.bit(i) {
                res = res.add(cur);
            }
            cur = cur.double();
        }
        res
    }

    fn to_affine(self) -> Option<(U256, U256)> {
        if self.z.is_zero() {
            return None;
        }
        let p = P256_P;
        let z_inv = self.z.inv_mod(p);
        let z_inv2 = z_inv.mul_mod(z_inv, p);
        let z_inv3 = z_inv2.mul_mod(z_inv, p);
        Some((self.x.mul_mod(z_inv2, p), self.y.mul_mod(z_inv3, p)))
    }
}

#[derive(Debug, Clone)]
struct DpopKey {
    x: String,
    y: String,
    d: String,
    d_scalar: U256,
}

impl DpopKey {
    fn generate() -> Result<Self, String> {
        let g = JacPoint::from_affine(P256_GX, P256_GY);
        for _ in 0..16 {
            let mut bytes = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
            let d = U256::from_be_bytes(&bytes);
            if d.is_zero() || d.cmp_val(P256_N) != std::cmp::Ordering::Less {
                continue;
            }
            let Some((x, y)) = g.scalar_mul(d).to_affine() else {
                continue;
            };
            let b64 =
                |u: U256| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(u.to_be_bytes());
            return Ok(Self {
                x: b64(x),
                y: b64(y),
                d: b64(d),
                d_scalar: d,
            });
        }
        Err("Failed to generate P-256 DPoP key".to_string())
    }

    fn to_jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x,
            "y": self.y,
            "d": self.d,
        })
    }

    fn sign_dpop_proof(
        &self,
        url_str: &str,
        jti: &str,
        iat: i64,
        nonce: Option<&str>,
    ) -> Result<String, String> {
        let target = url::Url::parse(url_str).map_err(|e| e.to_string())?;
        let origin = target.origin().ascii_serialization();
        let htu = format!("{origin}{}", target.path());

        let header = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {
                "kty": "EC",
                "crv": "P-256",
                "x": self.x,
                "y": self.y,
            }
        });
        let mut claims = Map::new();
        claims.insert("jti".into(), json!(jti));
        claims.insert("htm".into(), json!("POST"));
        claims.insert("htu".into(), json!(htu));
        claims.insert("iat".into(), json!(iat));
        if let Some(n) = nonce.filter(|s| !s.is_empty()) {
            claims.insert("nonce".into(), json!(n));
        }

        let b64_hdr =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(header.to_string().as_bytes());
        let b64_claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(Value::Object(claims).to_string().as_bytes());
        let signing_input = format!("{b64_hdr}.{b64_claims}");
        let digest: [u8; 32] = Sha256::digest(signing_input.as_bytes()).into();
        let z = U256::from_be_bytes(&digest);
        let z_mod_n = if z.cmp_val(P256_N) != std::cmp::Ordering::Less {
            z.sbb(P256_N).0
        } else {
            z
        };

        let g = JacPoint::from_affine(P256_GX, P256_GY);
        for _ in 0..32 {
            let mut kb = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut kb);
            let k = U256::from_be_bytes(&kb);
            if k.is_zero() || k.cmp_val(P256_N) != std::cmp::Ordering::Less {
                continue;
            }
            let Some((rx, _)) = g.scalar_mul(k).to_affine() else {
                continue;
            };
            let r = if rx.cmp_val(P256_N) != std::cmp::Ordering::Less {
                rx.sbb(P256_N).0
            } else {
                rx
            };
            if r.is_zero() {
                continue;
            }
            let k_inv = k.inv_mod(P256_N);
            let rd = r.mul_mod(self.d_scalar, P256_N);
            let s = k_inv.mul_mod(z_mod_n.add_mod(rd, P256_N), P256_N);
            if s.is_zero() {
                continue;
            }
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(&r.to_be_bytes());
            sig[32..].copy_from_slice(&s.to_be_bytes());
            let b64_sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(sig);
            return Ok(format!("{signing_input}.{b64_sig}"));
        }
        Err("Failed to sign ES256 DPoP proof".to_string())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Zed Native-App RSA-2048 Helper (`open-sse/shared/zedAuth.js`)
// Uses `openssl` CLI (cross-platform) with Windows PowerShell .NET RSA fallback.
// ─────────────────────────────────────────────────────────────────────────────

async fn zed_generate_rsa_pkcs1() -> Result<(Vec<u8>, String), String> {
    // Try openssl first (Linux, macOS, Windows with Git/OpenSSL in PATH)
    let openssl_try = tokio::time::timeout(Duration::from_secs(15), async {
        let gen = tokio::process::Command::new("openssl")
            .args(["genrsa", "2048"])
            .output()
            .await
            .ok()?;
        if !gen.status.success() {
            return None;
        }
        let priv_pem = String::from_utf8(gen.stdout).ok()?;
        let mut child = tokio::process::Command::new("openssl")
            .args(["rsa", "-RSAPublicKey_out", "-outform", "DER"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(priv_pem.as_bytes()).await;
        }
        let out = child.wait_with_output().await.ok()?;
        if !out.status.success() || out.stdout.is_empty() {
            return None;
        }
        Some((out.stdout, priv_pem))
    })
    .await;

    if let Ok(Some(pair)) = openssl_try {
        return Ok(pair);
    }

    if cfg!(windows) {
        let script = r#"
$ErrorActionPreference = 'Stop'
$rsa = [System.Security.Cryptography.RSA]::Create(2048)
$pub = [Convert]::ToBase64String($rsa.ExportRSAPublicKey())
$priv = [Convert]::ToBase64String($rsa.ExportRSAPrivateKey())
Write-Output ($pub + "`n" + $priv)
"#;
        let out = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", script])
                .output(),
        )
        .await
        .map_err(|_| "Zed RSA key generation timed out".to_string())?
        .map_err(|e| format!("Zed RSA key generation failed: {e}"))?;
        if out.status.success() {
            let txt = String::from_utf8_lossy(&out.stdout);
            let txt = txt.strip_prefix('\u{feff}').unwrap_or(&txt).trim();
            if let Some((pub_b64, priv_b64)) = txt.split_once('\n') {
                let pub_der = base64::engine::general_purpose::STANDARD
                    .decode(pub_b64.trim())
                    .map_err(|e| e.to_string())?;
                let pem = format!(
                    "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n",
                    priv_b64.trim()
                );
                return Ok((pub_der, pem));
            }
        }
    }

    Err("Zed RSA-2048 keypair generation requires openssl (or .NET RSA on Windows)".to_string())
}

async fn zed_decrypt_rsa_token(encrypted_b64url: &str, verifier: &str) -> Result<String, String> {
    let Some(b64_pem) = verifier.strip_prefix(ZED_PRIVATE_KEY_PREFIX) else {
        return Err("Missing Zed private key verifier; restart the login flow".to_string());
    };
    let pem_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b64_pem)
        .or_else(|_| {
            let s = b64_pem.replace('-', "+").replace('_', "/");
            let pad = (4 - (s.len() % 4)) % 4;
            base64::engine::general_purpose::STANDARD.decode(format!("{s}{}", "=".repeat(pad)))
        })
        .map_err(|e| format!("Invalid Zed private key verifier: {e}"))?;
    let pem = String::from_utf8(pem_bytes).map_err(|e| e.to_string())?;

    let ciphertext = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encrypted_b64url)
        .or_else(|_| {
            let s = encrypted_b64url.replace('-', "+").replace('_', "/");
            let pad = (4 - (s.len() % 4)) % 4;
            base64::engine::general_purpose::STANDARD.decode(format!("{s}{}", "=".repeat(pad)))
        })
        .map_err(|e| format!("Failed to decrypt Zed access token: {e}"))?;

    // Write temporary private key file for openssl (deleted immediately)
    let mut rnd = [0u8; 8];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
    let key_file = std::env::temp_dir().join(format!(
        "9r-zed-key-{}-{}.pem",
        std::process::id(),
        hex::encode(rnd)
    ));
    let _ = tokio::fs::write(&key_file, pem.as_bytes()).await;

    let run_openssl = |args: &[&str]| {
        let ct = ciphertext.clone();
        let kf = key_file.clone();
        let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        async move {
            let mut cmd = tokio::process::Command::new("openssl");
            cmd.arg("pkeyutl")
                .arg("-decrypt")
                .arg("-inkey")
                .arg(&kf)
                .args(&owned_args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = cmd.spawn().ok()?;
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(&ct).await;
            }
            let out = child.wait_with_output().await.ok()?;
            if out.status.success() {
                String::from_utf8(out.stdout).ok()
            } else {
                None
            }
        }
    };

    // Try OAEP-SHA256 first, then PKCS1 v1.5 (with printable-ASCII >=16 sanity guard)
    let oaep = tokio::time::timeout(
        Duration::from_secs(10),
        run_openssl(&[
            "-pkeyopt",
            "rsa_padding_mode:oaep",
            "-pkeyopt",
            "rsa_oaep_md:sha256",
        ]),
    )
    .await
    .ok()
    .flatten();
    if let Some(plain) = oaep {
        let _ = tokio::fs::remove_file(&key_file).await;
        return Ok(plain);
    }

    let pkcs1 = tokio::time::timeout(
        Duration::from_secs(10),
        run_openssl(&["-pkeyopt", "rsa_padding_mode:pkcs1"]),
    )
    .await
    .ok()
    .flatten();
    let _ = tokio::fs::remove_file(&key_file).await;
    if let Some(plain) = pkcs1 {
        let looks_token = plain.len() >= 16
            && plain
                .bytes()
                .all(|b| matches!(b, 0x20..=0x7e | b'\r' | b'\n' | b'\t'));
        if looks_token {
            return Ok(plain);
        }
    }

    if cfg!(windows) {
        let priv_body: String = pem
            .lines()
            .filter(|l| !l.starts_with("-----"))
            .collect::<Vec<_>>()
            .join("");
        let ct_b64 = base64::engine::general_purpose::STANDARD.encode(&ciphertext);
        let script = format!(
            r#"$ErrorActionPreference = 'Stop'
$rsa = [System.Security.Cryptography.RSA]::Create()
$read = 0
$rsa.ImportRSAPrivateKey([Convert]::FromBase64String('{priv_body}'), [ref]$read)
$ct = [Convert]::FromBase64String('{ct_b64}')
try {{
  $pt = $rsa.Decrypt($ct, [System.Security.Cryptography.RSAEncryptionPadding]::OaepSHA256)
}} catch {{
  $pt = $rsa.Decrypt($ct, [System.Security.Cryptography.RSAEncryptionPadding]::Pkcs1)
}}
[Convert]::ToBase64String($pt)"#
        );
        if let Ok(Ok(out)) = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .output(),
        )
        .await
        {
            if out.status.success() {
                let b64_pt = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if let Ok(pt_bytes) = base64::engine::general_purpose::STANDARD.decode(b64_pt) {
                    if let Ok(plain) = String::from_utf8(pt_bytes) {
                        return Ok(plain);
                    }
                }
            }
        }
    }

    Err("Failed to decrypt Zed access token".to_string())
}

// ─────────────────────────────────────────────────────────────────────────────
// Session Stores & Loopback Callback Proxies (`src/lib/oauth/utils/server.js`)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct ProxySession {
    state: String,
    code_verifier: String,
    redirect_uri: String,
    nonce: Option<String>,
    system_id: Option<String>,
    reconnect_connection_id: Option<String>,
    status: String,
    connection_id: Option<String>,
    email: Option<String>,
    error: Option<String>,
    retried: bool,
    created_at: Instant,
    // Xiaomi MiMo fields
    xiaomi_priv_key: Option<[u8; 32]>,
    xiaomi_result: Option<Value>,
}

struct ProxyServerHandle {
    port: u16,
    callback_url: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

static CODEX_SESSIONS: LazyLock<Mutex<HashMap<String, ProxySession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static XAI_SESSIONS: LazyLock<Mutex<HashMap<String, ProxySession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static CHATGPT_SESSIONS: LazyLock<Mutex<HashMap<String, ProxySession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GOOGLE_AI_PLAN_SESSIONS: LazyLock<Mutex<HashMap<String, ProxySession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static XIAOMI_SESSIONS: LazyLock<Mutex<HashMap<String, ProxySession>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static TRAE_SESSION: LazyLock<Mutex<Option<ProxySession>>> = LazyLock::new(|| Mutex::new(None));
static WINDSURF_SESSION: LazyLock<Mutex<Option<ProxySession>>> = LazyLock::new(|| Mutex::new(None));
static ZED_SESSION: LazyLock<Mutex<Option<ProxySession>>> = LazyLock::new(|| Mutex::new(None));

static RUNNING_PROXIES: LazyLock<Mutex<HashMap<String, ProxyServerHandle>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Retained ChatGPT issued client id (`oaiapp_...`)
static CHATGPT_ISSUED_CLIENT_ID: LazyLock<Mutex<String>> =
    LazyLock::new(|| Mutex::new(String::new()));
// Cached xAI OIDC discovery endpoints
static XAI_DISCOVERY_CACHE: LazyLock<Mutex<Option<(String, String)>>> =
    LazyLock::new(|| Mutex::new(None));
// Google AI Ultra nonces keyed by state + reconsent state + clock offset
static GOOGLE_AI_PLAN_NONCES: LazyLock<Mutex<HashMap<String, (String, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GOOGLE_AI_PLAN_RECONSENT: LazyLock<Mutex<(bool, Option<String>)>> =
    LazyLock::new(|| Mutex::new((false, None)));
static GOOGLE_AI_PLAN_CLOCK_OFFSET_S: LazyLock<Mutex<i64>> = LazyLock::new(|| Mutex::new(0));

fn remember_chatgpt_client_id(cid: &str) -> String {
    if CHATGPT_CLIENT_ID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(cid))
    {
        if let Ok(mut g) = CHATGPT_ISSUED_CLIENT_ID.lock() {
            *g = cid.to_string();
        }
    }
    get_chatgpt_client_id()
}

fn get_chatgpt_client_id() -> String {
    CHATGPT_ISSUED_CLIENT_ID
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

async fn saved_chatgpt_client_id(state: &AppState) -> String {
    let Ok(conns) = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some("chatgpt".into()),
            is_active: None,
        })
        .await
    else {
        return String::new();
    };
    for c in conns {
        let psd = c.provider_specific_data();
        if let Some(cid) = psd.get("clientId").and_then(Value::as_str) {
            if CHATGPT_CLIENT_ID_RE
                .as_ref()
                .is_some_and(|re| re.is_match(cid))
            {
                return cid.to_string();
            }
        }
    }
    String::new()
}

fn is_loopback_origin(origin: Option<&str>) -> bool {
    let Some(orig) = origin.filter(|s| !s.is_empty()) else {
        return true;
    };
    LOOPBACK_ORIGIN_RE
        .as_ref()
        .is_some_and(|re| re.is_match(orig))
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn render_result_page(success: bool, message: &str) -> String {
    let color = if success { "#22c55e" } else { "#ef4444" };
    let icon = if success { "&#10003;" } else { "&#10007;" };
    let title = if success {
        "Authentication Successful"
    } else {
        "Authentication Failed"
    };
    let safe_msg = escape_html(message);
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>{title}</title>\
<style>body{{font-family:system-ui;display:flex;justify-content:center;align-items:center;height:100vh;margin:0;background:#f5f5f5}}\
.c{{text-align:center;padding:2rem;background:#fff;border-radius:8px;box-shadow:0 2px 10px rgba(0,0,0,.1)}}\
.i{{color:{color};font-size:3rem}}h1{{margin:1rem 0}}p{{color:#666}}</style>\
</head><body><div class=\"c\"><div class=\"i\">{icon}</div><h1>{title}</h1><p>{safe_msg}</p>\
<p>Closing in <span id=\"cd\">3</span>s...</p>\
<script>let n=3;const c=document.getElementById(\"cd\");const t=setInterval(()=>{{n--;c.textContent=n;if(n<=0){{clearInterval(t);window.close();}}}},1000);</script>\
</div></body></html>"
    )
}

async fn write_http_response(
    stream: &mut tokio::net::TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    extra_header: Option<(&str, &str)>,
    body: &str,
) {
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some((k, v)) = extra_header {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
}

struct ParsedCallbackReq {
    path: String,
    query_str: String,
    params: HashMap<String, String>,
    origin: Option<String>,
}

fn parse_raw_http_request(buf: &[u8]) -> ParsedCallbackReq {
    let text = String::from_utf8_lossy(buf);
    let mut lines = text.lines();
    let req_line = lines.next().unwrap_or("");
    let raw_target = req_line.split_whitespace().nth(1).unwrap_or("/");
    let (path, query_str) = match raw_target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (raw_target.to_string(), String::new()),
    };
    let params: HashMap<String, String> = url::form_urlencoded::parse(query_str.as_bytes())
        .into_owned()
        .collect();
    let mut origin = None;
    for line in lines {
        if line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("origin") {
                origin = Some(v.trim().to_string());
            }
        }
    }
    ParsedCallbackReq {
        path,
        query_str,
        params,
        origin,
    }
}

fn stop_proxy(provider: &str) {
    if let Ok(mut guard) = RUNNING_PROXIES.lock() {
        if let Some(mut handle) = guard.remove(provider) {
            if let Some(tx) = handle.shutdown_tx.take() {
                let _ = tx.send(());
            }
        }
    }
    if provider == "xiaomi-mimo" {
        if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
            g.clear();
        }
    }
}

fn get_running_proxy_info(provider: &str) -> Option<(u16, String)> {
    RUNNING_PROXIES
        .lock()
        .ok()
        .and_then(|g| g.get(provider).map(|p| (p.port, p.callback_url.clone())))
}

async fn start_provider_proxy(
    state: AppState,
    provider: &str,
    preferred_port: Option<u16>,
    fixed_port: bool,
    app_port: Option<u16>,
) -> Value {
    if let Some((port, callback_url)) = get_running_proxy_info(provider) {
        return match provider {
            "codex" | "xai" | "chatgpt" => json!({ "success": true }),
            _ => json!({ "success": true, "port": port, "callbackUrl": callback_url }),
        };
    }

    let bind_port = preferred_port.unwrap_or(0);
    let listener = match TcpListener::bind(("127.0.0.1", bind_port)).await {
        Ok(l) => l,
        Err(e) => {
            if fixed_port {
                let reason = if e.kind() == std::io::ErrorKind::AddrInUse {
                    "port_busy".to_string()
                } else {
                    e.to_string()
                };
                return json!({ "success": false, "reason": reason });
            }
            match TcpListener::bind(("127.0.0.1", 0)).await {
                Ok(l) => l,
                Err(e2) => return json!({ "success": false, "reason": e2.to_string() }),
            }
        }
    };

    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(e) => return json!({ "success": false, "reason": e.to_string() }),
    };

    let callback_path = match provider {
        "codex" | "chatgpt" => "/auth/callback",
        "windsurf" => WINDSURF_CALLBACK_PATH,
        "zed" | "xiaomi-mimo" => "/",
        "google-ai-plan" => GOOGLE_AI_PLAN_CALLBACK_PATH,
        _ => "/callback",
    };
    let callback_url = format!("http://127.0.0.1:{port}{callback_path}");
    let timeout_secs = match provider {
        "trae" | "windsurf" | "zed" | "google-ai-plan" => 600,
        _ => 300,
    };

    let (tx, mut rx) = oneshot::channel::<()>();
    let prov = provider.to_string();

    if let Ok(mut guard) = RUNNING_PROXIES.lock() {
        guard.insert(
            prov.clone(),
            ProxyServerHandle {
                port,
                callback_url: callback_url.clone(),
                shutdown_tx: Some(tx),
            },
        );
    }

    tokio::spawn(async move {
        let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut rx => break,
                _ = &mut deadline => {
                    stop_proxy(&prov);
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let mut buf = [0u8; 8192];
                    let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(0);
                    let req = parse_raw_http_request(&buf[..n]);
                    let stop_after =
                        handle_proxy_callback(&state, &prov, app_port, &req, &mut stream).await;
                    if stop_after {
                        stop_proxy(&prov);
                        break;
                    }
                }
            }
        }
    });

    match provider {
        "codex" | "xai" => json!({ "success": true }),
        "chatgpt" => json!({ "success": true, "callbackUrl": callback_url }),
        _ => json!({ "success": true, "port": port, "callbackUrl": callback_url }),
    }
}

async fn handle_proxy_callback(
    state: &AppState,
    provider: &str,
    app_port: Option<u16>,
    req: &ParsedCallbackReq,
    stream: &mut tokio::net::TcpStream,
) -> bool {
    let path = req.path.as_str();
    let query_str = req.query_str.as_str();
    let params = &req.params;
    let origin = req.origin.as_deref();
    match provider {
        "codex" | "xai" => {
            if path != "/callback" && path != "/auth/callback" {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let st = params.get("state").cloned().unwrap_or_default();
            let store = if provider == "xai" {
                &XAI_SESSIONS
            } else {
                &CODEX_SESSIONS
            };
            let session = store.lock().ok().and_then(|g| g.get(&st).cloned());
            if let Some(sess) = session {
                let outcome: Result<(String, Option<String>), String> = async {
                    if let Some(err) = params.get("error").filter(|s| !s.is_empty()) {
                        let desc = params
                            .get("error_description")
                            .filter(|s| !s.is_empty())
                            .unwrap_or(err);
                        return Err(desc.clone());
                    }
                    let code = params
                        .get("code")
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| "No authorization code received".to_string())?;
                    let tok_data = exchange_tokens(
                        state,
                        provider,
                        code,
                        &sess.redirect_uri,
                        &sess.code_verifier,
                        &st,
                        &Map::new(),
                    )
                    .await?;
                    let conn = persist_oauth_connection(state, provider, tok_data, None, "oauth")
                        .await
                        .map_err(|(_, e)| e)?;
                    Ok((conn.id, conn.email))
                }
                .await;
                match outcome {
                    Ok((cid, email)) => {
                        if let Ok(mut g) = store.lock() {
                            if let Some(e) = g.get_mut(&st) {
                                e.status = "done".into();
                                e.connection_id = Some(cid);
                                e.email = email;
                            }
                        }
                        let html = render_result_page(true, "You can close this window.");
                        write_http_response(
                            stream,
                            200,
                            "OK",
                            "text/html; charset=utf-8",
                            None,
                            &html,
                        )
                        .await;
                    }
                    Err(err) => {
                        if let Ok(mut g) = store.lock() {
                            if let Some(e) = g.get_mut(&st) {
                                e.status = "error".into();
                                e.error = Some(err.clone());
                            }
                        }
                        let html = render_result_page(false, &err);
                        write_http_response(
                            stream,
                            200,
                            "OK",
                            "text/html; charset=utf-8",
                            None,
                            &html,
                        )
                        .await;
                    }
                }
                return true;
            }
            // Mode B legacy fallback redirect
            let target_port = app_port.unwrap_or(20128);
            let q_suffix = if query_str.is_empty() {
                String::new()
            } else {
                format!("?{query_str}")
            };
            let loc = format!("http://localhost:{target_port}/callback{q_suffix}");
            write_http_response(
                stream,
                302,
                "Found",
                "text/plain",
                Some(("Location", &loc)),
                "",
            )
            .await;
            true
        }
        "trae" => {
            if path != "/callback" && path != "/auth/callback" {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let session = TRAE_SESSION.lock().ok().and_then(|g| g.clone());
            let Some(sess) = session else {
                let html = render_result_page(false, "No active Trae login session");
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            };
            if !is_loopback_origin(origin) {
                let html = render_result_page(false, "Cross-origin callback rejected");
                write_http_response(
                    stream,
                    403,
                    "Forbidden",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            }
            if let Some(cb_st) = params.get("state").filter(|s| !s.is_empty()) {
                if !sess.state.is_empty() && cb_st != &sess.state {
                    if let Ok(mut g) = TRAE_SESSION.lock() {
                        if let Some(s) = g.as_mut() {
                            s.status = "error".into();
                            s.error = Some("Trae callback state mismatch".into());
                        }
                    }
                    let html = render_result_page(false, "Trae callback state mismatch");
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    return true;
                }
            }
            let raw_cb = format!("{path}?{query_str}");
            match exchange_tokens(state, "trae", &raw_cb, "", "", &sess.state, &Map::new()).await {
                Ok(tok_data) => {
                    match persist_oauth_connection(state, "trae", tok_data, None, "oauth").await {
                        Ok(conn) => {
                            if let Ok(mut g) = TRAE_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "done".into();
                                    s.connection_id = Some(conn.id);
                                    s.email = conn.email;
                                }
                            }
                            let html = render_result_page(true, "You can close this window.");
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                        }
                        Err((_, e)) => {
                            if let Ok(mut g) = TRAE_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "error".into();
                                    s.error = Some(e.clone());
                                }
                            }
                            let html = render_result_page(false, &e);
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = TRAE_SESSION.lock() {
                        if let Some(s) = g.as_mut() {
                            s.status = "error".into();
                            s.error = Some(e.clone());
                        }
                    }
                    let html = render_result_page(false, &e);
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                }
            }
            true
        }
        "windsurf" => {
            if path != WINDSURF_CALLBACK_PATH {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let session = WINDSURF_SESSION.lock().ok().and_then(|g| g.clone());
            let Some(sess) = session else {
                let html = render_result_page(false, "No active Windsurf login session");
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            };
            if !is_loopback_origin(origin) {
                let html = render_result_page(false, "Cross-origin callback rejected");
                write_http_response(
                    stream,
                    403,
                    "Forbidden",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            }
            let cb_st = params.get("state").map(String::as_str).unwrap_or("");
            if cb_st.is_empty() || sess.state.is_empty() || cb_st != sess.state {
                if let Ok(mut g) = WINDSURF_SESSION.lock() {
                    if let Some(s) = g.as_mut() {
                        s.status = "error".into();
                        s.error = Some("Windsurf callback state mismatch".into());
                    }
                }
                let html = render_result_page(false, "Windsurf callback state mismatch");
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return true;
            }
            let raw_cb = format!("{path}?{query_str}");
            match exchange_tokens(state, "windsurf", &raw_cb, "", "", &sess.state, &Map::new())
                .await
            {
                Ok(tok_data) => {
                    match persist_oauth_connection(state, "windsurf", tok_data, None, "api_key")
                        .await
                    {
                        Ok(conn) => {
                            if let Ok(mut g) = WINDSURF_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "done".into();
                                    s.connection_id = Some(conn.id);
                                    s.email = conn.email;
                                }
                            }
                            let html = render_result_page(true, "You can close this window.");
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                        }
                        Err((_, e)) => {
                            if let Ok(mut g) = WINDSURF_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "error".into();
                                    s.error = Some(e.clone());
                                }
                            }
                            let html = render_result_page(false, &e);
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = WINDSURF_SESSION.lock() {
                        if let Some(s) = g.as_mut() {
                            s.status = "error".into();
                            s.error = Some(e.clone());
                        }
                    }
                    let html = render_result_page(false, &e);
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                }
            }
            true
        }
        "zed" => {
            if path != "/" && path != "/callback" {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let session = ZED_SESSION.lock().ok().and_then(|g| g.clone());
            let Some(sess) = session else {
                let html = render_result_page(false, "No active Zed login session");
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            };
            if !is_loopback_origin(origin) {
                let html = render_result_page(false, "Cross-origin callback rejected");
                write_http_response(
                    stream,
                    403,
                    "Forbidden",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            }
            let has_zed_params = ["user_id", "userId", "access_token", "accessToken", "token"]
                .iter()
                .any(|k| params.contains_key(*k));
            if !has_zed_params {
                let html = render_result_page(
                    false,
                    "Waiting for Zed sign-in — this request carried no login data.",
                );
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            }
            let raw_cb = if query_str.is_empty() {
                path.to_string()
            } else {
                format!("{path}?{query_str}")
            };
            let mut meta = Map::new();
            if let Some(sid) = &sess.system_id {
                meta.insert("systemId".into(), json!(sid));
            }
            match exchange_tokens(
                state,
                "zed",
                &raw_cb,
                "",
                &sess.code_verifier,
                &sess.state,
                &meta,
            )
            .await
            {
                Ok(tok_data) => {
                    match persist_oauth_connection(state, "zed", tok_data, None, "oauth").await {
                        Ok(conn) => {
                            if let Ok(mut g) = ZED_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "done".into();
                                    s.connection_id = Some(conn.id);
                                    s.email = conn.email;
                                }
                            }
                            let html = render_result_page(true, "You can close this window.");
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                            true
                        }
                        Err((_, e)) => {
                            if let Ok(mut g) = ZED_SESSION.lock() {
                                if let Some(s) = g.as_mut() {
                                    s.status = "error".into();
                                    s.error = Some(e.clone());
                                }
                            }
                            let html = render_result_page(false, &e);
                            write_http_response(
                                stream,
                                200,
                                "OK",
                                "text/html; charset=utf-8",
                                None,
                                &html,
                            )
                            .await;
                            false
                        }
                    }
                }
                Err(e) => {
                    if let Ok(mut g) = ZED_SESSION.lock() {
                        if let Some(s) = g.as_mut() {
                            s.status = "error".into();
                            s.error = Some(e.clone());
                        }
                    }
                    let html = render_result_page(false, &e);
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    false
                }
            }
        }
        "xiaomi-mimo" => {
            if !is_loopback_origin(origin) {
                write_http_response(stream, 403, "Forbidden", "text/plain", None, "Forbidden")
                    .await;
                return false;
            }
            let Some(u) = params.get("u").filter(|s| !s.is_empty()) else {
                let html = render_result_page(false, "Missing encrypted payload (u parameter).");
                write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            };
            let pending: Vec<(String, [u8; 32])> = XIAOMI_SESSIONS
                .lock()
                .ok()
                .map(|g| {
                    g.iter()
                        .filter(|(_, s)| s.status == "pending")
                        .filter_map(|(k, s)| s.xiaomi_priv_key.map(|pk| (k.clone(), pk)))
                        .collect()
                })
                .unwrap_or_default();
            if pending.is_empty() {
                let html = render_result_page(
                    false,
                    "No active OAuth session. Please restart the login flow.",
                );
                write_http_response(
                    stream,
                    500,
                    "Internal Server Error",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            }
            let mut matched: Option<(String, Value)> = None;
            for (st_key, pk) in &pending {
                if let Ok(dec) = xiaomi_mimo_decrypt_callback(pk, u) {
                    matched = Some((st_key.clone(), dec));
                    break;
                }
            }
            match matched {
                Some((st_key, dec)) => {
                    let sk = dec.get("sk").and_then(Value::as_str).unwrap_or("");
                    if sk.is_empty() {
                        let msg = "Decrypted payload missing sk (API key)";
                        if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                            for (k, _) in &pending {
                                if let Some(s) = g.get_mut(k) {
                                    s.status = "error".into();
                                    s.error = Some(msg.into());
                                }
                            }
                        }
                        let html = render_result_page(false, &format!("Decryption failed: {msg}"));
                        write_http_response(
                            stream,
                            400,
                            "Bad Request",
                            "text/html; charset=utf-8",
                            None,
                            &html,
                        )
                        .await;
                        return false;
                    }
                    let uid = dec.get("uid").cloned().unwrap_or(Value::Null);
                    let url = dec
                        .get("url")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(XIAOMI_DEFAULT_BASE_URL);
                    if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                        if let Some(s) = g.get_mut(&st_key) {
                            s.status = "done".into();
                            s.xiaomi_result = Some(json!({
                                "uid": uid,
                                "accessToken": sk,
                                "baseUrl": url,
                            }));
                        }
                    }
                    let html =
                        render_result_page(true, "Xiaomi account linked. You can close this tab.");
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    false
                }
                None => {
                    let msg = "Could not decrypt with any pending session key";
                    if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                        for (k, _) in &pending {
                            if let Some(s) = g.get_mut(k) {
                                s.status = "error".into();
                                s.error = Some(msg.into());
                            }
                        }
                    }
                    let html = render_result_page(false, &format!("Decryption failed: {msg}"));
                    write_http_response(
                        stream,
                        400,
                        "Bad Request",
                        "text/html; charset=utf-8",
                        None,
                        &html,
                    )
                    .await;
                    false
                }
            }
        }
        "google-ai-plan" => {
            if path != GOOGLE_AI_PLAN_CALLBACK_PATH && path != "/callback" {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let st = params.get("state").cloned().unwrap_or_default();
            let session = GOOGLE_AI_PLAN_SESSIONS
                .lock()
                .ok()
                .and_then(|g| g.get(&st).cloned());
            let Some(sess) = session else {
                let html = render_result_page(
                    false,
                    "No active Google AI Ultra sign-in for this callback. Start the sign-in again.",
                );
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            };
            if !is_loopback_origin(origin) {
                let html = render_result_page(false, "Cross-origin callback rejected");
                write_http_response(
                    stream,
                    403,
                    "Forbidden",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            }
            if sess.status == "done" {
                let html = render_result_page(
                    true,
                    "Sign-in already completed. You can close this window.",
                );
                write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                    .await;
                return false;
            }
            let outcome: Result<(String, Option<String>), String> = async {
                if let Some(err) = params.get("error").filter(|s| !s.is_empty()) {
                    let desc = params
                        .get("error_description")
                        .filter(|s| !s.is_empty())
                        .unwrap_or(err);
                    return Err(desc.clone());
                }
                let code = params
                    .get("code")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "No authorization code received".to_string())?;
                let tok_data = exchange_tokens(
                    state,
                    "google-ai-plan",
                    code,
                    &sess.redirect_uri,
                    &sess.code_verifier,
                    &st,
                    &Map::new(),
                )
                .await?;
                let conn = persist_oauth_connection(
                    state,
                    "google-ai-plan",
                    tok_data,
                    sess.reconnect_connection_id.as_deref(),
                    "oauth",
                )
                .await
                .map_err(|(_, e)| e)?;
                Ok((conn.id, conn.email))
            }
            .await;
            match outcome {
                Ok((cid, email)) => {
                    if let Ok(mut g) = GOOGLE_AI_PLAN_SESSIONS.lock() {
                        if let Some(s) = g.get_mut(&st) {
                            s.status = "done".into();
                            s.connection_id = Some(cid);
                            s.email = email;
                        }
                    }
                    let html = render_result_page(true, "You can close this window.");
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    true
                }
                Err(e) => {
                    if let Ok(mut g) = GOOGLE_AI_PLAN_SESSIONS.lock() {
                        if let Some(s) = g.get_mut(&st) {
                            s.status = "error".into();
                            s.error = Some(e.clone());
                        }
                    }
                    let html = render_result_page(false, &e);
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    false
                }
            }
        }
        "chatgpt" => {
            if path != "/auth/callback" && path != "/callback" {
                write_http_response(stream, 404, "Not Found", "text/plain", None, "Not found")
                    .await;
                return false;
            }
            let st = params.get("state").cloned().unwrap_or_default();
            let cid = params
                .get("client_id")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(get_chatgpt_client_id);
            if !cid.is_empty() {
                remember_chatgpt_client_id(&cid);
            }
            let session = CHATGPT_SESSIONS
                .lock()
                .ok()
                .and_then(|g| g.get(&st).cloned());
            let Some(sess) = session else {
                let html = render_result_page(
                    false,
                    "This sign-in expired or was not started here. Start again.",
                );
                write_http_response(
                    stream,
                    400,
                    "Bad Request",
                    "text/html; charset=utf-8",
                    None,
                    &html,
                )
                .await;
                return false;
            };
            let mut meta = Map::new();
            meta.insert("clientId".into(), json!(cid));
            if let Some(n) = &sess.nonce {
                meta.insert("nonce".into(), json!(n));
            }
            let outcome: Result<(String, Option<String>), (Option<String>, String)> = async {
                if let Some(err) = params.get("error").filter(|s| !s.is_empty()) {
                    let desc = params
                        .get("error_description")
                        .filter(|s| !s.is_empty())
                        .unwrap_or(err);
                    return Err((None, desc.clone()));
                }
                let code = params
                    .get("code")
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| (None, "No authorization code received".to_string()))?;
                let tok_data = exchange_chatgpt_token(
                    state,
                    code,
                    &sess.redirect_uri,
                    &sess.code_verifier,
                    &meta,
                )
                .await?;
                let conn = persist_oauth_connection(
                    state,
                    "chatgpt",
                    tok_data,
                    sess.reconnect_connection_id.as_deref(),
                    "oauth",
                )
                .await
                .map_err(|(_, e)| (None, e))?;
                Ok((conn.id, conn.email))
            }
            .await;

            match outcome {
                Ok((conn_id, email)) => {
                    if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                        if let Some(s) = g.get_mut(&st) {
                            s.status = "done".into();
                            s.connection_id = Some(conn_id);
                            s.email = email;
                        }
                    }
                    let html = render_result_page(true, "You can close this window.");
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    true
                }
                Err((err_code, err_msg)) => {
                    // Retry once on invalid_grant with retained client_id
                    if err_code.as_deref() == Some("invalid_grant")
                        && !sess.retried
                        && !cid.is_empty()
                    {
                        let mut retry_meta = Map::new();
                        retry_meta.insert("clientId".into(), json!(cid));
                        if let Ok(next) =
                            generate_auth_data(state, "chatgpt", &sess.redirect_uri, &retry_meta)
                                .await
                        {
                            if let (Some(auth_url_str), Some(next_verifier), Some(next_nonce)) = (
                                next.get("authUrl").and_then(Value::as_str),
                                next.get("codeVerifier").and_then(Value::as_str),
                                next.get("nonce").and_then(Value::as_str),
                            ) {
                                if let Ok(mut parsed) = url::Url::parse(auth_url_str) {
                                    let pairs: Vec<(String, String)> = parsed
                                        .query_pairs()
                                        .map(|(k, v)| {
                                            if k == "state" {
                                                (k.into_owned(), st.clone())
                                            } else {
                                                (k.into_owned(), v.into_owned())
                                            }
                                        })
                                        .collect();
                                    parsed.query_pairs_mut().clear().extend_pairs(pairs);
                                    if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                                        if let Some(s) = g.get_mut(&st) {
                                            s.code_verifier = next_verifier.to_string();
                                            s.nonce = Some(next_nonce.to_string());
                                            s.retried = true;
                                        }
                                    }
                                    write_http_response(
                                        stream,
                                        302,
                                        "Found",
                                        "text/plain",
                                        Some(("Location", parsed.as_str())),
                                        "",
                                    )
                                    .await;
                                    return false;
                                }
                            }
                        }
                    }
                    if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                        if let Some(s) = g.get_mut(&st) {
                            s.status = "error".into();
                            s.error = Some(err_msg.clone());
                        }
                    }
                    let html = render_result_page(false, &err_msg);
                    write_http_response(stream, 200, "OK", "text/html; charset=utf-8", None, &html)
                        .await;
                    true
                }
            }
        }
        _ => true,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// IDE Detection (`src/lib/oauth/utils/ideDetect.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn detect_ide_installed(provider: &str) -> Value {
    let mut paths: Vec<PathBuf> = Vec::new();
    let bin = match provider {
        "trae" => {
            if cfg!(target_os = "macos") {
                paths.push(PathBuf::from("/Applications/Trae.app"));
            } else if cfg!(windows) {
                if let Ok(local) = std::env::var("LOCALAPPDATA") {
                    paths.push(
                        PathBuf::from(local)
                            .join("Programs")
                            .join("Trae")
                            .join("Trae.exe"),
                    );
                }
                if let Ok(pf) = std::env::var("ProgramFiles") {
                    paths.push(PathBuf::from(pf).join("Trae").join("Trae.exe"));
                }
            } else {
                for p in [
                    "/usr/bin/trae",
                    "/usr/local/bin/trae",
                    "/opt/trae",
                    "/opt/Trae",
                ] {
                    paths.push(PathBuf::from(p));
                }
            }
            "trae"
        }
        "windsurf" => {
            if cfg!(target_os = "macos") {
                paths.push(PathBuf::from("/Applications/Windsurf.app"));
            } else if cfg!(windows) {
                if let Ok(local) = std::env::var("LOCALAPPDATA") {
                    paths.push(
                        PathBuf::from(local)
                            .join("Programs")
                            .join("Windsurf")
                            .join("Windsurf.exe"),
                    );
                }
                if let Ok(pf) = std::env::var("ProgramFiles") {
                    paths.push(PathBuf::from(pf).join("Windsurf").join("Windsurf.exe"));
                }
            } else {
                for p in [
                    "/usr/bin/windsurf",
                    "/usr/local/bin/windsurf",
                    "/opt/windsurf",
                    "/opt/Windsurf",
                ] {
                    paths.push(PathBuf::from(p));
                }
            }
            "windsurf"
        }
        _ => return json!({ "installed": false, "path": Value::Null }),
    };

    for p in paths {
        if tokio::fs::metadata(&p).await.is_ok() {
            return json!({ "installed": true, "path": p.to_string_lossy() });
        }
    }

    let checker = if cfg!(windows) { "where" } else { "which" };
    if let Ok(Ok(out)) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::process::Command::new(checker).arg(bin).output(),
    )
    .await
    {
        if out.status.success() {
            return json!({ "installed": true, "path": bin });
        }
    }

    json!({ "installed": false, "path": Value::Null })
}

// ─────────────────────────────────────────────────────────────────────────────
// MiniMax Code Desktop Auth-Lease Protocol (`open-sse/services/minimaxCodeLease.js`)
// ─────────────────────────────────────────────────────────────────────────────

fn resolve_mcode_data_dir(override_dir: Option<&str>) -> String {
    if let Some(d) = override_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return std::fs::canonicalize(d)
            .unwrap_or_else(|_| PathBuf::from(d))
            .to_string_lossy()
            .to_string();
    }
    if let Ok(env) = std::env::var("MINIMAX_DESKTOP_DATA_DIR") {
        let trimmed = env.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).to_string_lossy().to_string();
        }
    }
    dirs::home_dir()
        .map(|h| h.join(".minimax").to_string_lossy().to_string())
        .unwrap_or_else(|| ".minimax".to_string())
}

fn resolve_mcode_lease_endpoint(
    data_dir: &str,
) -> Result<(String, PathBuf), (&'static str, String)> {
    let p = PathBuf::from(data_dir);
    if !p.is_absolute() {
        return Err((
            "INVALID_REQUEST",
            if cfg!(windows) {
                "dataDir must be an absolute path on Windows.".to_string()
            } else {
                "dataDir must be an absolute path.".to_string()
            },
        ));
    }
    if cfg!(windows) {
        let canonical = data_dir
            .replace('/', "\\")
            .trim_end_matches(&['\\', '/'][..])
            .to_string();
        let digest = hex::encode(Sha256::digest(canonical.to_ascii_lowercase().as_bytes()));
        let short: String = digest.chars().take(16).collect();
        let endpoint = format!(r"\\.\pipe\mcode-auth-lease-{short}");
        let cap_file = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.cap");
        Ok((endpoint, cap_file))
    } else {
        let canonical = data_dir.trim_end_matches(&['/', '\\'][..]).to_string();
        let endpoint = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.sock")
            .to_string_lossy()
            .to_string();
        let cap_file = PathBuf::from(&canonical)
            .join("run")
            .join("mcode-auth-lease-v1.cap");
        Ok((endpoint, cap_file))
    }
}

fn read_mcode_capability(data_dir: &str) -> Result<(String, String), (&'static str, String)> {
    let (endpoint, cap_file) = resolve_mcode_lease_endpoint(data_dir)?;
    let raw = std::fs::read_to_string(&cap_file).map_err(|e| {
        (
            "BROKER_UNAVAILABLE",
            format!(
                "Cannot read capability file {}. Is the MiniMax Code desktop app installed and logged in on this machine? ({e})",
                cap_file.display()
            ),
        )
    })?;
    let cap = raw.trim().to_string();
    if !LEASE_CAP_RE.as_ref().is_some_and(|re| re.is_match(&cap)) {
        return Err((
            "BROKER_UNAVAILABLE",
            "Capability file has unexpected content.".to_string(),
        ));
    }
    Ok((endpoint, cap))
}

async fn send_mcode_lease_request(
    endpoint: &str,
    payload: &Value,
    timeout_ms: u64,
) -> Result<Value, (&'static str, String)> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|e| ("INVALID_REQUEST", format!("Encode error: {e}")))?;
    if bytes.is_empty() || bytes.len() > AUTH_LEASE_MAX_FRAME_BYTES {
        return Err((
            "INVALID_REQUEST",
            "Frame payload out of bounds.".to_string(),
        ));
    }
    let mut frame = Vec::with_capacity(4 + bytes.len());
    frame.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    frame.extend_from_slice(&bytes);

    let ep = endpoint.to_string();
    let io_fut = async move {
        #[cfg(windows)]
        let mut conn = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&ep)
            .map_err(|e| {
                (
                    "BROKER_UNAVAILABLE",
                    format!(
                        "Cannot reach auth broker at {ep}: {e}. Is the MiniMax Code desktop app running?"
                    ),
                )
            })?;
        #[cfg(unix)]
        let mut conn = tokio::net::UnixStream::connect(&ep).await.map_err(|e| {
            (
                "BROKER_UNAVAILABLE",
                format!(
                    "Cannot reach auth broker at {ep}: {e}. Is the MiniMax Code desktop app running?"
                ),
            )
        })?;

        conn.write_all(&frame).await.map_err(|e| {
            (
                "BROKER_UNAVAILABLE",
                format!("Failed writing to auth broker: {e}"),
            )
        })?;

        let mut len_buf = [0u8; 4];
        conn.read_exact(&mut len_buf).await.map_err(|_| {
            (
                "BROKER_UNAVAILABLE",
                "Broker closed the connection early.".to_string(),
            )
        })?;
        let resp_len = u32::from_be_bytes(len_buf) as usize;
        if resp_len == 0 || resp_len > AUTH_LEASE_MAX_FRAME_BYTES {
            return Err((
                "PROTOCOL_MISMATCH",
                "Broker sent an invalid frame length.".to_string(),
            ));
        }
        let mut body = vec![0u8; resp_len];
        conn.read_exact(&mut body).await.map_err(|_| {
            (
                "BROKER_UNAVAILABLE",
                "Broker closed the connection early.".to_string(),
            )
        })?;
        serde_json::from_slice::<Value>(&body).map_err(|_| {
            (
                "PROTOCOL_MISMATCH",
                "Broker sent a non-JSON frame.".to_string(),
            )
        })
    };

    let response = tokio::time::timeout(Duration::from_millis(timeout_ms), io_fut)
        .await
        .map_err(|_| {
            (
                "BROKER_UNAVAILABLE",
                format!("Broker did not respond within {timeout_ms}ms."),
            )
        })??;

    if response.get("ok") == Some(&Value::Bool(true)) {
        return Ok(response.get("result").cloned().unwrap_or(Value::Null));
    }
    let err_code = response
        .get("error")
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("INTERNAL_ERROR");
    let (code, msg) = match err_code {
        "AUTH_REQUIRED" => ("AUTH_REQUIRED", "Desktop authentication is required."),
        "BROKER_UNAVAILABLE" => (
            "BROKER_UNAVAILABLE",
            "Desktop authentication integration is unavailable.",
        ),
        "CAPABILITY_REJECTED" => (
            "CAPABILITY_REJECTED",
            "Desktop authentication capability was rejected.",
        ),
        "PROTOCOL_MISMATCH" => (
            "PROTOCOL_MISMATCH",
            "Desktop authentication protocol is incompatible.",
        ),
        "INVALID_REQUEST" => (
            "INVALID_REQUEST",
            "Desktop authentication request is invalid.",
        ),
        _ => ("INTERNAL_ERROR", "Desktop authentication request failed."),
    };
    Err((code, msg.to_string()))
}

async fn request_mcode_status(data_dir: &str) -> Result<Value, (&'static str, String)> {
    let (endpoint, capability) = read_mcode_capability(data_dir)?;
    let req_id = format!("9r-status-{}", chrono::Utc::now().timestamp_millis());
    let result = send_mcode_lease_request(
        &endpoint,
        &json!({
            "version": AUTH_LEASE_PROTOCOL_VERSION,
            "requestId": req_id,
            "capability": capability,
            "method": "status",
        }),
        5000,
    )
    .await?;
    Ok(json!({
        "status": result.get("status").cloned().unwrap_or(Value::Null),
        "generation": result.get("generation").cloned().unwrap_or(Value::Null),
        "expiresAtMs": result.get("expiresAtMs").cloned().unwrap_or(Value::Null),
    }))
}

async fn request_mcode_lease(data_dir: &str) -> Result<Value, (&'static str, String)> {
    let (endpoint, capability) = read_mcode_capability(data_dir)?;
    let req_id = format!("9r-lease-{}", chrono::Utc::now().timestamp_millis());
    let result = send_mcode_lease_request(
        &endpoint,
        &json!({
            "version": AUTH_LEASE_PROTOCOL_VERSION,
            "requestId": req_id,
            "capability": capability,
            "method": "lease",
            "minValidityMs": AUTH_LEASE_MAX_MIN_VALIDITY_MS,
        }),
        10000,
    )
    .await?;
    Ok(result)
}

// ─────────────────────────────────────────────────────────────────────────────
// Provider OAuth Definitions: Authorize / Exchange / DeviceCode / Poll
// ─────────────────────────────────────────────────────────────────────────────

fn oauth_str<'a>(provider: &str, key: &str) -> Option<&'a str> {
    registry::oauth_config(provider)
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
}

fn oauth_scopes_joined(provider: &str) -> String {
    let Some(v) =
        registry::oauth_config(provider).and_then(|o| o.get("scopes").or_else(|| o.get("scope")))
    else {
        return String::new();
    };
    match v {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// `PROJECT_ID` + `LOCAL_PROJECTS` (`src/lib/oauth/providers/antigravity.js`).
const ANTIGRAVITY_PROJECT_RE: &str = r"^[a-z][a-z0-9-]{4,28}[a-z0-9]$";
const ANTIGRAVITY_LOCAL_PROJECTS: &[&str] = &[
    "default-cli-project",
    "outside-of-project",
    "agy-sobi-project",
];
const ANTIGRAVITY_TIER_RE: &str = r"^[a-zA-Z0-9][a-zA-Z0-9_-]{0,63}$";
const ANTIGRAVITY_TIER_DENIALS: &[&str] = &[
    "DASHER_USER",
    "INELIGIBLE_ACCOUNT",
    "NON_USER_ACCOUNT",
    "RESTRICTED_AGE",
    "RESTRICTED_NETWORK",
    "UNKNOWN_LOCATION",
    "UNSUPPORTED_CLIENT",
    "UNSUPPORTED_LOCATION",
    "VALIDATION_REQUIRED",
];
const ANTIGRAVITY_AICODE_SCOPE: &str = "https://www.googleapis.com/auth/aicode";
const PROJECT_ERROR: &str =
    "Antigravity did not confirm a valid Google Cloud project. Check your account in Antigravity and sign in again.";
const ELIGIBILITY_ERROR: &str =
    "Google did not confirm Antigravity access for this account, plan or region.";

/// `ANTIGRAVITY_CONFIG.eligibilityMode` scope token check (`mapTokens`).
fn valid_google_email(email: &str) -> bool {
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"^[^\s@]+@[^\s@]+\.[^\s@]+$").ok());
    !email.is_empty() && RE.as_ref().is_some_and(|re| re.is_match(email))
}

fn antigravity_tier_id(tier: &Value) -> String {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(ANTIGRAVITY_TIER_RE).ok());
    tier.get("id")
        .and_then(Value::as_str)
        .filter(|id| RE.as_ref().is_some_and(|re| re.is_match(id)))
        .unwrap_or_default()
        .to_string()
}

/// `loginTier(data)` → `(paid, selected)`.
fn login_tier(data: &Value) -> Result<(String, String), String> {
    let paid = antigravity_tier_id(
        data.get("paidTier")
            .or_else(|| data.get("paid_tier"))
            .unwrap_or(&Value::Null),
    );
    let current = antigravity_tier_id(
        data.get("currentTier")
            .or_else(|| data.get("current_tier"))
            .unwrap_or(&Value::Null),
    );
    let Some(allowed) = data
        .get("allowedTiers")
        .or_else(|| data.get("allowed_tiers"))
        .and_then(Value::as_array)
    else {
        return Err(ELIGIBILITY_ERROR.into());
    };
    let fallback = allowed
        .iter()
        .find(|t| {
            (t.get("isDefault").and_then(Value::as_bool) == Some(true)
                || t.get("is_default").and_then(Value::as_bool) == Some(true))
                && !antigravity_tier_id(t).is_empty()
        })
        .map(antigravity_tier_id)
        .unwrap_or_default();
    let selected = [paid.clone(), current]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or(fallback);
    Ok((paid, selected))
}

/// `readProjectId(data)` — validated, `projects/`-stripped.
fn read_antigravity_project(data: &Value) -> Result<String, String> {
    static RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(ANTIGRAVITY_PROJECT_RE).ok());
    let project = [
        "cloudaicompanionProject",
        "cloudaicompanion_project",
        "projectId",
        "project",
    ]
    .iter()
    .find_map(|k| data.get(*k).filter(|v| !v.is_null() && **v != json!("")));
    let Some(project) = project else {
        return Ok(String::new());
    };
    let value = match project {
        Value::String(s) => s.clone(),
        Value::Object(_) => project
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| PROJECT_ERROR.to_string())?
            .to_string(),
        _ => return Err(PROJECT_ERROR.into()),
    };
    let id = value.trim();
    let id = id
        .strip_prefix("projects/")
        .or_else(|| id.strip_prefix("PROJECTS/"))
        .unwrap_or(id);
    if !RE.as_ref().is_some_and(|re| re.is_match(id)) || ANTIGRAVITY_LOCAL_PROJECTS.contains(&id) {
        return Err(PROJECT_ERROR.into());
    }
    Ok(id.to_string())
}

/// `checkEligibility(data, selected)` — only an explicit refusal for a *different* tier is OK.
fn check_antigravity_eligibility(data: &Value, selected: &str) -> Result<(), String> {
    if data.get("projectValidationError").is_some()
        || data.get("project_validation_error").is_some()
    {
        return Err(PROJECT_ERROR.into());
    }
    static TIER_RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(ANTIGRAVITY_TIER_RE).ok());
    for key in ["ineligibleTiers", "ineligible_tiers"] {
        let Some(entry) = data.get(key) else {
            continue;
        };
        let Some(list) = entry.as_array() else {
            return Err(ELIGIBILITY_ERROR.into());
        };
        for item in list {
            let id = item
                .get("tierId")
                .or_else(|| item.get("tier_id"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let reason = item
                .get("reasonCode")
                .or_else(|| item.get("reason_code"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let snake_mismatch = item
                .get("tier_id")
                .and_then(Value::as_str)
                .is_some_and(|v| v != id)
                || item
                    .get("reason_code")
                    .and_then(Value::as_str)
                    .is_some_and(|v| v != reason);
            let ignorable = !selected.is_empty()
                && TIER_RE.as_ref().is_some_and(|re| re.is_match(id))
                && id.to_lowercase() != selected.to_lowercase()
                && ANTIGRAVITY_TIER_DENIALS.contains(&reason)
                && !snake_mismatch;
            if !ignorable {
                return Err(ELIGIBILITY_ERROR.into());
            }
        }
    }
    Ok(())
}

/// `loadCodeAssist` request used for the optional project-specific plan lookup.
#[allow(clippy::too_many_arguments)] // mirrors the reference call shape
async fn load_antigravity_tier(
    client: &reqwest::Client,
    load_ep: &str,
    access_token: &str,
    load_ua: &str,
    metadata: &Value,
    eligibility_mode: &str,
    project: Option<&str>,
) -> Option<Value> {
    let mut payload = json!({ "metadata": metadata, "mode": eligibility_mode });
    if let Some(p) = project {
        payload["cloudaicompanionProject"] = json!(p);
    }
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(load_ep)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Content-Type", "application/json")
            .header("User-Agent", load_ua)
            .header("x-request-source", "local")
            .json(&payload)
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json::<Value>().await.ok()
}

/// `onboardProject(headers, metadata, selected)` — poll the long-running operation.
async fn onboard_antigravity_project(
    client: &reqwest::Client,
    onboard_ep: &str,
    access_token: &str,
    load_ua: &str,
    metadata: &Value,
    selected: &str,
) -> Result<String, String> {
    if selected.is_empty() {
        return Err(ELIGIBILITY_ERROR.into());
    }
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut operation: Value = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(onboard_ep)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Content-Type", "application/json")
            .header("User-Agent", load_ua)
            .header("x-request-source", "local")
            .json(&json!({ "tierId": selected, "metadata": metadata }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) if r.status().is_success() => r
            .json::<Value>()
            .await
            .map_err(|_| "Invalid Google response during Antigravity project setup.".to_string())?,
        Ok(Ok(r)) => {
            return Err(format!(
                "Antigravity project setup failed (HTTP {}).",
                r.status()
            ))
        }
        _ => return Err("Antigravity project setup failed.".into()),
    };
    while operation.get("done") != Some(&Value::Bool(true)) {
        let name = operation
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| PROJECT_ERROR.to_string())?
            .to_string();
        let url = antigravity_operation_url(&name, onboard_ep)?;
        if Instant::now() > deadline {
            return Err("Antigravity project setup is still in progress. Try again later.".into());
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        operation = match tokio::time::timeout(
            Duration::from_secs(15),
            client
                .get(&url)
                .header("Authorization", format!("Bearer {access_token}"))
                .header("User-Agent", load_ua)
                .header("x-request-source", "local")
                .send(),
        )
        .await
        {
            Ok(Ok(r)) if r.status().is_success() => r.json::<Value>().await.map_err(|_| {
                "Invalid Google response during Antigravity project setup.".to_string()
            })?,
            Ok(Ok(r)) => {
                return Err(format!(
                    "Antigravity project setup failed (HTTP {}).",
                    r.status()
                ))
            }
            _ => return Err("Antigravity project setup failed.".into()),
        };
    }
    let project_id = read_antigravity_project(operation.get("response").unwrap_or(&Value::Null))?;
    if project_id.is_empty() {
        return Err(PROJECT_ERROR.into());
    }
    check_antigravity_eligibility(operation.get("response").unwrap_or(&Value::Null), selected)?;
    Ok(project_id)
}

/// `operationUrl(name)` — rebuild the LRO URL under `apiVersion`, rejecting traversal.
fn antigravity_operation_url(name: &str, onboard_ep: &str) -> Result<String, String> {
    static SEGMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[\w.:~-]+$").ok());
    if name.len() > 512 {
        return Err(PROJECT_ERROR.into());
    }
    let api_version = crate::registry::oauth_config("antigravity")
        .and_then(|o| o.get("apiVersion"))
        .and_then(Value::as_str)
        .unwrap_or("v1internal");
    let mut parts: Vec<&str> = name.trim_start_matches('/').split('/').collect();
    if parts.first() == Some(&api_version) {
        parts.remove(0);
    }
    let bad = parts.is_empty()
        || parts[0] == api_version
        || parts.iter().any(|p| {
            *p == "." || *p == ".." || !SEGMENT_RE.as_ref().is_some_and(|re| re.is_match(p))
        });
    if bad {
        return Err(PROJECT_ERROR.into());
    }
    let base = url::Url::parse(onboard_ep).map_err(|_| PROJECT_ERROR.to_string())?;
    let origin = format!(
        "{}://{}{}",
        base.scheme(),
        base.host_str().unwrap_or_default(),
        base.port().map(|p| format!(":{p}")).unwrap_or_default()
    );
    Ok(format!("{origin}/{api_version}/{}", parts.join("/")))
}

fn oauth_platform_enum() -> i32 {
    if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            2
        } else {
            1
        }
    } else if cfg!(target_os = "linux") {
        if cfg!(target_arch = "aarch64") {
            4
        } else {
            3
        }
    } else if cfg!(windows) {
        5
    } else {
        0
    }
}

fn canonical_oauth_provider(raw: &str) -> String {
    if raw == "kimi-coding" {
        return "kimi".to_string();
    }
    const KNOWN: &[&str] = &[
        "claude",
        "codex",
        "chatgpt",
        "xai",
        "grok-cli",
        "muse",
        "gemini-cli",
        "antigravity",
        "google-ai-plan",
        "iflow",
        "qoder",
        "qoder-cn",
        "github",
        "kiro",
        "cursor",
        "kimi",
        "kilocode",
        "cline",
        "clinepass",
        "gitlab",
        "codebuddy-cn",
        "codebuddy-intl",
        "kimchi",
        "trae",
        "windsurf",
        "zed",
        "glm",
        "minimax-code",
        "minimax-code-global",
        "nous",
        "opencode-go",
        "opencode-zen",
        "opendesign-go",
        "xiaomi-mimo",
    ];
    if KNOWN.contains(&raw) {
        return raw.to_string();
    }
    let resolved = registry::resolve_provider_alias(raw);
    if resolved == "kimi-coding" {
        "kimi".to_string()
    } else {
        resolved
    }
}

fn provider_flow_info(provider: &str) -> Option<(&'static str, Option<u16>, &'static str, usize)> {
    // (flowType, fixedPort, callbackPath, pkceVerifierBytes)
    Some(match provider {
        "claude" => ("authorization_code_pkce", None, "/callback", 32),
        "codex" => (
            "authorization_code_pkce",
            Some(CODEX_FIXED_PORT),
            "/auth/callback",
            32,
        ),
        "chatgpt" => (
            "authorization_code_pkce",
            Some(CHATGPT_FIXED_PORT),
            "/auth/callback",
            32,
        ),
        "xai" => (
            "authorization_code_pkce",
            Some(XAI_FIXED_PORT),
            "/callback",
            96,
        ),
        "google-ai-plan" => ("authorization_code_pkce", None, "/callback", 32),
        "gitlab" => ("authorization_code_pkce", None, "/callback", 32),
        "gemini-cli" => ("authorization_code", None, "/callback", 32),
        "antigravity" => ("authorization_code_pkce", None, "/callback", 32),
        "iflow" => ("authorization_code", None, "/callback", 32),
        "cline" => ("authorization_code", None, "/callback", 32),
        "clinepass" => ("authorization_code", None, "/callback", 32),
        "trae" => ("authorization_code", None, "/callback", 32),
        "windsurf" => ("authorization_code", None, WINDSURF_CALLBACK_PATH, 32),
        "zed" => ("authorization_code", None, "/", 32),
        "kimchi" => ("browser_token", None, "/callback", 32),
        "cursor" => ("import_token", None, "/callback", 32),
        "github"
        | "kiro"
        | "kimi"
        | "kilocode"
        | "codebuddy-cn"
        | "codebuddy-intl"
        | "qoder"
        | "qoder-cn"
        | "grok-cli"
        | "muse"
        | "glm"
        | "nous"
        | "minimax-code"
        | "minimax-code-global"
        | "opencode-go"
        | "opencode-zen"
        | "opendesign-go" => ("device_code", None, "/callback", 32),
        _ => return None,
    })
}

fn build_url_with_params(base: &str, params: &[(&str, &str)]) -> Result<String, String> {
    let mut u = url::Url::parse(base).map_err(|e| format!("Invalid URL {base}: {e}"))?;
    {
        let mut qp = u.query_pairs_mut();
        for (k, v) in params {
            qp.append_pair(k, v);
        }
    }
    Ok(u.to_string())
}

fn extract_json_path(root: &Value, paths: &[&[&str]]) -> Option<String> {
    for path in paths {
        let mut cur = root;
        let mut ok = true;
        for &key in *path {
            match cur.get(key) {
                Some(v) => cur = v,
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if !ok {
            continue;
        }
        if let Some(s) = cur.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
        if let Some(n) = cur.as_i64() {
            return Some(n.to_string());
        }
        if let Some(n) = cur.as_u64() {
            return Some(n.to_string());
        }
    }
    None
}

async fn discover_xai_endpoints(state: &AppState) -> (String, String) {
    if let Ok(g) = XAI_DISCOVERY_CACHE.lock() {
        if let Some(cached) = g.clone() {
            return cached;
        }
    }
    let validate = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        let u = url::Url::parse(trimmed).ok()?;
        if u.scheme() != "https" {
            return None;
        }
        let host = u.host_str()?.to_ascii_lowercase();
        if host == "x.ai" || host.ends_with(".x.ai") {
            Some(trimmed.to_string())
        } else {
            None
        }
    };
    if let Ok(client) = state.http.client_for(XAI_DISCOVERY_URL, None) {
        if let Ok(Ok(res)) = tokio::time::timeout(
            Duration::from_secs(10),
            client
                .get(XAI_DISCOVERY_URL)
                .header("Accept", "application/json")
                .send(),
        )
        .await
        {
            if res.status().is_success() {
                if let Ok(data) = res.json::<Value>().await {
                    if let (Some(a), Some(t)) = (
                        data.get("authorization_endpoint")
                            .and_then(Value::as_str)
                            .and_then(validate),
                        data.get("token_endpoint")
                            .and_then(Value::as_str)
                            .and_then(validate),
                    ) {
                        if let Ok(mut g) = XAI_DISCOVERY_CACHE.lock() {
                            *g = Some((a.clone(), t.clone()));
                        }
                        return (a, t);
                    }
                }
            }
        }
    }
    let fallback = (XAI_AUTHORIZE_URL.to_string(), XAI_TOKEN_URL.to_string());
    if let Ok(mut g) = XAI_DISCOVERY_CACHE.lock() {
        *g = Some(fallback.clone());
    }
    fallback
}

async fn fetch_trae_login_guidance(
    state: &AppState,
    login_trace_id: &str,
) -> Result<String, String> {
    let mut last_err = "no successful response".to_string();
    for &url in TRAE_LOGIN_GUIDANCE_URLS {
        let Ok(client) = state.http.client_for(url, None) else {
            continue;
        };
        match tokio::time::timeout(
            Duration::from_secs(15),
            client
                .post(url)
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .header("User-Agent", TRAE_UA)
                .json(&json!({
                    "loginTraceID": login_trace_id,
                    "login_trace_id": login_trace_id,
                }))
                .send(),
        )
        .await
        {
            Ok(Ok(res)) if res.status().is_success() => {
                if let Ok(data) = res.json::<Value>().await {
                    if let Some(host) = extract_json_path(
                        &data,
                        &[
                            &["Result", "LoginHost"],
                            &["Result", "loginHost"],
                            &["Result", "LoginURL"],
                            &["result", "loginHost"],
                            &["data", "Result", "LoginHost"],
                            &["data", "loginHost"],
                            &["LoginHost"],
                            &["loginHost"],
                        ],
                    ) {
                        return Ok(host);
                    }
                    last_err = format!("{url} missing LoginHost");
                }
            }
            Ok(Ok(res)) => last_err = format!("{url} HTTP {}", res.status().as_u16()),
            Ok(Err(e)) => last_err = format!("{url} {e}"),
            Err(_) => last_err = format!("{url} timed out"),
        }
    }
    Err(format!("Trae GetLoginGuidance failed: {last_err}"))
}

async fn generate_auth_data(
    state: &AppState,
    provider: &str,
    redirect_uri: &str,
    meta: &Map<String, Value>,
) -> Result<Value, String> {
    let Some((flow_type, fixed_port, callback_path, pkce_bytes)) = provider_flow_info(provider)
    else {
        return Err(format!("Unknown provider: {provider}"));
    };

    let (pkce_verifier, code_challenge, pkce_state) = generate_pkce(pkce_bytes);
    let mut final_state = pkce_state;
    let mut final_verifier = pkce_verifier;
    let mut extra_system_id: Option<String> = None;
    let mut extra_nonce: Option<String> = None;

    let auth_url: Option<String> = if flow_type == "device_code" || flow_type == "import_token" {
        None
    } else {
        match provider {
            "claude" => {
                let auth_base = oauth_str("claude", "authorizeUrl")
                    .unwrap_or("https://claude.ai/oauth/authorize");
                let cid = oauth_str("claude", "clientId")
                    .unwrap_or("9d1c250a-e61b-44d9-88ed-5944d1962f5e");
                let scope = oauth_scopes_joined("claude");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("code", "true"),
                        ("client_id", cid),
                        ("response_type", "code"),
                        ("redirect_uri", redirect_uri),
                        ("scope", &scope),
                        ("code_challenge", &code_challenge),
                        ("code_challenge_method", "S256"),
                        ("state", &final_state),
                    ],
                )?)
            }
            "codex" => {
                let auth_base = oauth_str("codex", "authorizeUrl")
                    .unwrap_or("https://auth.openai.com/oauth/authorize");
                let cid = oauth_str("codex", "clientId").unwrap_or("app_EMoamEEZ73f0CkXaXp7hrann");
                let scope =
                    oauth_str("codex", "scope").unwrap_or("openid profile email offline_access");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("response_type", "code"),
                        ("client_id", cid),
                        ("redirect_uri", redirect_uri),
                        ("scope", scope),
                        ("code_challenge", &code_challenge),
                        ("code_challenge_method", "S256"),
                        ("id_token_add_organizations", "true"),
                        ("codex_cli_simplified_flow", "true"),
                        ("originator", "codex_cli_rs"),
                        ("state", &final_state),
                    ],
                )?)
            }
            "chatgpt" => {
                let nonce = rand_b64url(32);
                let issued_cid = meta
                    .get("clientId")
                    .and_then(Value::as_str)
                    .filter(|c| {
                        CHATGPT_CLIENT_ID_RE
                            .as_ref()
                            .is_some_and(|re| re.is_match(c))
                    })
                    .unwrap_or("");
                let mut params: Vec<(&str, &str)> = vec![(
                    "client_id",
                    if issued_cid.is_empty() {
                        CHATGPT_CLIENT_ID
                    } else {
                        issued_cid
                    },
                )];
                if issued_cid.is_empty() {
                    params.push(("agent_name_hint", CHATGPT_AGENT_NAME));
                }
                params.extend_from_slice(&[
                    ("response_type", "code"),
                    ("redirect_uri", redirect_uri),
                    ("scope", CHATGPT_SCOPES),
                    ("resource", CHATGPT_RESOURCE),
                    ("state", &final_state),
                    ("nonce", &nonce),
                    ("code_challenge_method", "S256"),
                    ("code_challenge", &code_challenge),
                ]);
                let url = build_url_with_params(CHATGPT_AUTHORIZE_URL, &params)?;
                extra_nonce = Some(nonce);
                Some(url)
            }
            "xai" => {
                let (auth_base, _) = discover_xai_endpoints(state).await;
                let cid = registry::transport("xai")
                    .and_then(|t| t.client_id.as_deref())
                    .unwrap_or(XAI_DEFAULT_CLIENT_ID);
                let mut nb = [0u8; 16];
                rand::RngCore::fill_bytes(&mut rand::rng(), &mut nb);
                let nonce = hex::encode(nb);
                Some(build_url_with_params(
                    &auth_base,
                    &[
                        ("response_type", "code"),
                        ("client_id", cid),
                        ("redirect_uri", redirect_uri),
                        ("scope", XAI_SCOPE),
                        ("code_challenge", &code_challenge),
                        ("code_challenge_method", "S256"),
                        ("state", &final_state),
                        ("nonce", &nonce),
                        ("plan", "generic"),
                        ("referrer", "cli-proxy-api"),
                    ],
                )?)
            }
            "gemini-cli" => {
                let auth_base = oauth_str("gemini-cli", "authorizeUrl")
                    .unwrap_or("https://accounts.google.com/o/oauth2/v2/auth");
                let scope = oauth_scopes_joined("gemini-cli");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("client_id", GOOGLE_CLI_CLIENT_ID),
                        ("response_type", "code"),
                        ("redirect_uri", redirect_uri),
                        ("scope", &scope),
                        ("state", &final_state),
                        ("access_type", "offline"),
                        ("prompt", "consent"),
                    ],
                )?)
            }
            "antigravity" => {
                let auth_base = oauth_str("antigravity", "authorizeUrl")
                    .unwrap_or("https://accounts.google.com/o/oauth2/v2/auth");
                let scope = oauth_scopes_joined("antigravity");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("client_id", ANTIGRAVITY_CLIENT_ID),
                        ("response_type", "code"),
                        ("redirect_uri", redirect_uri),
                        ("scope", &scope),
                        ("state", &final_state),
                        ("access_type", "offline"),
                        ("prompt", "consent"),
                        ("code_challenge", &code_challenge),
                        (
                            "code_challenge_method",
                            oauth_str("antigravity", "codeChallengeMethod").unwrap_or("S256"),
                        ),
                    ],
                )?)
            }
            "google-ai-plan" => {
                let auth_base = oauth_str("google-ai-plan", "authorizeUrl")
                    .unwrap_or("https://accounts.google.com/o/oauth2/v2/auth");
                let cid = registry::transport("google-ai-plan")
                    .and_then(|t| t.client_id.as_deref())
                    .or_else(|| oauth_str("google-ai-plan", "clientId"))
                    .unwrap_or(GOOGLE_AI_PLAN_CLIENT_ID);
                let scope = oauth_scopes_joined("google-ai-plan");
                let nonce = rand_b64url(32);
                if let Ok(mut g) = GOOGLE_AI_PLAN_NONCES.lock() {
                    let now = Instant::now();
                    g.retain(|_, (_, ts)| now.duration_since(*ts) <= Duration::from_secs(600));
                    g.insert(final_state.clone(), (nonce.clone(), now));
                }
                let (reconsent_req, reconsent_email) = GOOGLE_AI_PLAN_RECONSENT
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or((false, None));
                let meta_force = meta
                    .get("forceConsent")
                    .is_some_and(|v| v == &Value::Bool(true) || v.as_str() == Some("1"));
                let mut params: Vec<(&str, &str)> = vec![
                    ("client_id", cid),
                    ("redirect_uri", redirect_uri),
                    ("response_type", "code"),
                    ("scope", &scope),
                    ("access_type", "offline"),
                    ("code_challenge", &code_challenge),
                    ("code_challenge_method", "S256"),
                    ("state", &final_state),
                    ("nonce", &nonce),
                ];
                if reconsent_req || meta_force {
                    params.push(("prompt", "consent"));
                    if let Some(em) = reconsent_email.as_deref() {
                        params.push(("login_hint", em));
                    }
                }
                Some(build_url_with_params(auth_base, &params)?)
            }
            "iflow" => {
                let auth_base =
                    oauth_str("iflow", "authorizeUrl").unwrap_or("https://iflow.cn/oauth");
                let cid = oauth_str("iflow", "clientId").unwrap_or("10009311001");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("loginMethod", "phone"),
                        ("type", "phone"),
                        ("redirect", redirect_uri),
                        ("state", &final_state),
                        ("client_id", cid),
                    ],
                )?)
            }
            "cline" | "clinepass" => {
                let auth_base = oauth_str(provider, "authorizeUrl")
                    .unwrap_or("https://api.cline.bot/api/v1/auth/authorize");
                Some(build_url_with_params(
                    auth_base,
                    &[
                        ("client_type", "extension"),
                        ("callback_url", redirect_uri),
                        ("redirect_uri", redirect_uri),
                    ],
                )?)
            }
            "gitlab" => {
                let base_url = meta
                    .get("baseUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| oauth_str("gitlab", "defaultBaseUrl"))
                    .unwrap_or("https://gitlab.com")
                    .trim_end_matches('/');
                let cid = meta.get("clientId").and_then(Value::as_str).unwrap_or("");
                let scope = oauth_str("gitlab", "scope").unwrap_or("api read_user");
                let auth_path =
                    oauth_str("gitlab", "authorizeUrlPath").unwrap_or("/oauth/authorize");
                Some(build_url_with_params(
                    &format!("{base_url}{auth_path}"),
                    &[
                        ("client_id", cid),
                        ("redirect_uri", redirect_uri),
                        ("response_type", "code"),
                        ("state", &final_state),
                        ("scope", scope),
                        ("code_challenge", &code_challenge),
                        ("code_challenge_method", "S256"),
                    ],
                )?)
            }
            "kimchi" => {
                let web_app = oauth_str("kimchi", "webAppUrl")
                    .unwrap_or("https://app.kimchi.dev")
                    .trim_end_matches('/');
                Some(build_url_with_params(
                    &format!("{web_app}/cli-auth"),
                    &[("callback", redirect_uri), ("state", &final_state)],
                )?)
            }
            "trae" => {
                let login_trace_id = uuid::Uuid::new_v4().to_string();
                let login_host = fetch_trae_login_guidance(state, &login_trace_id).await?;
                final_state = login_trace_id.clone();
                let machine_id = uuid::Uuid::new_v4().to_string();
                let host_url = if login_host.starts_with("http") {
                    login_host
                } else {
                    format!("https://{}", login_host.trim_start_matches('/'))
                };
                let mut u = url::Url::parse(&host_url)
                    .map_err(|e| format!("Invalid Trae loginHost: {e}"))?;
                u.set_path("/authorization");
                u.query_pairs_mut()
                    .clear()
                    .append_pair("login_version", "1")
                    .append_pair("auth_from", "trae")
                    .append_pair("login_channel", "native_ide")
                    .append_pair("plugin_version", "local")
                    .append_pair("auth_type", "local")
                    .append_pair("client_id", TRAE_CLIENT_ID)
                    .append_pair("redirect", "0")
                    .append_pair("login_trace_id", &login_trace_id)
                    .append_pair("auth_callback_url", redirect_uri)
                    .append_pair("machine_id", &machine_id)
                    .append_pair("device_id", "0")
                    .append_pair("x_device_id", "0")
                    .append_pair("x_machine_id", &machine_id)
                    .append_pair("x_device_brand", "unknown")
                    .append_pair("x_device_type", "unknown")
                    .append_pair("x_os_version", "unknown")
                    .append_pair("x_env", "")
                    .append_pair("x_app_version", TRAE_APP_VERSION)
                    .append_pair("x_app_type", "stable");
                Some(u.to_string())
            }
            "windsurf" => Some(build_url_with_params(
                &format!("{WINDSURF_AUTH_BASE}/windsurf/signin"),
                &[
                    ("response_type", "token"),
                    ("client_id", WINDSURF_CLIENT_ID),
                    ("redirect_uri", redirect_uri),
                    ("state", &final_state),
                    ("prompt", "login"),
                    ("redirect_parameters_type", "query"),
                    ("workflow", "onboarding"),
                ],
            )?),
            "zed" => {
                let native_port = meta
                    .get("nativeAppPort")
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
                    })
                    .filter(|&p| p > 0)
                    .unwrap_or(u64::from(ZED_DEFAULT_NATIVE_PORT));
                let system_id = uuid::Uuid::new_v4().to_string();
                let (pub_der, priv_pem) = zed_generate_rsa_pkcs1().await?;
                let pub_b64url_padded = base64::engine::general_purpose::STANDARD
                    .encode(&pub_der)
                    .replace('+', "-")
                    .replace('/', "_");
                let priv_b64url =
                    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(priv_pem.as_bytes());
                final_verifier = format!("{ZED_PRIVATE_KEY_PREFIX}{priv_b64url}");
                extra_system_id = Some(system_id.clone());
                let port_str = native_port.to_string();
                Some(build_url_with_params(
                    &format!("{ZED_WEB_BASE}/native_app_signin"),
                    &[
                        ("native_app_port", &port_str),
                        ("native_app_public_key", &pub_b64url_padded),
                        ("system_id", &system_id),
                    ],
                )?)
            }
            _ => None,
        }
    };

    let mut out = Map::new();
    out.insert("authUrl".into(), json!(auth_url));
    out.insert("state".into(), json!(final_state));
    out.insert("codeVerifier".into(), json!(final_verifier));
    out.insert("codeChallenge".into(), json!(code_challenge));
    out.insert("redirectUri".into(), json!(redirect_uri));
    out.insert("flowType".into(), json!(flow_type));
    if let Some(fp) = fixed_port {
        out.insert("fixedPort".into(), json!(fp));
    }
    out.insert("callbackPath".into(), json!(callback_path));
    if let Some(sid) = extra_system_id {
        out.insert("systemId".into(), json!(sid));
    }
    if let Some(n) = extra_nonce {
        out.insert("nonce".into(), json!(n));
    }
    Ok(Value::Object(out))
}

// ─────────────────────────────────────────────────────────────────────────────
// Token Exchange & Post-Exchange Enrichment (all authorization_code / browser providers)
// ─────────────────────────────────────────────────────────────────────────────

async fn verify_chatgpt_id_token(
    state: &AppState,
    id_token: &str,
    client_id: &str,
    expected_nonce: &str,
) -> Result<(String, Option<String>), String> {
    if id_token.is_empty() {
        return Err("ChatGPT sign-in returned no identity token".to_string());
    }
    let hdr = jsonwebtoken::decode_header(id_token)
        .map_err(|_| "ChatGPT identity validation failed; start sign-in again".to_string())?;
    let client = state.http.client_for(CHATGPT_JWKS_URL, None)?;
    let jwks_res =
        tokio::time::timeout(Duration::from_secs(15), client.get(CHATGPT_JWKS_URL).send())
            .await
            .map_err(|_| "ChatGPT JWKS fetch timed out".to_string())?
            .map_err(|e| format!("ChatGPT JWKS fetch failed: {e}"))?;
    if !jwks_res.status().is_success() {
        return Err("ChatGPT JWKS fetch failed".to_string());
    }
    let jwks: Value = jwks_res
        .json()
        .await
        .map_err(|e| format!("Invalid ChatGPT JWKS: {e}"))?;
    let keys = jwks
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "ChatGPT JWKS missing keys".to_string())?;
    let matched = keys
        .iter()
        .find(|k| {
            hdr.kid
                .as_deref()
                .is_none_or(|kid| k.get("kid").and_then(Value::as_str) == Some(kid))
        })
        .or_else(|| keys.first())
        .ok_or_else(|| "No matching ChatGPT JWK".to_string())?;
    let n = matched
        .get("n")
        .and_then(Value::as_str)
        .ok_or_else(|| "ChatGPT JWK missing n".to_string())?;
    let e = matched
        .get("e")
        .and_then(Value::as_str)
        .ok_or_else(|| "ChatGPT JWK missing e".to_string())?;
    let dk = DecodingKey::from_rsa_components(n, e)
        .map_err(|_| "ChatGPT identity validation failed; start sign-in again".to_string())?;
    let mut val = Validation::new(Algorithm::RS256);
    val.set_issuer(&[CHATGPT_ISSUER]);
    val.set_audience(&[client_id]);
    val.set_required_spec_claims(&["sub", "exp", "iat"]);
    let decoded = jsonwebtoken::decode::<Value>(id_token, &dk, &val)
        .map_err(|_| "ChatGPT identity validation failed; start sign-in again".to_string())?;
    let nonce = decoded
        .claims
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or("");
    if expected_nonce.is_empty() || nonce != expected_nonce {
        return Err("ChatGPT identity validation failed; start sign-in again".to_string());
    }
    let sub = decoded
        .claims
        .get("sub")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let email = decoded
        .claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);
    Ok((sub, email))
}

async fn exchange_chatgpt_token(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    meta: &Map<String, Value>,
) -> Result<Map<String, Value>, (Option<String>, String)> {
    let cid = meta.get("clientId").and_then(Value::as_str).unwrap_or("");
    if !CHATGPT_CLIENT_ID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(cid))
    {
        return Err((
            None,
            "ChatGPT did not return an issued client id; start sign-in again".to_string(),
        ));
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| (None, e.to_string()))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(CHATGPT_TOKEN_URL)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", cid),
                ("code", code),
                ("code_verifier", code_verifier),
                ("redirect_uri", redirect_uri),
                ("resource", CHATGPT_RESOURCE),
            ])
            .send(),
    )
    .await
    .map_err(|_| (None, "ChatGPT token exchange timed out".to_string()))?
    .map_err(|e| (None, e.to_string()))?;

    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let body_val = resp.json::<Value>().await.unwrap_or(Value::Null);
        let error_code = body_val
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let reason = body_val
            .get("error_reason")
            .and_then(Value::as_str)
            .unwrap_or("");
        let desc: String = body_val
            .get("error_description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .take(200)
            .collect();
        let detail = [error_code.as_str(), reason, desc.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(": ");
        let hint = if error_code == "invalid_grant" {
            " The code was already used or came from an older sign-in. Start again in a new tab; this host's registration is reused."
        } else {
            " Start sign-in again."
        };
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        return Err((
            if error_code.is_empty() {
                None
            } else {
                Some(error_code)
            },
            format!("ChatGPT token exchange failed (HTTP {status}){suffix}.{hint}"),
        ));
    }

    let tokens: Value = resp.json().await.map_err(|e| (None, e.to_string()))?;
    let access_token = tokens
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (None, "ChatGPT sign-in returned no access token".to_string()))?;
    let id_token = tokens.get("id_token").and_then(Value::as_str).unwrap_or("");
    let expected_nonce = meta.get("nonce").and_then(Value::as_str).unwrap_or("");
    let (subject, email) = verify_chatgpt_id_token(state, id_token, cid, expected_nonce)
        .await
        .map_err(|e| (None, e))?;

    let scopes: Vec<String> = tokens
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    let permitted = scopes.iter().any(|s| s == CHATGPT_PLAN_SCOPE);

    let mut psd = Map::new();
    psd.insert("issuer".into(), json!(CHATGPT_ISSUER));
    psd.insert("subject".into(), json!(subject));
    psd.insert("clientId".into(), json!(cid));
    psd.insert("scopes".into(), json!(scopes));
    psd.insert(
        "earliestRefreshAt".into(),
        tokens
            .get("earliest_refresh_at")
            .cloned()
            .unwrap_or(Value::Null),
    );

    let mut mapped = Map::new();
    mapped.insert("accessToken".into(), json!(access_token));
    if let Some(rt) = tokens.get("refresh_token").and_then(Value::as_str) {
        mapped.insert("refreshToken".into(), json!(rt));
    }
    mapped.insert("idToken".into(), json!(id_token));
    if let Some(exp) = tokens.get("expires_in").and_then(Value::as_i64) {
        mapped.insert("expiresIn".into(), json!(exp));
    }
    if let Some(em) = email {
        mapped.insert("email".into(), json!(em));
    }
    mapped.insert("isActive".into(), json!(permitted));
    mapped.insert(
        "lastError".into(),
        if permitted {
            Value::Null
        } else {
            json!("ChatGPT plan usage was not authorized. Sign in again to enable it.")
        },
    );
    mapped.insert("providerSpecificData".into(), Value::Object(psd));
    Ok(mapped)
}

async fn exchange_google_ai_plan(
    state: &AppState,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    cb_state: &str,
) -> Result<Map<String, Value>, String> {
    let token_url =
        oauth_str("google-ai-plan", "tokenUrl").unwrap_or("https://oauth2.googleapis.com/token");
    let cid = registry::transport("google-ai-plan")
        .and_then(|t| t.client_id.as_deref())
        .or_else(|| oauth_str("google-ai-plan", "clientId"))
        .unwrap_or(GOOGLE_AI_PLAN_CLIENT_ID);
    let csec = registry::transport("google-ai-plan")
        .and_then(|t| t.client_secret.as_deref())
        .or_else(|| oauth_str("google-ai-plan", "clientSecret"))
        .unwrap_or(GOOGLE_AI_PLAN_CLIENT_SECRET);

    let key = DpopKey::generate()?;
    let now_s = || -> i64 {
        let off = GOOGLE_AI_PLAN_CLOCK_OFFSET_S
            .lock()
            .map(|g| *g)
            .unwrap_or(0);
        chrono::Utc::now().timestamp() + off
    };

    let code_jti = sha256_b64url(code.as_bytes());
    let proof = key.sign_dpop_proof(token_url, &code_jti, now_s(), None)?;
    let client = state.http.client_for(token_url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(30),
        client
            .post(token_url)
            .header("Accept", "application/json")
            .header("DPoP", &proof)
            .form(&[
                ("grant_type", "authorization_code"),
                ("code", code),
                ("code_verifier", code_verifier),
                ("redirect_uri", redirect_uri),
                ("client_id", cid),
                ("client_secret", csec),
            ])
            .send(),
    )
    .await
    .map_err(|_| "Google sign-in timed out".to_string())?
    .map_err(|e| format!("Google sign-in failed: {e}"))?;

    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let tokens: Value = resp.json().await.unwrap_or(Value::Null);
    if !ok
        || tokens
            .get("access_token")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty())
    {
        let err_desc = tokens
            .get("error_description")
            .or_else(|| tokens.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("invalid token response");
        return Err(format!("Google sign-in failed ({status} {err_desc})"));
    }

    let id_token = tokens
        .get("id_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Google didn't return the expected tokens. Sign in again.".to_string())?;

    let expected_nonce = GOOGLE_AI_PLAN_NONCES
        .lock()
        .ok()
        .and_then(|mut g| g.remove(cb_state).map(|(n, _)| n))
        .unwrap_or_else(|| {
            let challenge = sha256_b64url(code_verifier.as_bytes());
            sha256_b64url(format!("nonce:{challenge}").as_bytes())
        });

    let claims = decode_jwt_payload(id_token)
        .ok_or_else(|| "Google returned an unexpected identity. Sign in again.".to_string())?;
    let iss = claims.get("iss").and_then(Value::as_str).unwrap_or("");
    let aud = claims.get("aud").and_then(Value::as_str).unwrap_or("");
    let exp = claims.get("exp").and_then(Value::as_i64).unwrap_or(0);
    let nonce = claims.get("nonce").and_then(Value::as_str).unwrap_or("");
    let sub = claims.get("sub").and_then(Value::as_str).unwrap_or("");
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_string);

    let iss_ok = iss == "https://accounts.google.com" || iss == "accounts.google.com";
    let exp_ok = exp + 60 >= chrono::Utc::now().timestamp();
    if !iss_ok || aud != cid || !exp_ok || nonce != expected_nonce || sub.is_empty() {
        return Err("Google returned an unexpected identity. Sign in again.".to_string());
    }

    let refresh_token = match tokens
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(rt) => rt.to_string(),
        None => {
            if let Ok(mut g) = GOOGLE_AI_PLAN_RECONSENT.lock() {
                *g = (true, email.clone());
            }
            return Err(
                "Google didn't return a refresh token. Sign in again and approve access."
                    .to_string(),
            );
        }
    };
    let scope_str = tokens.get("scope").and_then(Value::as_str).unwrap_or("");
    if !scope_str
        .split(' ')
        .any(|s| s == GOOGLE_AI_PLAN_QUOTA_SCOPE)
    {
        if let Ok(mut g) = GOOGLE_AI_PLAN_RECONSENT.lock() {
            *g = (true, email.clone());
        }
        return Err(
            "Google didn't grant access to your Google AI plan. Sign in again and approve access."
                .to_string(),
        );
    }
    if let Ok(mut g) = GOOGLE_AI_PLAN_RECONSENT.lock() {
        *g = (false, None);
    }

    // Immediate refresh verification with DPoP nonce & clock-skew retry
    let mut dpop_nonce: Option<String> = None;
    let mut nonce_retried = false;
    let mut clock_retried = false;
    let (refreshed_at, refreshed_rt, refreshed_exp) = loop {
        let jti = rand_b64url(24);
        let r_proof = key.sign_dpop_proof(token_url, &jti, now_s(), dpop_nonce.as_deref())?;
        let r_resp = tokio::time::timeout(
            Duration::from_secs(30),
            client
                .post(token_url)
                .header("Accept", "application/json")
                .header("DPoP", &r_proof)
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token.as_str()),
                    ("client_id", cid),
                    ("client_secret", csec),
                ])
                .send(),
        )
        .await
        .map_err(|_| "Google sign-in check failed (token refresh). Sign in again.".to_string())?
        .map_err(|_| "Google sign-in check failed (token refresh). Sign in again.".to_string())?;
        let r_status = r_resp.status().as_u16();
        let next_nonce = r_resp
            .headers()
            .get("dpop-nonce")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let server_date_s = r_resp
            .headers()
            .get("date")
            .and_then(|v| v.to_str().ok())
            .and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok())
            .map(|dt| dt.timestamp());
        let r_ok = r_resp.status().is_success();
        let r_json: Value = r_resp.json().await.unwrap_or(Value::Null);
        if let Some(nn) = next_nonce.clone() {
            dpop_nonce = Some(nn);
        }
        if r_ok {
            if let Some(at) = r_json
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let rt = r_json
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&refresh_token)
                    .to_string();
                let exp = r_json
                    .get("expires_in")
                    .and_then(Value::as_i64)
                    .unwrap_or(3600);
                break (at.to_string(), rt, exp);
            }
        }
        let r_err = r_json.get("error").and_then(Value::as_str).unwrap_or("");
        if r_status == 400 && r_err == "use_dpop_nonce" && next_nonce.is_some() && !nonce_retried {
            nonce_retried = true;
            continue;
        }
        if r_status == 400 && r_err == "invalid_dpop_proof" && !clock_retried {
            if let Some(srv_s) = server_date_s {
                clock_retried = true;
                if let Ok(mut g) = GOOGLE_AI_PLAN_CLOCK_OFFSET_S.lock() {
                    *g = srv_s - chrono::Utc::now().timestamp();
                }
                continue;
            }
        }
        return Err("Google sign-in check failed (token refresh). Sign in again.".to_string());
    };

    let mut psd = Map::new();
    psd.insert("sub".into(), json!(sub));
    psd.insert("dpopJwk".into(), key.to_jwk());
    if let Some(n) = dpop_nonce {
        psd.insert("dpopNonce".into(), json!(n));
    }
    if let Some(rt_exp) = tokens
        .get("refresh_token_expires_in")
        .and_then(Value::as_i64)
    {
        psd.insert("refreshExpiresAt".into(), json!(iso_from_now_secs(rt_exp)));
    }

    let mut mapped = Map::new();
    mapped.insert("accessToken".into(), json!(refreshed_at));
    mapped.insert("refreshToken".into(), json!(refreshed_rt));
    mapped.insert("expiresIn".into(), json!(refreshed_exp));
    mapped.insert("scope".into(), json!(scope_str));
    if let Some(em) = email {
        mapped.insert("email".into(), json!(em));
    }
    mapped.insert("providerSpecificData".into(), Value::Object(psd));
    Ok(mapped)
}

async fn exchange_tokens(
    state: &AppState,
    provider: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
    cb_state: &str,
    meta: &Map<String, Value>,
) -> Result<Map<String, Value>, String> {
    match provider {
        "claude" => {
            let (auth_code, code_state) = match code.split_once('#') {
                Some((a, b)) => (a, b),
                None => (code, ""),
            };
            let effective_state = if code_state.is_empty() {
                cb_state
            } else {
                code_state
            };
            let token_url = oauth_str("claude", "tokenUrl")
                .unwrap_or("https://api.anthropic.com/v1/oauth/token");
            let cid =
                oauth_str("claude", "clientId").unwrap_or("9d1c250a-e61b-44d9-88ed-5944d1962f5e");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&json!({
                        "code": auth_code,
                        "state": effective_state,
                        "grant_type": "authorization_code",
                        "client_id": cid,
                        "redirect_uri": redirect_uri,
                        "code_verifier": code_verifier,
                    }))
                    .send(),
            )
            .await
            .map_err(|_| "Token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let mut m = Map::new();
            m.insert(
                "accessToken".into(),
                tok.get("access_token").cloned().unwrap_or(Value::Null),
            );
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = tok.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            Ok(m)
        }
        "codex" => {
            let token_url =
                oauth_str("codex", "tokenUrl").unwrap_or("https://auth.openai.com/oauth/token");
            let cid = oauth_str("codex", "clientId").unwrap_or("app_EMoamEEZ73f0CkXaXp7hrann");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", cid),
                        ("code", code),
                        ("redirect_uri", redirect_uri),
                        ("code_verifier", code_verifier),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let at = tok
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");
            let idt = tok.get("id_token").and_then(Value::as_str).unwrap_or("");
            let info = extract_codex_account_info(idt);
            let email = info.email.or_else(|| extract_email_from_access_token(at));

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if !idt.is_empty() {
                m.insert("idToken".into(), json!(idt));
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            m.insert("lastRefreshAt".into(), json!(now_iso()));
            if let Some(em) = email {
                m.insert("email".into(), json!(em));
            }
            if info.chatgpt_account_id.is_some() || info.chatgpt_plan_type.is_some() {
                let mut psd = Map::new();
                if let Some(a) = info.chatgpt_account_id {
                    psd.insert("chatgptAccountId".into(), json!(a));
                }
                if let Some(p) = info.chatgpt_plan_type {
                    psd.insert("chatgptPlanType".into(), json!(p));
                }
                m.insert("providerSpecificData".into(), Value::Object(psd));
            }
            Ok(m)
        }
        "chatgpt" => exchange_chatgpt_token(state, code, redirect_uri, code_verifier, meta)
            .await
            .map_err(|(_, e)| e),
        "xai" => {
            let (_, token_url) = discover_xai_endpoints(state).await;
            let cid = registry::transport("xai")
                .and_then(|t| t.client_id.as_deref())
                .unwrap_or(XAI_DEFAULT_CLIENT_ID);
            let client = state.http.client_for(&token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", cid),
                        ("code", code),
                        ("redirect_uri", redirect_uri),
                        ("code_verifier", code_verifier),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "xAI token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("xAI token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let id_tok = tok.get("id_token").and_then(Value::as_str);
            let mut m = Map::new();
            m.insert(
                "accessToken".into(),
                tok.get("access_token").cloned().unwrap_or(Value::Null),
            );
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = tok.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            if let Some(em) = decode_xai_id_token_email(id_tok) {
                m.insert("email".into(), json!(em));
            }
            if let Some(idt) = id_tok {
                m.insert("providerSpecificData".into(), json!({ "idToken": idt }));
            }
            Ok(m)
        }
        "gemini-cli" => {
            let token_url = oauth_str("gemini-cli", "tokenUrl")
                .unwrap_or("https://oauth2.googleapis.com/token");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", GOOGLE_CLI_CLIENT_ID),
                        ("client_secret", GOOGLE_CLI_CLIENT_SECRET),
                        ("code", code),
                        ("redirect_uri", redirect_uri),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let at = tok
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");
            let user_info_url = format!(
                "{}?alt=json",
                oauth_str("gemini-cli", "userInfoUrl")
                    .unwrap_or("https://www.googleapis.com/oauth2/v1/userinfo")
            );
            let email = if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(&user_info_url)
                    .header("Authorization", format!("Bearer {at}"))
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    r.json::<Value>()
                        .await
                        .ok()
                        .and_then(|u| u.get("email").and_then(Value::as_str).map(str::to_string))
                } else {
                    None
                }
            } else {
                None
            };
            let mut project_id = String::new();
            let load_url = "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
            if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .post(load_url)
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Content-Type", "application/json")
                    .json(&json!({
                        "metadata": { "ideType": 9, "platform": oauth_platform_enum(), "pluginType": 2 },
                        "mode": 1,
                    }))
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    if let Ok(d) = r.json::<Value>().await {
                        project_id = d
                            .get("cloudaicompanionProject")
                            .and_then(|p| p.get("id").or(Some(p)))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                    }
                }
            }
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = tok.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            if let Some(em) = email {
                m.insert("email".into(), json!(em));
            }
            m.insert("projectId".into(), json!(project_id));
            Ok(m)
        }
        "antigravity" => {
            let token_url = oauth_str("antigravity", "tokenUrl")
                .unwrap_or("https://oauth2.googleapis.com/token");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "authorization_code"),
                        ("client_id", ANTIGRAVITY_CLIENT_ID),
                        ("client_secret", ANTIGRAVITY_CLIENT_SECRET),
                        ("code", code),
                        ("code_verifier", code_verifier),
                        ("redirect_uri", redirect_uri),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let at = tok
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");
            // `exchangeToken` validation: offline access and a sane lifetime are mandatory.
            let lifespan_ok = tok
                .get("expires_in")
                .and_then(Value::as_i64)
                .is_some_and(|n| (1..=86_400).contains(&n));
            let rt_ok = tok
                .get("refresh_token")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if at.trim().is_empty() || !rt_ok || !lifespan_ok {
                return Err(
                    "Google did not return valid offline access. Sign in again and approve access."
                        .into(),
                );
            }
            let load_ua = oauth_str("antigravity", "loadCodeAssistUserAgent")
                .unwrap_or("antigravity/hub/2.33.0 darwin/arm64");
            let metadata = json!({
                "ideType": 9,
                "platform": oauth_platform_enum(),
                "pluginType": 2,
            });
            let user_info_url = format!(
                "{}?alt=json",
                oauth_str("antigravity", "userInfoUrl")
                    .unwrap_or("https://www.googleapis.com/oauth2/v1/userinfo")
            );
            let user_body: Option<Value> = {
                let r = tokio::time::timeout(
                    Duration::from_secs(15),
                    client
                        .get(&user_info_url)
                        .header("Authorization", format!("Bearer {at}"))
                        .header("x-request-source", "local")
                        .send(),
                )
                .await
                .ok()
                .and_then(Result::ok);
                match r {
                    Some(r) if r.status().is_success() => r.json::<Value>().await.ok(),
                    _ => None,
                }
            };
            let user_body = user_body.ok_or_else(|| {
                "Antigravity requires a verified Google account and email address.".to_string()
            })?;
            let email = user_body
                .get("email")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .unwrap_or_default();
            let subject = user_body
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let email_ok = user_body.get("verified_email").and_then(Value::as_bool) == Some(true)
                && valid_google_email(&email);
            if !email_ok
                || subject.is_empty()
                || !subject.chars().all(|c| c.is_ascii_digit())
                || subject.len() > 128
            {
                return Err(
                    "Antigravity requires a verified Google account and email address.".into(),
                );
            }
            let binding = {
                use sha2::{Digest, Sha256};
                let mut h = Sha256::new();
                h.update(format!("antigravity-google-subject:{subject}").as_bytes());
                h.finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            };

            let load_ep = oauth_str("antigravity", "loadCodeAssistEndpoint")
                .unwrap_or("https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist");
            let onboard_ep = oauth_str("antigravity", "onboardUserEndpoint")
                .unwrap_or("https://cloudcode-pa.googleapis.com/v1internal:onboardUser");
            let eligibility_mode =
                oauth_str("antigravity", "eligibilityMode").unwrap_or("FULL_ELIGIBILITY_CHECK");

            let first = match tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .post(load_ep)
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Content-Type", "application/json")
                    .header("User-Agent", load_ua)
                    .header("x-request-source", "local")
                    .json(&json!({ "metadata": metadata, "mode": eligibility_mode }))
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) if r.status().is_success() => r.json::<Value>().await.ok(),
                _ => None,
            }
            .ok_or_else(|| {
                "Google did not confirm Antigravity access for this account, plan or region."
                    .to_string()
            })?;
            let (paid, tier_id) = login_tier(&first)?;
            check_antigravity_eligibility(&first, &tier_id)?;

            let mut project_id = read_antigravity_project(&first)?;
            if project_id.is_empty() {
                project_id = onboard_antigravity_project(
                    &client, onboard_ep, at, load_ua, &metadata, &tier_id,
                )
                .await?;
            } else if paid.is_empty() {
                // Some accounts only return their plan on a project-specific lookup.
                if let Some(confirmed) = load_antigravity_tier(
                    &client,
                    load_ep,
                    at,
                    load_ua,
                    &metadata,
                    eligibility_mode,
                    Some(&project_id),
                )
                .await
                {
                    let confirmed_tier = {
                        let t = login_tier(&confirmed)?.1;
                        if t.is_empty() {
                            tier_id.clone()
                        } else {
                            t
                        }
                    };
                    if confirmed_tier != tier_id {
                        check_antigravity_eligibility(&first, &confirmed_tier)?;
                    }
                    check_antigravity_eligibility(&confirmed, &confirmed_tier)?;
                    let confirmed_id = read_antigravity_project(&confirmed)?;
                    if !confirmed_id.is_empty() && confirmed_id != project_id {
                        return Err(PROJECT_ERROR.into());
                    }
                }
            }

            let scope = tok.get("scope").and_then(Value::as_str).unwrap_or("");
            let aicode_granted = scope
                .split_whitespace()
                .any(|s| s == ANTIGRAVITY_AICODE_SCOPE);
            let mut psd = Map::new();
            psd.insert("antigravityAccountBinding".into(), json!(binding));
            psd.insert("aicodeScopeGranted".into(), json!(aicode_granted));

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = tok.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            m.insert("email".into(), json!(email));
            m.insert("projectId".into(), json!(project_id));
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(m)
        }
        "google-ai-plan" => {
            exchange_google_ai_plan(state, code, redirect_uri, code_verifier, cb_state).await
        }
        "iflow" => {
            let token_url =
                oauth_str("iflow", "tokenUrl").unwrap_or("https://iflow.cn/oauth/token");
            let cid = oauth_str("iflow", "clientId").unwrap_or(IFLOW_CLIENT_ID);
            let csec = registry::transport("iflow")
                .and_then(|t| t.client_secret.as_deref())
                .or_else(|| oauth_str("iflow", "clientSecret"))
                .unwrap_or(IFLOW_CLIENT_SECRET);
            let basic = base64::engine::general_purpose::STANDARD
                .encode(format!("{cid}:{csec}").as_bytes());
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .header("Authorization", format!("Basic {basic}"))
                    .form(&[
                        ("grant_type", "authorization_code"),
                        ("code", code),
                        ("redirect_uri", redirect_uri),
                        ("client_id", cid),
                        ("client_secret", csec),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let at = tok
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");

            // Post-exchange userInfo (MUST succeed to get apiKey + email/phone)
            let ui_base = oauth_str("iflow", "userInfoUrl")
                .unwrap_or("https://iflow.cn/api/oauth/getUserInfo");
            let ui_url = build_url_with_params(ui_base, &[("accessToken", at)])?;
            let ui_resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .get(&ui_url)
                    .header("Accept", "application/json")
                    .send(),
            )
            .await
            .map_err(|_| "Failed to fetch user info: timed out".to_string())?
            .map_err(|e| format!("Failed to fetch user info: {e}"))?;
            if !ui_resp.status().is_success() {
                let err = ui_resp.text().await.unwrap_or_default();
                return Err(format!("Failed to fetch user info: {err}"));
            }
            let result: Value = ui_resp.json().await.map_err(|e| e.to_string())?;
            if result.get("success") != Some(&Value::Bool(true)) {
                let msg = result
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Unknown error");
                return Err(format!("User info request failed: {msg}"));
            }
            let ui = result.get("data").cloned().unwrap_or(json!({}));
            let api_key = ui
                .get("apiKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Empty API key returned from iFlow".to_string())?;
            let email = ui
                .get("email")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    ui.get("phone")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .ok_or_else(|| "Missing account email/phone in user info".to_string())?;
            let display_name = ui
                .get("nickname")
                .or_else(|| ui.get("name"))
                .and_then(Value::as_str);

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            m.insert("apiKey".into(), json!(api_key));
            m.insert("email".into(), json!(email));
            if let Some(dn) = display_name {
                m.insert("displayName".into(), json!(dn));
            }
            Ok(m)
        }
        "cline" | "clinepass" => {
            // Try base64-decoded JSON payload in `code` first, else fallback to HTTP POST
            let decoded_attempt = (|| -> Option<Value> {
                let mut b64 = code.to_string();
                let pad = (4 - (b64.len() % 4)) % 4;
                if pad != 0 {
                    b64.push_str(&"=".repeat(pad));
                }
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&b64)
                    .ok()?;
                let text = String::from_utf8(bytes).ok()?;
                let last_brace = text.rfind('}')?;
                serde_json::from_str::<Value>(&text[..=last_brace]).ok()
            })();
            let (at, rt, email, first_name, last_name, expires_at_str) =
                if let Some(td) = decoded_attempt {
                    (
                        td.get("accessToken")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        td.get("refreshToken")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        td.get("email").and_then(Value::as_str).map(str::to_string),
                        td.get("firstName").cloned(),
                        td.get("lastName").cloned(),
                        td.get("expiresAt")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                } else {
                    let token_url = oauth_str(provider, "tokenExchangeUrl")
                        .or_else(|| oauth_str(provider, "tokenUrl"))
                        .unwrap_or("https://api.cline.bot/api/v1/auth/token");
                    let client = state.http.client_for(token_url, None)?;
                    let resp = tokio::time::timeout(
                        Duration::from_secs(20),
                        client
                            .post(token_url)
                            .header("Content-Type", "application/json")
                            .header("Accept", "application/json")
                            .json(&json!({
                                "grant_type": "authorization_code",
                                "code": code,
                                "client_type": "extension",
                                "redirect_uri": redirect_uri,
                            }))
                            .send(),
                    )
                    .await
                    .map_err(|_| "Cline token exchange timed out".to_string())?
                    .map_err(|e| e.to_string())?;
                    if !resp.status().is_success() {
                        let err = resp.text().await.unwrap_or_default();
                        let label = if provider == "clinepass" {
                            "ClinePass"
                        } else {
                            "Cline"
                        };
                        return Err(format!("{label} token exchange failed: {err}"));
                    }
                    let d: Value = resp.json().await.map_err(|e| e.to_string())?;
                    let inner = d.get("data").unwrap_or(&d);
                    (
                        inner
                            .get("accessToken")
                            .or_else(|| d.get("accessToken"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        inner
                            .get("refreshToken")
                            .or_else(|| d.get("refreshToken"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        inner
                            .get("userInfo")
                            .and_then(|u| u.get("email"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        None,
                        None,
                        inner
                            .get("expiresAt")
                            .or_else(|| d.get("expiresAt"))
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    )
                };
            let expires_in = expires_at_str
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp() - chrono::Utc::now().timestamp())
                .unwrap_or(3600);
            let mut psd = Map::new();
            if let Some(f) = first_name {
                psd.insert("firstName".into(), f);
            }
            if let Some(l) = last_name {
                psd.insert("lastName".into(), l);
            }
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(r) = rt {
                m.insert("refreshToken".into(), json!(r));
            }
            m.insert("expiresIn".into(), json!(expires_in));
            if let Some(em) = email {
                m.insert("email".into(), json!(em));
            }
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(m)
        }
        "gitlab" => {
            let base_url = meta
                .get("baseUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| oauth_str("gitlab", "defaultBaseUrl"))
                .unwrap_or("https://gitlab.com")
                .trim_end_matches('/');
            let cid = meta.get("clientId").and_then(Value::as_str).unwrap_or("");
            let csec = meta
                .get("clientSecret")
                .and_then(Value::as_str)
                .unwrap_or("");
            let token_path = oauth_str("gitlab", "tokenUrlPath").unwrap_or("/oauth/token");
            let user_path = oauth_str("gitlab", "userInfoUrlPath").unwrap_or("/api/v4/user");
            let token_url = format!("{base_url}{token_path}");
            let client = state.http.client_for(&token_url, None)?;
            let mut form = vec![
                ("client_id", cid),
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect_uri),
                ("code_verifier", code_verifier),
            ];
            if !csec.is_empty() {
                form.push(("client_secret", csec));
            }
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&token_url)
                    .header("Accept", "application/json")
                    .form(&form)
                    .send(),
            )
            .await
            .map_err(|_| "GitLab token exchange timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("GitLab token exchange failed: {err}"));
            }
            let tok: Value = resp.json().await.map_err(|e| e.to_string())?;
            let at = tok
                .get("access_token")
                .and_then(Value::as_str)
                .unwrap_or("");
            let user: Value = if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(format!("{base_url}{user_path}"))
                    .header("Authorization", format!("Bearer {at}"))
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    r.json().await.unwrap_or(json!({}))
                } else {
                    json!({})
                }
            } else {
                json!({})
            };

            let mut psd = Map::new();
            psd.insert(
                "username".into(),
                json!(user.get("username").and_then(Value::as_str).unwrap_or("")),
            );
            psd.insert(
                "email".into(),
                json!(user
                    .get("email")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| user.get("public_email").and_then(Value::as_str))
                    .unwrap_or("")),
            );
            psd.insert(
                "name".into(),
                json!(user.get("name").and_then(Value::as_str).unwrap_or("")),
            );
            psd.insert("baseUrl".into(), json!(base_url));
            psd.insert("clientId".into(), json!(cid));
            psd.insert("authKind".into(), json!("oauth"));

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = tok.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = tok.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = tok.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(m)
        }
        "kimchi" => {
            let token = code.trim();
            if token.is_empty() {
                return Err("Missing Kimchi token".to_string());
            }
            let val_url = oauth_str("kimchi", "validationUrl")
                .unwrap_or("https://api.cast.ai/v1/llm/openai/supported-providers");
            let client = state.http.client_for(val_url, None)?;
            let vres = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .get(val_url)
                    .header("Accept", "application/json")
                    .header("Authorization", format!("Bearer {token}"))
                    .send(),
            )
            .await
            .map_err(|_| "Kimchi token validation timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !vres.status().is_success() {
                return Err(format!(
                    "Kimchi token validation failed: {}",
                    vres.status().as_u16()
                ));
            }
            let user: Value = if let Some(u_url) = oauth_str("kimchi", "userInfoUrl") {
                if let Ok(Ok(r)) = tokio::time::timeout(
                    Duration::from_secs(15),
                    client
                        .get(u_url)
                        .header("Accept", "application/json")
                        .header("Authorization", format!("Bearer {token}"))
                        .send(),
                )
                .await
                {
                    if r.status().is_success() {
                        r.json().await.unwrap_or(json!({}))
                    } else {
                        json!({})
                    }
                } else {
                    json!({})
                }
            } else {
                json!({})
            };
            let user_id = match user.get("id") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Number(n)) => n.to_string(),
                _ => String::new(),
            };
            let username = user.get("username").and_then(Value::as_str).unwrap_or("");
            let email = user
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    if user_id.is_empty() {
                        None
                    } else {
                        Some(format!("kimchi-user-{user_id}"))
                    }
                });
            let display_name = user
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(if username.is_empty() {
                    None
                } else {
                    Some(username)
                });
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(token));
            m.insert("refreshToken".into(), Value::Null);
            m.insert("email".into(), json!(email));
            m.insert("displayName".into(), json!(display_name));
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": "browser_token",
                    "userId": user_id,
                    "username": username,
                }),
            );
            Ok(m)
        }
        "trae" => {
            let trimmed = code.trim();
            let looks_cb =
                (trimmed.contains('?') || trimmed.contains('=') || trimmed.contains('&'))
                    && (trimmed.contains("refreshToken") || trimmed.contains("refresh_token"));
            let (access_token, refresh_token, expires_in, auth_method) = if !looks_cb {
                let clean = trimmed
                    .strip_prefix("Cloud-IDE-JWT ")
                    .or_else(|| trimmed.strip_prefix("cloud-ide-jwt "))
                    .or_else(|| trimmed.strip_prefix("Bearer "))
                    .or_else(|| trimmed.strip_prefix("bearer "))
                    .unwrap_or(trimmed)
                    .trim();
                (clean.to_string(), None, 14 * 24 * 60 * 60i64, "imported")
            } else {
                let q = match trimmed.split_once('?') {
                    Some((_, qs)) => qs,
                    None => trimmed.trim_start_matches('#'),
                };
                let pmap: HashMap<String, String> = url::form_urlencoded::parse(q.as_bytes())
                    .into_owned()
                    .collect();
                let pick = |keys: &[&str]| -> Option<String> {
                    keys.iter().find_map(|k| {
                        pmap.get(*k)
                            .map(|v| v.trim().to_string())
                            .filter(|s| !s.is_empty())
                    })
                };
                if let Some(err) = pick(&["error", "error_code", "errorCode"]) {
                    let desc = pick(&["error_description", "error_desc", "message"]);
                    return Err(match desc {
                        Some(d) => format!("Trae auth failed: {err} ({d})"),
                        None => format!("Trae auth failed: {err}"),
                    });
                }
                let rt = pick(&["refreshToken", "refresh_token", "RefreshToken"])
                    .ok_or_else(|| "Trae callback missing refreshToken".to_string())?;
                let _login_host = pick(&[
                    "loginHost",
                    "login_host",
                    "LoginHost",
                    "host",
                    "consoleHost",
                ])
                .ok_or_else(|| "Trae callback missing loginHost".to_string())?;
                let cloudide_tok = pick(&[
                    "x-cloudide-token",
                    "xCloudideToken",
                    "accessToken",
                    "access_token",
                    "token",
                ]);
                let mut last_err = "no successful response".to_string();
                let mut exchanged: Option<(String, String, Option<String>)> = None;
                for &origin in TRAE_API_ORIGINS {
                    let url = format!("{origin}/cloudide/api/v3/trae/oauth/ExchangeToken");
                    let Ok(client) = state.http.client_for(&url, None) else {
                        continue;
                    };
                    let mut req = client
                        .post(&url)
                        .header("Accept", "application/json")
                        .header("Content-Type", "application/json")
                        .header("User-Agent", TRAE_UA)
                        .json(&json!({
                            "ClientID": TRAE_CLIENT_ID,
                            "RefreshToken": rt,
                            "ClientSecret": TRAE_CLIENT_SECRET,
                            "UserID": "",
                        }));
                    if let Some(ct) = &cloudide_tok {
                        req = req.header("x-cloudide-token", ct.as_str());
                    }
                    match tokio::time::timeout(Duration::from_secs(15), req.send()).await {
                        Ok(Ok(res)) if res.status().is_success() => {
                            if let Ok(data) = res.json::<Value>().await {
                                if let Some(at) = extract_json_path(
                                    &data,
                                    &[
                                        &["Result", "AccessToken"],
                                        &["Result", "accessToken"],
                                        &["result", "access_token"],
                                        &["accessToken"],
                                    ],
                                ) {
                                    let new_rt = extract_json_path(
                                        &data,
                                        &[
                                            &["Result", "RefreshToken"],
                                            &["result", "refresh_token"],
                                            &["refreshToken"],
                                        ],
                                    )
                                    .unwrap_or_else(|| rt.clone());
                                    let exp_at = extract_json_path(
                                        &data,
                                        &[
                                            &["Result", "ExpiresAt"],
                                            &["Result", "expiresAt"],
                                            &["result", "expires_at"],
                                            &["expiresAt"],
                                        ],
                                    );
                                    exchanged = Some((at, new_rt, exp_at));
                                    break;
                                }
                                last_err = format!("{url} missing AccessToken");
                            }
                        }
                        Ok(Ok(res)) => last_err = format!("{url} HTTP {}", res.status().as_u16()),
                        Ok(Err(e)) => last_err = format!("{url} {e}"),
                        Err(_) => last_err = format!("{url} timed out"),
                    }
                }
                let Some((at, new_rt, exp_at)) = exchanged else {
                    return Err(format!("Trae ExchangeToken failed: {last_err}"));
                };
                let exp_secs = exp_at
                    .and_then(|s| s.parse::<i64>().ok())
                    .map(|ts| (ts - chrono::Utc::now().timestamp()).max(60))
                    .unwrap_or(14 * 24 * 60 * 60);
                (at, Some(new_rt), exp_secs, "oauth")
            };

            // Post-exchange GetUserInfo across allowed origins
            let mut ui_email: Option<String> = None;
            let mut ui_name: Option<String> = None;
            let mut ui_ai_region: Option<String> = None;
            let mut ui_region: Option<String> = None;
            let mut ui_tenant: Option<String> = None;
            let mut ui_user_id: Option<String> = None;
            for &origin in TRAE_API_ORIGINS {
                let url = format!("{origin}/cloudide/api/v3/trae/GetUserInfo");
                let Ok(client) = state.http.client_for(&url, None) else {
                    continue;
                };
                if let Ok(Ok(res)) = tokio::time::timeout(
                    Duration::from_secs(10),
                    client
                        .post(&url)
                        .header("Accept", "application/json")
                        .header("Content-Type", "application/json")
                        .header("User-Agent", TRAE_UA)
                        .header("x-cloudide-token", &access_token)
                        .json(&json!({}))
                        .send(),
                )
                .await
                {
                    if res.status().is_success() {
                        if let Ok(data) = res.json::<Value>().await {
                            ui_email = extract_json_path(
                                &data,
                                &[
                                    &["Result", "NonPlainTextEmail"],
                                    &["Result", "Email"],
                                    &["Result", "email"],
                                    &["email"],
                                    &["data", "email"],
                                ],
                            );
                            ui_name = extract_json_path(
                                &data,
                                &[
                                    &["Result", "ScreenName"],
                                    &["Result", "Nickname"],
                                    &["Result", "Name"],
                                    &["result", "nickname"],
                                    &["nickname"],
                                    &["name"],
                                ],
                            );
                            ui_ai_region = extract_json_path(
                                &data,
                                &[
                                    &["Result", "AIRegion"],
                                    &["Result", "aiRegion"],
                                    &["aiRegion"],
                                ],
                            );
                            ui_region = extract_json_path(
                                &data,
                                &[&["Result", "Region"], &["Result", "region"], &["region"]],
                            );
                            ui_tenant = extract_json_path(
                                &data,
                                &[
                                    &["Result", "TenantID"],
                                    &["Result", "tenantId"],
                                    &["tenantId"],
                                ],
                            );
                            ui_user_id = extract_json_path(
                                &data,
                                &[&["Result", "UserID"], &["Result", "userId"], &["userId"]],
                            );
                            break;
                        }
                    }
                }
            }
            let ai_region = ui_ai_region.unwrap_or_else(|| "US-East".to_string());
            let r_low = ai_region.to_ascii_lowercase();
            let scope = if r_low == "sg" || r_low.contains("singapore") {
                "marscode-sg"
            } else if r_low == "cn" || r_low.contains("cn") || r_low.contains("china") {
                "marscode-cn"
            } else {
                "marscode-us"
            };
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(access_token));
            m.insert("refreshToken".into(), json!(refresh_token));
            m.insert("expiresIn".into(), json!(expires_in));
            if let Some(em) = ui_email {
                m.insert("email".into(), json!(em));
            }
            if let Some(nm) = ui_name {
                m.insert("displayName".into(), json!(nm));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": auth_method,
                    "aiRegion": ai_region,
                    "region": ui_region.unwrap_or_else(|| ai_region.clone()),
                    "tenant": ui_tenant.unwrap_or_else(|| "marscode".to_string()),
                    "userId": ui_user_id.unwrap_or_default(),
                    "scope": scope,
                    "webId": "",
                    "bizUserId": "",
                    "userUniqueId": "",
                    "appLanguage": "en",
                    "appVersion": TRAE_APP_VERSION,
                    "userRegion": if ai_region == "SG" { "SG" } else { "US" },
                    "userIdentity": "Free",
                }),
            );
            Ok(m)
        }
        "windsurf" => {
            let trimmed = code.trim();
            let looks_cb = trimmed.contains('?') || trimmed.contains("access_token=");
            let register_user = |fb_token: String| async move {
                let url = format!(
                    "{WINDSURF_REGISTER_BASE}/exa.seat_management_pb.SeatManagementService/RegisterUser"
                );
                let client = state.http.client_for(&url, None)?;
                let res = tokio::time::timeout(
                    Duration::from_secs(20),
                    client
                        .post(&url)
                        .header("Accept", "application/json")
                        .header("Content-Type", "application/json")
                        .header("User-Agent", WINDSURF_UA)
                        .json(&json!({ "firebase_id_token": fb_token }))
                        .send(),
                )
                .await
                .map_err(|_| "Windsurf RegisterUser timed out".to_string())?
                .map_err(|e| e.to_string())?;
                if !res.status().is_success() {
                    let st = res.status().as_u16();
                    let txt: String = res
                        .text()
                        .await
                        .unwrap_or_default()
                        .chars()
                        .take(200)
                        .collect();
                    return Err(format!(
                        "Windsurf /exa.seat_management_pb.SeatManagementService/RegisterUser HTTP {st}: {txt}"
                    ));
                }
                let data: Value = res
                    .json()
                    .await
                    .map_err(|_| "Windsurf RegisterUser invalid JSON".to_string())?;
                let api_key = extract_json_path(&data, &[&["apiKey"], &["api_key"]])
                    .ok_or_else(|| "Windsurf RegisterUser missing apiKey".to_string())?;
                let api_server =
                    extract_json_path(&data, &[&["apiServerUrl"], &["api_server_url"]])
                        .unwrap_or_else(|| WINDSURF_DEFAULT_API_SERVER.to_string());
                Ok::<(String, String), String>((api_key, api_server))
            };

            let (access_token, api_server_url, fb_tok, auth_method) = if !looks_cb {
                let clean = trimmed
                    .strip_prefix("Bearer ")
                    .or_else(|| trimmed.strip_prefix("bearer "))
                    .unwrap_or(trimmed)
                    .trim();
                if clean.starts_with("sk-ws-") {
                    (
                        clean.to_string(),
                        WINDSURF_DEFAULT_API_SERVER.to_string(),
                        None,
                        "imported",
                    )
                } else {
                    let (ak, srv) = register_user(clean.to_string()).await?;
                    (ak, srv, Some(clean.to_string()), "imported")
                }
            } else {
                let q = match trimmed.split_once('?') {
                    Some((_, qs)) => qs,
                    None => trimmed.trim_start_matches('#'),
                };
                let pmap: HashMap<String, String> = url::form_urlencoded::parse(q.as_bytes())
                    .into_owned()
                    .collect();
                if let Some(err) = pmap.get("error").filter(|s| !s.is_empty()) {
                    let desc = pmap.get("error_description").filter(|s| !s.is_empty());
                    return Err(match desc {
                        Some(d) => format!("Windsurf auth failed: {err} ({d})"),
                        None => format!("Windsurf auth failed: {err}"),
                    });
                }
                let fb = pmap
                    .get("access_token")
                    .or_else(|| pmap.get("token"))
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| "Windsurf callback missing access_token".to_string())?;
                if !cb_state.is_empty() {
                    if let Some(st) = pmap.get("state").filter(|s| !s.is_empty()) {
                        if st != cb_state {
                            return Err("Windsurf callback state mismatch".to_string());
                        }
                    }
                }
                let (ak, srv) = register_user(fb.clone()).await?;
                (ak, srv, Some(fb), "oauth")
            };

            // Best-effort GetOneTimeAuthToken -> GetCurrentUser
            let mut ui_email: Option<String> = None;
            let mut ui_name: Option<String> = None;
            if let Some(fb) = &fb_tok {
                let base = api_server_url.trim_end_matches('/');
                let ot_url = format!(
                    "{base}/exa.seat_management_pb.SeatManagementService/GetOneTimeAuthToken"
                );
                if let Ok(client) = state.http.client_for(&ot_url, None) {
                    if let Ok(Ok(r1)) = tokio::time::timeout(
                        Duration::from_secs(10),
                        client
                            .post(&ot_url)
                            .header("Accept", "application/json")
                            .header("Content-Type", "application/json")
                            .header("User-Agent", WINDSURF_UA)
                            .json(&json!({ "firebaseIdToken": fb }))
                            .send(),
                    )
                    .await
                    {
                        if r1.status().is_success() {
                            if let Ok(d1) = r1.json::<Value>().await {
                                if let Some(auth_tok) =
                                    extract_json_path(&d1, &[&["authToken"], &["auth_token"]])
                                {
                                    let cu_url = format!("{base}/exa.seat_management_pb.SeatManagementService/GetCurrentUser");
                                    if let Ok(Ok(r2)) = tokio::time::timeout(
                                        Duration::from_secs(10),
                                        client
                                            .post(&cu_url)
                                            .header("Accept", "application/json")
                                            .header("Content-Type", "application/json")
                                            .header("User-Agent", WINDSURF_UA)
                                            .json(&json!({ "authToken": auth_tok, "includeSubscription": true }))
                                            .send(),
                                    )
                                    .await
                                    {
                                        if r2.status().is_success() {
                                            if let Ok(d2) = r2.json::<Value>().await {
                                                let u = d2.get("user").unwrap_or(&d2);
                                                ui_email = extract_json_path(u, &[&["email"]]);
                                                ui_name = extract_json_path(u, &[&["name"]]);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(access_token));
            m.insert("refreshToken".into(), Value::Null);
            m.insert("expiresIn".into(), Value::Null);
            if let Some(em) = ui_email {
                m.insert("email".into(), json!(em));
            }
            if let Some(nm) = ui_name {
                m.insert("displayName".into(), json!(nm));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": auth_method,
                    "apiServerUrl": api_server_url,
                    "firebaseIdToken": fb_tok,
                }),
            );
            Ok(m)
        }
        "zed" => {
            let raw = code.trim();
            if raw.is_empty() {
                return Err("Missing Zed callback URL".to_string());
            }
            let data: HashMap<String, String> =
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(raw) {
                    obj.into_iter()
                        .filter_map(|(k, v)| match v {
                            Value::String(s) => Some((k, s)),
                            Value::Number(n) => Some((k, n.to_string())),
                            _ => None,
                        })
                        .collect()
                } else {
                    let qs = if let Ok(u) = url::Url::parse(raw) {
                        u.query().unwrap_or("").to_string()
                    } else if let Some((_, q)) = raw.split_once('?') {
                        q.to_string()
                    } else {
                        raw.trim_start_matches('?').to_string()
                    };
                    url::form_urlencoded::parse(qs.as_bytes())
                        .into_owned()
                        .collect()
                };
            let user_id = data
                .get("user_id")
                .or_else(|| data.get("userId"))
                .filter(|s| !s.is_empty())
                .cloned()
                .ok_or_else(|| "Zed callback must include user_id and access_token".to_string())?;
            let enc_token = data
                .get("access_token")
                .or_else(|| data.get("accessToken"))
                .or_else(|| data.get("token"))
                .filter(|s| !s.is_empty())
                .cloned()
                .ok_or_else(|| "Zed callback must include user_id and access_token".to_string())?;
            let access_token = zed_decrypt_rsa_token(&enc_token, code_verifier).await?;
            let system_id = meta
                .get("systemId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let user_info =
                fetch_zed_authenticated_user(state, &user_id, &access_token, Some(&system_id))
                    .await
                    .ok();
            let org_id = resolve_zed_organization_id(None, user_info.as_ref());
            let email = user_info
                .as_ref()
                .and_then(|u| u.get("email").and_then(Value::as_str))
                .map(str::to_string);
            let name = user_info
                .as_ref()
                .and_then(|u| {
                    u.get("name")
                        .or_else(|| u.get("display_name"))
                        .and_then(Value::as_str)
                })
                .map(str::to_string);

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(access_token));
            m.insert("refreshToken".into(), Value::Null);
            m.insert("expiresIn".into(), Value::Null);
            if let Some(em) = email {
                m.insert("email".into(), json!(em));
            }
            if let Some(nm) = name {
                m.insert("displayName".into(), json!(nm));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": "oauth",
                    "userId": user_id,
                    "systemId": system_id,
                    "organizationId": org_id,
                }),
            );
            Ok(m)
        }
        _ => Err(format!("Unknown provider: {provider}")),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Device Code Request & Poll (all 17 device-code providers)
// ─────────────────────────────────────────────────────────────────────────────

fn build_kimi_headers(device_id: &str) -> [(&'static str, String); 5] {
    let os_label = if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(windows) {
        "Windows"
    } else if cfg!(target_os = "linux") {
        "Linux"
    } else {
        std::env::consts::OS
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown".to_string());
    let resolved_id = if device_id.trim().is_empty() {
        format!("kimi-{}", chrono::Utc::now().timestamp_millis())
    } else {
        device_id.trim().to_string()
    };
    [
        ("X-Msh-Platform", "9router".to_string()),
        ("X-Msh-Version", env!("CARGO_PKG_VERSION").to_string()),
        ("X-Msh-Device-Name", host),
        ("X-Msh-Device-Model", format!("{os_label} {arch}")),
        ("X-Msh-Device-Id", resolved_id),
    ]
}

fn kimi_client_id() -> String {
    std::env::var("KIMI_CODING_OAUTH_CLIENT_ID")
        .or_else(|_| std::env::var("KIMI_OAUTH_CLIENT_ID"))
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| registry::transport("kimi").and_then(|t| t.client_id.clone()))
        .or_else(|| oauth_str("kimi", "clientId").map(str::to_string))
        .unwrap_or_else(|| "17e5f671-d194-4dfb-9706-5516cb48c098".to_string())
}

fn glm_is_success_code(code: Option<&Value>) -> bool {
    match code {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_i64().is_some_and(|v| v == 0 || v == 200),
        Some(Value::String(s)) => s == "0" || s == "200",
        _ => false,
    }
}

fn relative_seconds_from_epoch(val: Option<&Value>) -> Option<i64> {
    let raw = val.and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
    })?;
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let ms = if raw > 1e12 {
        raw as i64
    } else {
        (raw * 1000.0) as i64
    };
    let secs = (ms - chrono::Utc::now().timestamp_millis()) / 1000;
    if secs > 0 {
        Some(secs)
    } else {
        None
    }
}

async fn opendesign_request_json(
    state: &AppState,
    url: &str,
    method: reqwest::Method,
    auth_token: Option<&str>,
    body: Option<&Value>,
) -> Result<(bool, u16, Value), String> {
    let client = state.http.client_for(url, None)?;
    for attempt in 0..3u64 {
        let mut req = client
            .request(method.clone(), url)
            .header("Accept", "application/json")
            .header("User-Agent", OPENDESIGN_UA);
        if let Some(tok) = auth_token {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        if let Some(b) = body {
            req = req.header("Content-Type", "application/json").json(b);
        }
        match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
            Ok(Ok(resp)) => {
                let status = resp.status().as_u16();
                let ok = resp.status().is_success();
                let text = resp.text().await.unwrap_or_default();
                let parsed = if text.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_str(&text).unwrap_or_else(|_| json!({ "text": text }))
                };
                let transient = matches!(status, 502..=504 | 520..=524);
                if !transient || attempt >= 2 {
                    return Ok((ok, status, parsed));
                }
            }
            Ok(Err(e)) => {
                if attempt >= 2 {
                    return Err(e.to_string());
                }
            }
            Err(_) => {
                if attempt >= 2 {
                    return Err("OpenDesign request timed out".to_string());
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500 * (attempt + 1))).await;
    }
    Err("OpenDesign request failed".to_string())
}

async fn request_device_code(
    state: &AppState,
    provider: &str,
    code_challenge: &str,
    q: &HashMap<String, String>,
) -> Result<Value, String> {
    match provider {
        "github" => {
            let url = oauth_str("github", "deviceCodeUrl")
                .unwrap_or("https://github.com/login/device/code");
            let cid = oauth_str("github", "clientId").unwrap_or("Iv1.b507a08c87ecfe98");
            let scopes = oauth_str("github", "scopes").unwrap_or("read:user");
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Accept", "application/json")
                    .form(&[("client_id", cid), ("scope", scopes)])
                    .send(),
            )
            .await
            .map_err(|_| "Device code request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Device code request failed: {err}"));
            }
            resp.json::<Value>().await.map_err(|e| e.to_string())
        }
        "kiro" => {
            let region = q
                .get("region")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or("us-east-1");
            assert_valid_aws_region(region)?;
            let start_url = q
                .get("start_url")
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .or_else(|| oauth_str("kiro", "startUrl"))
                .unwrap_or("https://view.awsapps.com/start");
            let auth_method = if q.get("auth_method").map(String::as_str) == Some("idc") {
                "idc"
            } else {
                "builder-id"
            };
            let reg_url = format!("https://oidc.{region}.amazonaws.com/client/register");
            let dev_url = format!("https://oidc.{region}.amazonaws.com/device_authorization");
            let cfg = registry::oauth_config("kiro");
            let client_name = cfg
                .and_then(|c| c.get("clientName"))
                .and_then(Value::as_str)
                .unwrap_or("kiro-oauth-client");
            let client_type = cfg
                .and_then(|c| c.get("clientType"))
                .and_then(Value::as_str)
                .unwrap_or("public");
            let scopes = cfg
                .and_then(|c| c.get("scopes"))
                .cloned()
                .unwrap_or_else(|| {
                    json!([
                        "codewhisperer:completions",
                        "codewhisperer:analysis",
                        "codewhisperer:conversations"
                    ])
                });
            let grant_types = cfg
                .and_then(|c| c.get("grantTypes"))
                .cloned()
                .unwrap_or_else(|| {
                    json!([
                        "urn:ietf:params:oauth:grant-type:device_code",
                        "refresh_token"
                    ])
                });
            let issuer_url = cfg
                .and_then(|c| c.get("issuerUrl"))
                .and_then(Value::as_str)
                .unwrap_or("https://identitycenter.amazonaws.com/ssoins-722374e8c3c8e6c6");

            let client = state.http.client_for(&reg_url, None)?;
            let reg_res = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&reg_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&json!({
                        "clientName": client_name,
                        "clientType": client_type,
                        "scopes": scopes,
                        "grantTypes": grant_types,
                        "issuerUrl": issuer_url,
                    }))
                    .send(),
            )
            .await
            .map_err(|_| "Client registration timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !reg_res.status().is_success() {
                let err = reg_res.text().await.unwrap_or_default();
                return Err(format!("Client registration failed: {err}"));
            }
            let client_info: Value = reg_res.json().await.map_err(|e| e.to_string())?;
            let cid = client_info
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("");
            let csec = client_info
                .get("clientSecret")
                .and_then(Value::as_str)
                .unwrap_or("");

            let dev_res = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&dev_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&json!({
                        "clientId": cid,
                        "clientSecret": csec,
                        "startUrl": start_url,
                    }))
                    .send(),
            )
            .await
            .map_err(|_| "Device authorization timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !dev_res.status().is_success() {
                let err = dev_res.text().await.unwrap_or_default();
                return Err(format!("Device authorization failed: {err}"));
            }
            let dd: Value = dev_res.json().await.map_err(|e| e.to_string())?;
            Ok(json!({
                "device_code": dd.get("deviceCode"),
                "user_code": dd.get("userCode"),
                "verification_uri": dd.get("verificationUri"),
                "verification_uri_complete": dd.get("verificationUriComplete"),
                "expires_in": dd.get("expiresIn"),
                "interval": dd.get("interval").and_then(Value::as_i64).unwrap_or(5),
                "_clientId": cid,
                "_clientSecret": csec,
                "_region": region,
                "_authMethod": auth_method,
                "_startUrl": start_url,
            }))
        }
        "kimi" => {
            let url = oauth_str("kimi", "deviceCodeUrl")
                .unwrap_or("https://auth.kimi.com/api/oauth/device_authorization");
            let cid = kimi_client_id();
            let device_id = uuid::Uuid::new_v4().to_string();
            let client = state.http.client_for(url, None)?;
            let mut req = client
                .post(url)
                .header("Accept", "application/json")
                .form(&[("client_id", cid.as_str())]);
            for (k, v) in build_kimi_headers(&device_id) {
                req = req.header(k, v);
            }
            let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
                .await
                .map_err(|_| "Device code request timed out".to_string())?
                .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Device code request failed: {err}"));
            }
            let data: Value = resp.json().await.map_err(|e| e.to_string())?;
            let auth_dev_url = oauth_str("kimi", "authorizeDeviceUrl")
                .unwrap_or("https://www.kimi.com/code/authorize_device");
            let user_code = data.get("user_code").and_then(Value::as_str).unwrap_or("");
            let ver_uri = data
                .get("verification_uri")
                .and_then(Value::as_str)
                .unwrap_or(auth_dev_url);
            let ver_complete = data
                .get("verification_uri_complete")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("{auth_dev_url}?user_code={user_code}"));
            Ok(json!({
                "device_code": data.get("device_code"),
                "user_code": user_code,
                "verification_uri": ver_uri,
                "verification_uri_complete": ver_complete,
                "expires_in": data.get("expires_in"),
                "interval": data.get("interval").and_then(Value::as_i64).unwrap_or(5),
                "_kimiDeviceId": device_id,
            }))
        }
        "kilocode" => {
            let url = oauth_str("kilocode", "initiateUrl")
                .unwrap_or("https://api.kilo.ai/api/device-auth/codes");
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .send(),
            )
            .await
            .map_err(|_| "Device auth initiation timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                if resp.status().as_u16() == 429 {
                    return Err(
                        "Too many pending authorization requests. Please try again later."
                            .to_string(),
                    );
                }
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Device auth initiation failed: {err}"));
            }
            let data: Value = resp.json().await.map_err(|e| e.to_string())?;
            Ok(json!({
                "device_code": data.get("code"),
                "user_code": data.get("code"),
                "verification_uri": data.get("verificationUrl"),
                "verification_uri_complete": data.get("verificationUrl"),
                "expires_in": data.get("expiresIn").and_then(Value::as_i64).unwrap_or(300),
                "interval": 3,
            }))
        }
        "codebuddy-cn" | "codebuddy-intl" => {
            let is_intl = provider == "codebuddy-intl";
            let state_url = oauth_str(provider, "stateUrl").unwrap_or(if is_intl {
                "https://www.codebuddy.ai/v2/plugin/auth/state"
            } else {
                "https://copilot.tencent.com/v2/plugin/auth/state"
            });
            let platform =
                oauth_str(provider, "platform").unwrap_or(if is_intl { "ide" } else { "CLI" });
            let ua = oauth_str(provider, "userAgent").unwrap_or(if is_intl {
                "IDE/2.63.2 CodeBuddy/2.63.2"
            } else {
                "CLI/2.63.2 CodeBuddy/2.63.2"
            });
            let domain = if is_intl {
                "www.codebuddy.ai"
            } else {
                "copilot.tencent.com"
            };
            let poll_interval = registry::oauth_config(provider)
                .and_then(|o| o.get("pollInterval"))
                .and_then(Value::as_i64)
                .unwrap_or(5000);
            let full_url = format!("{state_url}?platform={platform}");
            let client = state.http.client_for(&full_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&full_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .header("User-Agent", ua)
                    .header("X-Requested-With", "XMLHttpRequest")
                    .header("X-Domain", domain)
                    .header("X-No-Authorization", "true")
                    .header("X-No-User-Id", "true")
                    .header("X-Product", "SaaS")
                    .body("{}")
                    .send(),
            )
            .await
            .map_err(|_| "CodeBuddy state request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                let label = if is_intl {
                    "CodeBuddy Intl"
                } else {
                    "CodeBuddy"
                };
                return Err(format!("{label} state request failed: {err}"));
            }
            let data: Value = resp.json().await.map_err(|e| e.to_string())?;
            let st = data
                .get("data")
                .and_then(|d| d.get("state"))
                .and_then(Value::as_str);
            let auth_url = data
                .get("data")
                .and_then(|d| d.get("authUrl"))
                .and_then(Value::as_str);
            if data.get("code").and_then(Value::as_i64) != Some(0)
                || st.is_none()
                || auth_url.is_none()
            {
                let msg = data
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("missing state/authUrl");
                let label = if is_intl {
                    "CodeBuddy Intl"
                } else {
                    "CodeBuddy"
                };
                return Err(format!("{label} state error: {msg}"));
            }
            Ok(json!({
                "device_code": st,
                "verification_uri": auth_url,
                "user_code": "",
                "interval": poll_interval / 1000,
                "_isCodeBuddy": true,
            }))
        }
        "qoder" | "qoder-cn" => {
            let login_url = oauth_str(provider, "loginUrl").unwrap_or(if provider == "qoder-cn" {
                "https://qoder.com.cn/device/selectAccounts"
            } else {
                "https://qoder.com/device/selectAccounts"
            });
            let (verifier, challenge, _) = generate_pkce(32);
            let nonce = uuid::Uuid::new_v4().to_string();
            let machine_id = uuid::Uuid::new_v4().to_string();
            let ver_complete = build_url_with_params(
                login_url,
                &[
                    ("challenge", &challenge),
                    ("challenge_method", "S256"),
                    ("machine_id", &machine_id),
                    ("nonce", &nonce),
                ],
            )?;
            let user_code: String = nonce
                .chars()
                .take(8)
                .collect::<String>()
                .to_ascii_uppercase();
            Ok(json!({
                "device_code": nonce,
                "user_code": user_code,
                "verification_uri": login_url,
                "verification_uri_complete": ver_complete,
                "expires_in": 300,
                "interval": 2,
                "codeVerifier": verifier,
                "_qoderNonce": nonce,
                "_qoderMachineId": machine_id,
            }))
        }
        "grok-cli" => {
            let url = oauth_str("grok-cli", "deviceCodeUrl")
                .unwrap_or("https://auth.x.ai/oauth2/device/code");
            let cid = oauth_str("grok-cli", "clientId").unwrap_or(XAI_DEFAULT_CLIENT_ID);
            let scope = oauth_str("grok-cli", "scope").unwrap_or(
                "openid profile email offline_access grok-cli:access api:access conversations:read conversations:write",
            );
            let mut form = vec![("client_id", cid), ("scope", scope)];
            if let Some(referrer) = oauth_str("grok-cli", "referrer") {
                form.push(("referrer", referrer));
            }
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Accept", "application/json")
                    .header("User-Agent", GROK_CLI_PAGER_UA)
                    .form(&form)
                    .send(),
            )
            .await
            .map_err(|_| "Grok CLI device code request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Grok CLI device code request failed: {err}"));
            }
            resp.json::<Value>().await.map_err(|e| e.to_string())
        }
        "muse" => {
            let url = oauth_str("muse", "deviceCodeUrl")
                .unwrap_or("https://auth.meta.com/oidc/device/authorization/");
            let cid = oauth_str("muse", "clientId").unwrap_or("1031625952748946");
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Accept", "application/json")
                    .header("x-api-version", MUSE_API_VERSION)
                    .form(&[("client_id", cid)])
                    .send(),
            )
            .await
            .map_err(|_| "Muse Code device code request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Muse Code device code request failed: {err}"));
            }
            resp.json::<Value>().await.map_err(|e| e.to_string())
        }
        "glm" => {
            let init_url = oauth_str("glm", "cliInitUrl")
                .unwrap_or("https://zcode.z.ai/api/v1/oauth/cli/init");
            let pid = oauth_str("glm", "providerId").unwrap_or("zai");
            let mut rnd = [0u8; 32];
            rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
            let poll_token = hex::encode(rnd);
            let client = state.http.client_for(init_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(init_url)
                    .header("Content-Type", "application/json")
                    .header("Authorization", format!("Bearer {poll_token}"))
                    .json(&json!({ "provider": pid }))
                    .send(),
            )
            .await
            .map_err(|_| "ZCode OAuth init timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("ZCode OAuth init failed: {err}"));
            }
            let payload: Value = resp.json().await.map_err(|e| e.to_string())?;
            if !glm_is_success_code(payload.get("code"))
                || payload.get("data").is_none_or(Value::is_null)
            {
                let msg = payload
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("ZCode OAuth init returned no data");
                return Err(msg.to_string());
            }
            let data = &payload["data"];
            let flow_id = data.get("flow_id").and_then(Value::as_str).unwrap_or("");
            let auth_url = data
                .get("authorize_url")
                .and_then(Value::as_str)
                .unwrap_or("");
            if flow_id.is_empty() || auth_url.is_empty() {
                return Err("ZCode OAuth init response missing flow_id/authorize_url".to_string());
            }
            let expires_in = relative_seconds_from_epoch(data.get("expires_at")).unwrap_or(300);
            let interval = data
                .get("poll_interval_sec")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(3);
            Ok(json!({
                "device_code": flow_id,
                "verification_uri": auth_url,
                "expires_in": expires_in,
                "interval": interval,
                "_zcodePollToken": poll_token,
            }))
        }
        "nous" => {
            let url = oauth_str("nous", "deviceCodeUrl")
                .unwrap_or("https://portal.nousresearch.com/api/oauth/device/code");
            let cid = oauth_str("nous", "clientId").unwrap_or("hermes-cli");
            let scope =
                oauth_str("nous", "scope").unwrap_or("inference:invoke inference:mint_agent_key");
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Accept", "application/json")
                    .form(&[("client_id", cid), ("scope", scope)])
                    .send(),
            )
            .await
            .map_err(|_| "Nous device code request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let err = resp.text().await.unwrap_or_default();
                return Err(format!("Nous device code request failed: {err}"));
            }
            let data: Value = resp.json().await.map_err(|e| e.to_string())?;
            Ok(json!({
                "device_code": data.get("device_code"),
                "user_code": data.get("user_code"),
                "verification_uri": data.get("verification_uri"),
                "verification_uri_complete": data.get("verification_uri_complete"),
                "expires_in": data.get("expires_in"),
                "interval": data.get("interval"),
            }))
        }
        "opencode-go" | "opencode-zen" => {
            let server = oauth_str("opencode-go", "server")
                .unwrap_or("https://opencode.ai/console")
                .trim_end_matches('/');
            let url = oauth_str("opencode-go", "deviceCodeUrl")
                .unwrap_or("https://opencode.ai/console/auth/device/code");
            let cid = oauth_str("opencode-go", "clientId").unwrap_or("opencode-cli");
            let ua = oauth_str("opencode-go", "userAgent").unwrap_or("opencode/1.18.31");
            let client = state.http.client_for(url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .header("User-Agent", ua)
                    .json(&json!({ "client_id": cid, "supports_org_scope": true }))
                    .send(),
            )
            .await
            .map_err(|_| "OpenCode device sign-in timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                let st = resp.status().as_u16();
                let err: String = resp
                    .text()
                    .await
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                return Err(format!("OpenCode device sign-in failed (HTTP {st}): {err}"));
            }
            let data: Value = resp.json().await.map_err(|e| e.to_string())?;
            let dev_code = data
                .get("device_code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "OpenCode device sign-in response is missing device_code".to_string()
                })?;
            let abs_url = |v: Option<&str>| -> Option<String> {
                let s = v?.trim();
                if s.is_empty() {
                    return None;
                }
                url::Url::parse(&format!("{server}/"))
                    .ok()
                    .and_then(|b| b.join(s).ok())
                    .map(|u| u.to_string())
                    .or_else(|| Some(s.to_string()))
            };
            let ver_uri = abs_url(data.get("verification_uri").and_then(Value::as_str));
            let ver_complete = abs_url(
                data.get("verification_uri_complete")
                    .or_else(|| data.get("verification_uri"))
                    .and_then(Value::as_str),
            );
            Ok(json!({
                "device_code": dev_code,
                "user_code": data.get("user_code"),
                "verification_uri": ver_uri,
                "verification_uri_complete": ver_complete,
                "expires_in": data.get("expires_in").and_then(Value::as_i64).unwrap_or(600),
                "interval": data.get("interval").and_then(Value::as_i64).unwrap_or(5),
            }))
        }
        "opendesign-go" => {
            let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "9router".to_string());
            let (ok, status, body) = opendesign_request_json(
                state,
                &format!("{OPENDESIGN_API_BASE}/cli/device-authorizations"),
                reqwest::Method::POST,
                None,
                Some(&json!({
                    "cliVersion": "9router",
                    "host": host,
                    "profile": "prod",
                })),
            )
            .await?;
            if !ok {
                let detail = body
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .or_else(|| body.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                };
                return Err(format!("OpenDesign sign-in failed (HTTP {status}){suffix}"));
            }
            let device_id = body
                .get("deviceId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let device_secret = body
                .get("deviceSecret")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let activation_url = body
                .get("activationUrl")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (Some(did), Some(dsec), Some(act)) = (device_id, device_secret, activation_url)
            else {
                return Err("OpenDesign sign-in response is missing device credentials".to_string());
            };
            let expires_in = body
                .get("expiresAt")
                .and_then(Value::as_str)
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| (dt.timestamp() - chrono::Utc::now().timestamp()).max(1))
                .unwrap_or(600);
            let poll_secs = body
                .get("pollIntervalSeconds")
                .and_then(Value::as_f64)
                .filter(|&n| n.is_finite() && n > 0.0)
                .map(|n| n as i64)
                .unwrap_or(2);
            Ok(json!({
                "device_code": did,
                "user_code": body.get("userCode").and_then(Value::as_str).map(str::trim),
                "verification_uri": act,
                "verification_uri_complete": act,
                "expires_in": expires_in,
                "interval": poll_secs,
                "_deviceSecret": dsec,
            }))
        }
        "minimax-code" | "minimax-code-global" => {
            if code_challenge.is_empty() {
                return Err("MiniMax Code sign-in requires a PKCE code challenge".to_string());
            }
            let account = if provider == "minimax-code-global" {
                "https://account.minimax.io"
            } else {
                "https://account.minimax.cn"
            };
            let dev_url = format!("{account}/oauth2/device/code");
            let client = state.http.client_for(&dev_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .post(&dev_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("client_id", "mcode-public"),
                        ("scope", "agent.default"),
                        ("audience", "agent-backend"),
                        ("code_challenge", code_challenge),
                        ("code_challenge_method", "S256"),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "MiniMax device code request timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            let user_code = body
                .get("user_code")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let dev_code = body
                .get("device_code")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let uri = body
                .get("verification_uri_complete")
                .or_else(|| body.get("verification_uri"))
                .or_else(|| body.get("verification_url"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let (Some(uc), Some(uri)) = (user_code, uri) else {
                return Err(format!(
                    "MiniMax device code response unusable (HTTP {status})"
                ));
            };
            let poll_by_user = dev_code.is_none();
            let expires_in = body
                .get("expires_in")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .or_else(|| {
                    body.get("expired_in")
                        .and_then(Value::as_i64)
                        .filter(|&v| v > 0)
                        .map(|v| {
                            if v < 1_000_000_000_000 {
                                v
                            } else {
                                ((v - chrono::Utc::now().timestamp_millis() + 999) / 1000).max(1)
                            }
                        })
                })
                .unwrap_or(600);
            let interval = match body
                .get("interval")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
            {
                None => 5,
                Some(i) if !poll_by_user => i,
                Some(i) if i >= 60 => (i + 500) / 1000,
                Some(i) => i,
            };
            Ok(json!({
                "device_code": dev_code.unwrap_or(uc),
                "user_code": uc,
                "verification_uri": uri,
                "expires_in": expires_in,
                "interval": interval,
                "_minimaxPollByUser": poll_by_user,
            }))
        }
        _ => Err(format!(
            "Provider {provider} does not support device code flow"
        )),
    }
}

enum PollOutcome {
    Success(Map<String, Value>),
    Pending {
        error: String,
        error_description: Option<String>,
        pending: bool,
        fatal: bool,
    },
}

async fn fetch_kiro_profile_arn(state: &AppState, access_token: &str) -> Option<String> {
    if access_token.is_empty() {
        return None;
    }
    let url = "https://codewhisperer.us-east-1.amazonaws.com/ListAvailableProfiles";
    let client = state.http.client_for(url, None).ok()?;
    let id_headers = build_kiro_identity_headers(access_token, "runtime");
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {access_token}"))
        .json(&json!({ "maxResults": 10 }));
    for (k, v) in &id_headers {
        req = req.header(*k, v.as_str());
    }
    let resp = tokio::time::timeout(Duration::from_secs(15), req.send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    data.get("profiles")?.as_array()?.iter().find_map(|p| {
        p.get("arn")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

async fn glm_fetch_business_json(
    state: &AppState,
    url: &str,
    method: reqwest::Method,
    auth_token: Option<&str>,
    body: Option<&Value>,
    label: &str,
) -> Result<Value, String> {
    let client = state.http.client_for(url, None)?;
    let mut req = client
        .request(method, url)
        .header("Content-Type", "application/json");
    if let Some(tok) = auth_token {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .map_err(|_| format!("Z.ai {label} request timed out"))?
        .map_err(|e| format!("Z.ai {label} request failed: {e}"))?;
    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let text = resp.text().await.unwrap_or_default();
    if !ok {
        let preview: String = text.chars().take(200).collect();
        return Err(format!(
            "Z.ai {label} request failed (HTTP {status}): {preview}"
        ));
    }
    let payload: Value = serde_json::from_str(&text)
        .map_err(|_| format!("Z.ai {label} response is not valid JSON"))?;
    if !glm_is_success_code(payload.get("code"))
        || payload.get("success") == Some(&Value::Bool(false))
    {
        let msg = payload
            .get("msg")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "Z.ai {label} returned business error {:?}",
                    payload.get("code")
                )
            });
        return Err(msg);
    }
    Ok(payload.get("data").cloned().unwrap_or(payload))
}

async fn glm_resolve_coding_plan_api_key(
    state: &AppState,
    zai_access_token: &str,
) -> Result<(String, String), String> {
    let biz_login_url =
        oauth_str("glm", "businessLoginUrl").unwrap_or("https://api.z.ai/api/auth/z/login");
    let api_base = oauth_str("glm", "apiBaseUrl").unwrap_or("https://api.z.ai");
    let key_name = oauth_str("glm", "planApiKeyName").unwrap_or("zcode-api-key");

    let login_data = glm_fetch_business_json(
        state,
        biz_login_url,
        reqwest::Method::POST,
        None,
        Some(&json!({ "token": zai_access_token })),
        "Z.ai business login",
    )
    .await?;
    let biz_token = login_data
        .get("access_token")
        .or_else(|| login_data.get("accessToken"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Z.ai business login response is missing access_token".to_string())?
        .to_string();

    let customer_info = glm_fetch_business_json(
        state,
        &format!("{api_base}/api/biz/customer/getCustomerInfo"),
        reqwest::Method::GET,
        Some(&biz_token),
        None,
        "customer info",
    )
    .await?;

    let is_default_name = |name: Option<&str>| -> bool {
        let n = name.unwrap_or("").trim().to_ascii_lowercase();
        n.contains("默认机构") || n.contains("默认项目") || n == "default"
    };
    let orgs = customer_info
        .get("organizations")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let personal_orgs: Vec<(&Value, Vec<&Value>)> = orgs
        .iter()
        .filter_map(|org| {
            let oid = org.get("organizationId").and_then(Value::as_str)?;
            if oid.is_empty() {
                return None;
            }
            let projs: Vec<&Value> = org
                .get("projects")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|p| {
                            let pt = p
                                .get("projectType")
                                .map(|v| match v {
                                    Value::String(s) => s.trim().to_string(),
                                    Value::Number(n) => n.to_string(),
                                    _ => String::new(),
                                })
                                .unwrap_or_default();
                            pt != "2"
                        })
                        .collect()
                })
                .unwrap_or_default();
            if projs.is_empty() {
                None
            } else {
                Some((org, projs))
            }
        })
        .collect();

    let (org, projs) = personal_orgs
        .iter()
        .find(|(o, _)| is_default_name(o.get("organizationName").and_then(Value::as_str)))
        .or_else(|| personal_orgs.first())
        .ok_or_else(|| {
            "Unable to resolve Z.ai organization and project for the coding plan".to_string()
        })?;
    let org_id = org
        .get("organizationId")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            "Unable to resolve Z.ai organization and project for the coding plan".to_string()
        })?;
    let proj_id = projs
        .iter()
        .find(|p| is_default_name(p.get("projectName").and_then(Value::as_str)))
        .or_else(|| projs.first())
        .and_then(|p| p.get("projectId").and_then(Value::as_str))
        .ok_or_else(|| {
            "Unable to resolve Z.ai organization and project for the coding plan".to_string()
        })?;

    let list_url =
        format!("{api_base}/api/biz/v1/organization/{org_id}/projects/{proj_id}/api_keys");
    let keys_val = glm_fetch_business_json(
        state,
        &list_url,
        reqwest::Method::GET,
        Some(&biz_token),
        None,
        "api keys",
    )
    .await?;
    let mut key_entry = keys_val.as_array().and_then(|arr| {
        arr.iter()
            .find(|item| item.get("name").and_then(Value::as_str) == Some(key_name))
            .cloned()
    });
    if key_entry.is_none() {
        key_entry = Some(
            glm_fetch_business_json(
                state,
                &list_url,
                reqwest::Method::POST,
                Some(&biz_token),
                Some(&json!({ "name": key_name })),
                "api key create",
            )
            .await?,
        );
    }
    let api_key = key_entry
        .as_ref()
        .and_then(|k| k.get("apiKey").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Z.ai api_keys response is missing apiKey".to_string())?;
    let enc_key: String = url::form_urlencoded::byte_serialize(api_key.as_bytes()).collect();
    let secret_val = glm_fetch_business_json(
        state,
        &format!("{list_url}/copy/{enc_key}"),
        reqwest::Method::GET,
        Some(&biz_token),
        None,
        "api key copy",
    )
    .await?;
    let secret_key = secret_val
        .get("secretKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Z.ai api key copy response is missing secretKey".to_string())?;

    Ok((format!("{api_key}.{secret_key}"), biz_token))
}

async fn poll_for_token(
    state: &AppState,
    provider: &str,
    device_code: &str,
    code_verifier: Option<&str>,
    extra_data: Option<&Map<String, Value>>,
) -> Result<PollOutcome, String> {
    let pending_res = |err: &str, desc: Option<String>, pending: bool, fatal: bool| {
        Ok(PollOutcome::Pending {
            error: err.to_string(),
            error_description: desc,
            pending,
            fatal,
        })
    };

    match provider {
        "github" => {
            let token_url = oauth_str("github", "tokenUrl")
                .unwrap_or("https://github.com/login/oauth/access_token");
            let cid = oauth_str("github", "clientId").unwrap_or("Iv1.b507a08c87ecfe98");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("client_id", cid),
                        ("device_code", device_code),
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Device poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "error": "invalid_response", "error_description": text }),
            );
            let Some(at) = ok
                .then(|| data.get("access_token").and_then(Value::as_str))
                .flatten()
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no_access_token");
                let desc = data
                    .get("error_description")
                    .or_else(|| data.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let is_p = err == "authorization_pending" || err == "slow_down";
                return pending_res(err, desc, is_p, false);
            };
            let api_ver = oauth_str("github", "apiVersion").unwrap_or("2022-11-28");
            let ua = oauth_str("github", "userAgent").unwrap_or("GitHubCopilotChat/0.26.7");
            let copilot_url = oauth_str("github", "copilotTokenUrl")
                .unwrap_or("https://api.github.com/copilot_internal/v2/token");
            let user_url =
                oauth_str("github", "userInfoUrl").unwrap_or("https://api.github.com/user");
            let copilot_tok: Value = if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(copilot_url)
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Accept", "application/json")
                    .header("X-GitHub-Api-Version", api_ver)
                    .header("User-Agent", ua)
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    r.json().await.unwrap_or(json!({}))
                } else {
                    json!({})
                }
            } else {
                json!({})
            };
            let user_info: Value = if let Ok(Ok(r)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(user_url)
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Accept", "application/json")
                    .header("X-GitHub-Api-Version", api_ver)
                    .header("User-Agent", ua)
                    .send(),
            )
            .await
            {
                if r.status().is_success() {
                    r.json().await.unwrap_or(json!({}))
                } else {
                    json!({})
                }
            } else {
                json!({})
            };
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = data.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = data.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(nm) = user_info
                .get("login")
                .or_else(|| user_info.get("name"))
                .and_then(Value::as_str)
            {
                m.insert("name".into(), json!(nm));
            }
            if let Some(dn) = user_info
                .get("name")
                .or_else(|| user_info.get("login"))
                .and_then(Value::as_str)
            {
                m.insert("displayName".into(), json!(dn));
            }
            m.insert(
                "email".into(),
                user_info.get("email").cloned().unwrap_or(Value::Null),
            );
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "copilotToken": copilot_tok.get("token"),
                    "copilotTokenExpiresAt": copilot_tok.get("expires_at"),
                    "githubUserId": user_info.get("id"),
                    "githubLogin": user_info.get("login"),
                    "githubName": user_info.get("name"),
                    "githubEmail": user_info.get("email"),
                }),
            );
            Ok(PollOutcome::Success(m))
        }
        "kiro" => {
            let region = extra_data
                .and_then(|e| e.get("_region"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("us-east-1");
            assert_valid_aws_region(region)?;
            let cid = extra_data
                .and_then(|e| e.get("_clientId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let csec = extra_data
                .and_then(|e| e.get("_clientSecret"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let token_url = format!("https://oidc.{region}.amazonaws.com/token");
            let client = state.http.client_for(&token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(&token_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .json(&json!({
                        "clientId": cid,
                        "clientSecret": csec,
                        "deviceCode": device_code,
                        "grantType": "urn:ietf:params:oauth:grant-type:device_code",
                    }))
                    .send(),
            )
            .await
            .map_err(|_| "Kiro poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let text = resp.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "error": "invalid_response", "error_description": text }),
            );
            let Some(at) = data
                .get("accessToken")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("authorization_pending");
                let desc = data
                    .get("error_description")
                    .or_else(|| data.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            };
            let mut profile_arn = data
                .get("profileArn")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if profile_arn.is_none() {
                profile_arn = fetch_kiro_profile_arn(state, at).await;
            }
            let email = extract_email_from_access_token(at);
            let auth_method = extra_data
                .and_then(|e| e.get("_authMethod"))
                .and_then(Value::as_str)
                .unwrap_or("builder-id");
            let start_url = extra_data
                .and_then(|e| e.get("_startUrl"))
                .and_then(Value::as_str)
                .or_else(|| oauth_str("kiro", "startUrl"))
                .unwrap_or("https://view.awsapps.com/start");
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = data.get("refreshToken") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = data.get("expiresIn") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(em) = email {
                m.insert("email".into(), json!(em));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "profileArn": profile_arn,
                    "clientId": cid,
                    "clientSecret": csec,
                    "region": region,
                    "authMethod": auth_method,
                    "startUrl": start_url,
                }),
            );
            Ok(PollOutcome::Success(m))
        }
        "kimi" => {
            let token_url =
                oauth_str("kimi", "tokenUrl").unwrap_or("https://auth.kimi.com/api/oauth/token");
            let cid = kimi_client_id();
            let device_id = extra_data
                .and_then(|e| e.get("_kimiDeviceId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let client = state.http.client_for(token_url, None)?;
            let mut req = client
                .post(token_url)
                .header("Accept", "application/json")
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", cid.as_str()),
                    ("device_code", device_code),
                ]);
            for (k, v) in build_kimi_headers(device_id) {
                req = req.header(k, v);
            }
            let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
                .await
                .map_err(|_| "Kimi poll timed out".to_string())?
                .map_err(|e| e.to_string())?;
            let data: Value = resp
                .json()
                .await
                .unwrap_or_else(|_| json!({ "error": "invalid_response", "error_description": "non-json token response" }));
            let Some(at) = data
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no_access_token");
                let desc = data
                    .get("error_description")
                    .or_else(|| data.get("message"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            };
            let mut psd = Map::new();
            psd.insert("authMethod".into(), json!("device_code"));
            if !device_id.is_empty() {
                psd.insert("deviceId".into(), json!(device_id));
            }
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = data.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = data.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(PollOutcome::Success(m))
        }
        "kilocode" => {
            let poll_base = oauth_str("kilocode", "pollUrlBase")
                .unwrap_or("https://api.kilo.ai/api/device-auth/codes");
            let api_base = oauth_str("kilocode", "apiBaseUrl").unwrap_or("https://api.kilo.ai");
            let url = format!("{poll_base}/{device_code}");
            let client = state.http.client_for(&url, None)?;
            let resp = tokio::time::timeout(Duration::from_secs(20), client.get(&url).send())
                .await
                .map_err(|_| "KiloCode poll timed out".to_string())?
                .map_err(|e| e.to_string())?;
            let status = resp.status().as_u16();
            if status == 202 {
                return pending_res("authorization_pending", None, true, false);
            }
            if status == 403 {
                return pending_res(
                    "access_denied",
                    Some("Authorization denied by user".into()),
                    false,
                    false,
                );
            }
            if status == 410 {
                return pending_res(
                    "expired_token",
                    Some("Authorization code expired".into()),
                    false,
                    false,
                );
            }
            if !resp.status().is_success() {
                return pending_res(
                    "poll_failed",
                    Some(format!("Poll failed: {status}")),
                    false,
                    false,
                );
            }
            let data: Value = resp.json().await.unwrap_or(Value::Null);
            if data.get("status").and_then(Value::as_str) == Some("approved") {
                if let Some(tok) = data
                    .get("token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let mut org_id: Option<String> = None;
                    if let Ok(Ok(pr)) = tokio::time::timeout(
                        Duration::from_secs(10),
                        client
                            .get(format!("{api_base}/api/profile"))
                            .header("Authorization", format!("Bearer {tok}"))
                            .send(),
                    )
                    .await
                    {
                        if pr.status().is_success() {
                            if let Ok(p) = pr.json::<Value>().await {
                                org_id = p
                                    .get("organizations")
                                    .and_then(Value::as_array)
                                    .and_then(|a| a.first())
                                    .and_then(|o| o.get("id"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string);
                            }
                        }
                    }
                    let mut m = Map::new();
                    m.insert("accessToken".into(), json!(tok));
                    m.insert("refreshToken".into(), Value::Null);
                    m.insert("expiresIn".into(), Value::Null);
                    if let Some(em) = data.get("userEmail") {
                        m.insert("email".into(), em.clone());
                    }
                    if let Some(oid) = org_id {
                        m.insert("providerSpecificData".into(), json!({ "orgId": oid }));
                    }
                    return Ok(PollOutcome::Success(m));
                }
            }
            pending_res("authorization_pending", None, true, false)
        }
        "codebuddy-cn" | "codebuddy-intl" => {
            let is_intl = provider == "codebuddy-intl";
            let token_url = oauth_str(provider, "tokenUrl").unwrap_or(if is_intl {
                "https://www.codebuddy.ai/v2/plugin/auth/token"
            } else {
                "https://copilot.tencent.com/v2/plugin/auth/token"
            });
            let ua = oauth_str(provider, "userAgent").unwrap_or(if is_intl {
                "IDE/2.63.2 CodeBuddy/2.63.2"
            } else {
                "CLI/2.63.2 CodeBuddy/2.63.2"
            });
            let domain = if is_intl {
                "www.codebuddy.ai"
            } else {
                "copilot.tencent.com"
            };
            let enc_state: String =
                url::form_urlencoded::byte_serialize(device_code.as_bytes()).collect();
            let full_url = format!("{token_url}?state={enc_state}");
            let client = state.http.client_for(&full_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .get(&full_url)
                    .header("Accept", "application/json")
                    .header("User-Agent", ua)
                    .header("X-Requested-With", "XMLHttpRequest")
                    .header("X-Domain", domain)
                    .header("X-No-Authorization", "true")
                    .header("X-No-User-Id", "true")
                    .header("X-No-Enterprise-Id", "true")
                    .header("X-No-Department-Info", "true")
                    .header("X-Product", "SaaS")
                    .send(),
            )
            .await
            .map_err(|_| "CodeBuddy poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return pending_res("request_failed", None, false, false);
            }
            let data: Value = resp.json().await.unwrap_or(Value::Null);
            let code = data.get("code").and_then(Value::as_i64);
            if code == Some(0) {
                if let Some(at) = data
                    .get("data")
                    .and_then(|d| d.get("accessToken"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    let inner = &data["data"];
                    let mut m = Map::new();
                    m.insert("accessToken".into(), json!(at));
                    m.insert(
                        "refreshToken".into(),
                        json!(inner
                            .get("refreshToken")
                            .and_then(Value::as_str)
                            .unwrap_or("")),
                    );
                    m.insert(
                        "expiresIn".into(),
                        json!(inner
                            .get("expiresIn")
                            .and_then(Value::as_i64)
                            .unwrap_or(86400)),
                    );
                    m.insert("providerSpecificData".into(), json!({}));
                    return Ok(PollOutcome::Success(m));
                }
            }
            if code == Some(11217) {
                return pending_res("authorization_pending", None, true, false);
            }
            let msg = data
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            pending_res(msg, None, false, false)
        }
        "qoder" | "qoder-cn" => {
            let nonce = if !device_code.is_empty() {
                device_code
            } else {
                extra_data
                    .and_then(|e| e.get("_qoderNonce"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
            };
            let verifier = code_verifier
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    extra_data
                        .and_then(|e| e.get("_qoderVerifier"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            if nonce.is_empty() || verifier.is_empty() {
                return pending_res(
                    "invalid_request",
                    Some("Missing nonce/verifier".into()),
                    false,
                    false,
                );
            }
            let dev_tok_url =
                oauth_str(provider, "deviceTokenUrl").unwrap_or(if provider == "qoder-cn" {
                    "https://openapi.qoder.com.cn/api/v1/deviceToken/poll"
                } else {
                    "https://openapi.qoder.sh/api/v1/deviceToken/poll"
                });
            let user_info_url =
                oauth_str(provider, "userInfoUrl").unwrap_or(if provider == "qoder-cn" {
                    "https://openapi.qoder.com.cn/api/v1/userinfo"
                } else {
                    "https://openapi.qoder.sh/api/v1/userinfo"
                });
            let url = build_url_with_params(
                dev_tok_url,
                &[
                    ("nonce", nonce),
                    ("verifier", verifier),
                    ("challenge_method", "S256"),
                ],
            )?;
            let client = state.http.client_for(&url, None)?;
            let resp = match tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(&url)
                    .header("Accept", "application/json")
                    .header("User-Agent", "Go-http-client/2.0")
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return pending_res("poll_failed", Some(e.to_string()), false, false),
                Err(_) => return pending_res("poll_failed", Some("timeout".into()), false, false),
            };
            let status = resp.status().as_u16();
            if status == 202 || status == 404 {
                return pending_res("authorization_pending", None, true, false);
            }
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            if !ok {
                let msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
                    .map(|m| format!("Qoder device token poll failed: {m}"))
                    .unwrap_or_else(|| format!("Qoder device token poll failed: HTTP {status}"));
                return pending_res("poll_failed", Some(msg), false, false);
            }
            let body: Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(e) => {
                    return pending_res(
                        "poll_failed",
                        Some(format!(
                            "Qoder device token poll: invalid JSON response ({e})"
                        )),
                        false,
                        false,
                    )
                }
            };
            let Some(at) = body
                .get("token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return pending_res(
                    "poll_failed",
                    Some("Qoder device token poll returned 200 but no token".into()),
                    false,
                    false,
                );
            };
            // Parse expiry matching QoderService.parseExpiry
            let now_ms = chrono::Utc::now().timestamp_millis();
            let expire_ms = body
                .get("expires_at")
                .and_then(|v| match v {
                    Value::Number(n) => n.as_i64().filter(|&x| x > 0),
                    Value::String(s) => {
                        let t = s.trim();
                        if t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty() {
                            t.parse::<i64>().ok().filter(|&x| x > 0)
                        } else {
                            chrono::DateTime::parse_from_rfc3339(t)
                                .ok()
                                .map(|dt| dt.timestamp_millis())
                        }
                    }
                    _ => None,
                })
                .or_else(|| {
                    body.get("expires_in")
                        .and_then(Value::as_i64)
                        .filter(|&s| s >= 0)
                        .map(|s| now_ms + s * 1000)
                })
                .unwrap_or(now_ms + 30 * 24 * 60 * 60 * 1000);
            let expires_in = ((expire_ms - now_ms) / 1000).max(24 * 60 * 60);

            // Best-effort userInfo
            let (ui_name, ui_email, ui_org) = if let Ok(Ok(ur)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .get(user_info_url)
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Accept", "application/json")
                    .header("User-Agent", "Go-http-client/2.0")
                    .send(),
            )
            .await
            {
                if ur.status().is_success() {
                    let ub = ur.json::<Value>().await.unwrap_or(Value::Null);
                    (
                        ub.get("name")
                            .or_else(|| ub.get("username"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        ub.get("email")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        ub.get("organization_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                    )
                } else {
                    (String::new(), String::new(), String::new())
                }
            } else {
                (String::new(), String::new(), String::new())
            };

            let user_id = body.get("user_id").and_then(Value::as_str).unwrap_or("");
            let email = if !ui_email.is_empty() {
                Some(ui_email)
            } else if !user_id.is_empty() {
                Some(format!("qoder-user-{user_id}"))
            } else {
                None
            };
            let machine_id = extra_data
                .and_then(|e| e.get("_qoderMachineId"))
                .and_then(Value::as_str)
                .unwrap_or("");

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            m.insert(
                "refreshToken".into(),
                body.get("refresh_token")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|s| json!(s))
                    .unwrap_or(Value::Null),
            );
            m.insert("expiresIn".into(), json!(expires_in));
            m.insert("email".into(), json!(email));
            if !ui_name.is_empty() {
                m.insert("displayName".into(), json!(ui_name));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": "device",
                    "userId": user_id,
                    "machineId": machine_id,
                    "organizationId": ui_org,
                }),
            );
            Ok(PollOutcome::Success(m))
        }
        "grok-cli" => {
            let token_url =
                oauth_str("grok-cli", "tokenUrl").unwrap_or("https://auth.x.ai/oauth2/token");
            let cid = oauth_str("grok-cli", "clientId").unwrap_or(XAI_DEFAULT_CLIENT_ID);
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .header("User-Agent", GROK_CLI_PAGER_UA)
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", device_code),
                        ("client_id", cid),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Grok CLI poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "error": "invalid_response", "error_description": text }),
            );
            let Some(at) = ok
                .then(|| data.get("access_token").and_then(Value::as_str))
                .flatten()
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no_access_token");
                let desc = data
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            };
            // Best-effort /v1/user lookup
            let user: Value = if let Ok(Ok(ur)) = tokio::time::timeout(
                Duration::from_secs(10),
                client
                    .get("https://cli-chat-proxy.grok.com/v1/user")
                    .header("Authorization", format!("Bearer {at}"))
                    .header("Accept", "application/json")
                    .header("User-Agent", GROK_CLI_PAGER_UA)
                    .header("x-xai-token-auth", "xai-grok-cli")
                    .header("x-grok-client-version", GROK_CLI_VERSION)
                    .send(),
            )
            .await
            {
                if ur.status().is_success() {
                    ur.json().await.unwrap_or(Value::Null)
                } else {
                    Value::Null
                }
            } else {
                Value::Null
            };

            let id_tok = data.get("id_token").and_then(Value::as_str);
            let email = decode_xai_id_token_email(id_tok)
                .or_else(|| extract_email_from_access_token(at))
                .or_else(|| {
                    user.get("email")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let user_id = user
                .get("userId")
                .or_else(|| user.get("principalId"))
                .cloned()
                .unwrap_or(Value::Null);
            let display_name = [
                user.get("firstName").and_then(Value::as_str),
                user.get("lastName").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            m.insert(
                "refreshToken".into(),
                data.get("refresh_token").cloned().unwrap_or(Value::Null),
            );
            if let Some(exp) = data.get("expires_in").and_then(Value::as_i64) {
                m.insert("expiresIn".into(), json!(exp));
                m.insert("expiresAt".into(), json!(iso_from_now_secs(exp)));
            }
            if let Some(sc) = data.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            if let Some(em) = &email {
                m.insert("email".into(), json!(em));
            }
            if !display_name.is_empty() {
                m.insert("displayName".into(), json!(display_name));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": "device_code",
                    "idToken": id_tok,
                    "email": email,
                    "userId": user_id,
                    "hasGrokCodeAccess": user.get("hasGrokCodeAccess").cloned().unwrap_or(Value::Null),
                    "subscriptionTier": user.get("subscriptionTier").cloned().unwrap_or(Value::Null),
                }),
            );
            Ok(PollOutcome::Success(m))
        }
        "muse" => {
            let token_url =
                oauth_str("muse", "tokenUrl").unwrap_or("https://auth.meta.com/oidc/device/token/");
            let cid = oauth_str("muse", "clientId").unwrap_or("1031625952748946");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .header("x-api-version", MUSE_API_VERSION)
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", device_code),
                        ("client_id", cid),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Muse Code poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "error": "invalid_response", "error_description": text }),
            );
            let Some(oauth_at) = ok
                .then(|| data.get("access_token").and_then(Value::as_str))
                .flatten()
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no_access_token");
                let desc = data
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            };
            // Post-exchange: mint Model API key (retry on 429/5xx, fatal on failure)
            let key_client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?;
            let mut key_resp = None;
            for attempt in 0..3u64 {
                match tokio::time::timeout(
                    Duration::from_secs(20),
                    key_client
                        .post(MUSE_KEY_URL)
                        .header("Accept", "application/json")
                        .header("Authorization", format!("Bearer {oauth_at}"))
                        .header("Content-Type", "application/json")
                        .header("x-api-version", MUSE_API_VERSION)
                        .json(&json!({ "onboard": true }))
                        .send(),
                )
                .await
                {
                    Ok(Ok(r)) => {
                        let st = r.status().as_u16();
                        let transient = st == 429 || st >= 500;
                        if !transient || attempt >= 2 {
                            key_resp = Some(r);
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        return pending_res("exchange_failed", Some(e.to_string()), false, true)
                    }
                    Err(_) => {
                        return pending_res(
                            "exchange_failed",
                            Some("Muse Code key mint timed out".into()),
                            false,
                            true,
                        )
                    }
                }
                tokio::time::sleep(Duration::from_secs(5 * (attempt + 1))).await;
            }
            let Some(kr) = key_resp else {
                return pending_res(
                    "exchange_failed",
                    Some("Muse Code key mint failed".into()),
                    false,
                    true,
                );
            };
            let k_status = kr.status().as_u16();
            let k_ok = kr.status().is_success();
            let k_text = kr.text().await.unwrap_or_default();
            if !k_ok {
                let preview: String = k_text.chars().take(200).collect();
                let mut msg = format!("{k_status} {preview}");
                if let Ok(err_json) = serde_json::from_str::<Value>(&k_text) {
                    let parts: Vec<&str> = [
                        err_json.get("title").and_then(Value::as_str),
                        err_json.get("detail").and_then(Value::as_str),
                    ]
                    .into_iter()
                    .flatten()
                    .filter(|s| !s.is_empty())
                    .collect();
                    if !parts.is_empty() {
                        msg = parts.join(": ");
                        if let Some(act) = err_json.get("action_url").and_then(Value::as_str) {
                            msg.push_str(&format!(" — {act}"));
                        }
                    }
                }
                return pending_res(
                    "exchange_failed",
                    Some(format!("Muse Code key mint failed: {msg}")),
                    false,
                    true,
                );
            }
            let payload: Value = match serde_json::from_str(&k_text) {
                Ok(v) => v,
                Err(_) => {
                    return pending_res(
                        "exchange_failed",
                        Some("Muse Code key mint returned invalid JSON".into()),
                        false,
                        true,
                    )
                }
            };
            if payload.get("is_subs_active") == Some(&Value::Bool(false)) {
                return pending_res(
                    "exchange_failed",
                    Some(
                        "Muse Code subscription is inactive — activate it on muse.ai first".into(),
                    ),
                    false,
                    true,
                );
            }
            let api_key = payload
                .get("api_key")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let Some(api_key) = api_key else {
                let act = payload
                    .get("action_url")
                    .or_else(|| payload.get("require_payment_action_url"))
                    .and_then(Value::as_str);
                let msg = if payload.get("require_payment") == Some(&Value::Bool(true))
                    || act.is_some()
                {
                    match act {
                        Some(u) => format!("Muse Code subscription required: {u}"),
                        None => "Muse Code subscription required".to_string(),
                    }
                } else {
                    "Muse Code key response is missing api_key".to_string()
                };
                return pending_res("exchange_failed", Some(msg), false, true);
            };

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(api_key));
            m.insert("refreshToken".into(), Value::Null);
            m.insert("expiresIn".into(), Value::Null);
            if let Some(em) = payload
                .get("user_email")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
            {
                m.insert("email".into(), json!(em));
            }
            m.insert(
                "providerSpecificData".into(),
                json!({
                    "authMethod": "device_code",
                    "oauthAccessToken": oauth_at,
                    "subscriptionTier": payload.get("subs_tier_name").cloned().unwrap_or(Value::Null),
                }),
            );
            Ok(PollOutcome::Success(m))
        }
        "glm" => {
            let Some(poll_token) = extra_data
                .and_then(|e| e.get("_zcodePollToken"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return pending_res(
                    "access_denied",
                    Some("Missing ZCode poll token — restart the login flow".into()),
                    false,
                    false,
                );
            };
            let poll_base = oauth_str("glm", "cliPollUrl")
                .unwrap_or("https://zcode.z.ai/api/v1/oauth/cli/poll");
            let enc_code: String =
                url::form_urlencoded::byte_serialize(device_code.as_bytes()).collect();
            let poll_url = format!("{poll_base}/{enc_code}");
            let client = state.http.client_for(&poll_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .get(&poll_url)
                    .header("Authorization", format!("Bearer {poll_token}"))
                    .send(),
            )
            .await
            .map_err(|_| "ZCode poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            if !resp.status().is_success() {
                return pending_res(
                    "access_denied",
                    Some(format!(
                        "ZCode poll failed (HTTP {})",
                        resp.status().as_u16()
                    )),
                    false,
                    false,
                );
            }
            let payload: Value = resp.json().await.unwrap_or(Value::Null);
            if !glm_is_success_code(payload.get("code")) {
                let msg = payload
                    .get("msg")
                    .and_then(Value::as_str)
                    .unwrap_or("ZCode poll failed")
                    .to_string();
                return pending_res("access_denied", Some(msg), false, false);
            }
            let data = payload.get("data").cloned().unwrap_or(json!({}));
            let status = data.get("status").and_then(Value::as_str).unwrap_or("");
            if status == "pending" {
                return pending_res("authorization_pending", None, true, false);
            }
            if status == "failed" {
                return pending_res(
                    "access_denied",
                    Some("ZCode authorization failed or was cancelled".into()),
                    false,
                    false,
                );
            }
            if status != "ready" {
                return pending_res(
                    "authorization_pending",
                    Some(format!("Unknown status: {status}")),
                    true,
                    false,
                );
            }
            let pid = oauth_str("glm", "providerId").unwrap_or("zai");
            let prov_data = data
                .get(pid)
                .or_else(|| {
                    data.get("providerId")
                        .and_then(Value::as_str)
                        .and_then(|k| data.get(k))
                })
                .cloned()
                .unwrap_or(json!({}));
            let zai_at = prov_data
                .get("access_token")
                .or_else(|| prov_data.get("accessToken"))
                .or_else(|| data.get("accessToken"))
                .or_else(|| data.get("access_token"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let Some(zai_at) = zai_at else {
                return pending_res(
                    "access_denied",
                    Some("ZCode poll response missing access token".into()),
                    false,
                    false,
                );
            };
            let (plan_api_key, business_token) =
                glm_resolve_coding_plan_api_key(state, zai_at).await?;
            let user = data.get("user").cloned().unwrap_or(json!({}));
            let zai_rt = prov_data
                .get("refresh_token")
                .or_else(|| prov_data.get("refreshToken"))
                .or_else(|| data.get("refresh_token"))
                .or_else(|| data.get("refreshToken"))
                .and_then(Value::as_str)
                .unwrap_or("");

            let mut psd = Map::new();
            psd.insert("authMethod".into(), json!("cli_poll"));
            if let Some(u) = user
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                psd.insert("username".into(), json!(u));
            }
            if let Some(uid) = user.get("user_id").filter(|v| !v.is_null()) {
                psd.insert("userId".into(), uid.clone());
            }
            if let Some(jwt) = data
                .get("token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                psd.insert("zcodeJwtToken".into(), json!(jwt));
            }
            psd.insert("zaiBusinessToken".into(), json!(business_token));
            if !zai_rt.is_empty() {
                psd.insert("zaiRefreshToken".into(), json!(zai_rt));
            }

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(plan_api_key));
            m.insert("refreshToken".into(), Value::Null);
            m.insert(
                "email".into(),
                user.get("email").cloned().unwrap_or(Value::Null),
            );
            if let Some(dn) = user
                .get("name")
                .or_else(|| user.get("email"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                m.insert("displayName".into(), json!(dn));
            }
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(PollOutcome::Success(m))
        }
        "nous" => {
            let token_url = oauth_str("nous", "tokenUrl")
                .unwrap_or("https://portal.nousresearch.com/api/oauth/token");
            let agent_key_url = oauth_str("nous", "agentKeyUrl")
                .unwrap_or("https://portal.nousresearch.com/api/oauth/agent-key");
            let cid = oauth_str("nous", "clientId").unwrap_or("hermes-cli");
            let client = state.http.client_for(token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("client_id", cid),
                        ("device_code", device_code),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "Nous poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let ok = resp.status().is_success();
            let text = resp.text().await.unwrap_or_default();
            let data: Value = serde_json::from_str(&text).unwrap_or_else(
                |_| json!({ "error": "invalid_response", "error_description": text }),
            );
            let Some(at) = ok
                .then(|| data.get("access_token").and_then(Value::as_str))
                .flatten()
                .filter(|s| !s.is_empty())
            else {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no_access_token");
                let desc = data
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            };
            // Best-effort agent key mint
            let mut agent_key: Option<String> = None;
            let mut agent_key_id: Option<Value> = None;
            let mut agent_key_exp: Option<Value> = None;
            if let Ok(Ok(ak_res)) = tokio::time::timeout(
                Duration::from_secs(15),
                client
                    .post(agent_key_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .header("Authorization", format!("Bearer {at}"))
                    .json(&json!({ "min_ttl_seconds": 7200 }))
                    .send(),
            )
            .await
            {
                if ak_res.status().is_success() {
                    if let Ok(ak_data) = ak_res.json::<Value>().await {
                        agent_key = ak_data
                            .get("api_key")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        agent_key_id = ak_data.get("key_id").filter(|v| !v.is_null()).cloned();
                        agent_key_exp = ak_data.get("expires_at").filter(|v| !v.is_null()).cloned();
                    }
                }
            }
            let mut psd = Map::new();
            psd.insert("inferenceBaseUrl".into(), json!(NOUS_INFERENCE_BASE));
            if let Some(kid) = agent_key_id {
                psd.insert("agentKeyId".into(), kid);
            }
            if let Some(exp) = agent_key_exp {
                psd.insert("agentKeyExpiresAt".into(), exp);
            }
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            if let Some(rt) = data.get("refresh_token") {
                m.insert("refreshToken".into(), rt.clone());
            }
            if let Some(exp) = data.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            if let Some(sc) = data.get("scope") {
                m.insert("scope".into(), sc.clone());
            }
            m.insert("apiKey".into(), json!(agent_key.as_deref().unwrap_or(at)));
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(PollOutcome::Success(m))
        }
        "opencode-go" | "opencode-zen" => {
            let server = oauth_str("opencode-go", "server")
                .unwrap_or("https://opencode.ai/console")
                .trim_end_matches('/');
            let token_url = oauth_str("opencode-go", "tokenUrl")
                .unwrap_or("https://opencode.ai/console/auth/device/token");
            let cid = oauth_str("opencode-go", "clientId").unwrap_or("opencode-cli");
            let ua = oauth_str("opencode-go", "userAgent").unwrap_or("opencode/1.18.31");
            let client = state.http.client_for(token_url, None)?;
            let resp = match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Content-Type", "application/json")
                    .header("Accept", "application/json")
                    .header("User-Agent", ua)
                    .json(&json!({
                        "grant_type": "urn:ietf:params:oauth:grant-type:device_code",
                        "device_code": device_code,
                        "client_id": cid,
                    }))
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return pending_res("poll_failed", Some(e.to_string()), false, false),
                Err(_) => return pending_res("poll_failed", Some("timeout".into()), false, false),
            };
            let status = resp.status().as_u16();
            let ok = resp.status().is_success();
            let data: Value = resp.json().await.unwrap_or(Value::Null);
            if !ok || data.get("error").is_some_and(|v| !v.is_null()) {
                let err = data
                    .get("error")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("HTTP {status}"));
                let desc = data
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let is_p = err == "authorization_pending" || err == "slow_down";
                return pending_res(&err, desc, is_p, false);
            }
            let Some(at) = data
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return pending_res(
                    "no_access_token",
                    Some("No access token received".into()),
                    false,
                    false,
                );
            };
            let fetch_console = |path: &str| {
                let u = format!("{server}{path}");
                let c = client.clone();
                let bearer = format!("Bearer {at}");
                async move {
                    let r = tokio::time::timeout(
                        Duration::from_secs(10),
                        c.get(&u)
                            .header("Authorization", bearer)
                            .header("Accept", "application/json")
                            .header("User-Agent", ua)
                            .send(),
                    )
                    .await
                    .ok()?
                    .ok()?;
                    if r.status().is_success() {
                        r.json::<Value>().await.ok()
                    } else {
                        None
                    }
                }
            };
            let (user, orgs) = tokio::join!(fetch_console("/api/user"), fetch_console("/api/orgs"));
            let mut list: Vec<Value> = orgs.and_then(|v| v.as_array().cloned()).unwrap_or_default();
            let org = if let Some(oid) = data.get("org_id").and_then(Value::as_str) {
                list.into_iter()
                    .find(|item| item.get("id").and_then(Value::as_str) == Some(oid))
            } else {
                list.sort_by(|a, b| {
                    let an = a.get("name").and_then(Value::as_str).unwrap_or("");
                    let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
                    an.cmp(bn).then_with(|| {
                        let ai = a.get("id").and_then(Value::as_str).unwrap_or("");
                        let bi = b.get("id").and_then(Value::as_str).unwrap_or("");
                        ai.cmp(bi)
                    })
                });
                list.into_iter().next()
            };

            let mut psd = Map::new();
            psd.insert("authMethod".into(), json!("oauth"));
            psd.insert("server".into(), json!(server));
            if let Some(aid) = user
                .as_ref()
                .and_then(|u| u.get("id"))
                .filter(|v| !v.is_null())
            {
                psd.insert("accountId".into(), aid.clone());
            }
            if let Some(oid) = org
                .as_ref()
                .and_then(|o| o.get("id"))
                .filter(|v| !v.is_null())
            {
                psd.insert("orgId".into(), oid.clone());
            }
            if let Some(onm) = org
                .as_ref()
                .and_then(|o| o.get("name"))
                .filter(|v| !v.is_null())
            {
                psd.insert("orgName".into(), onm.clone());
            }

            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            m.insert(
                "refreshToken".into(),
                data.get("refresh_token").cloned().unwrap_or(Value::Null),
            );
            if let Some(exp) = data.get("expires_in") {
                m.insert("expiresIn".into(), exp.clone());
            }
            m.insert(
                "email".into(),
                user.as_ref()
                    .and_then(|u| u.get("email"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            m.insert("providerSpecificData".into(), Value::Object(psd));
            Ok(PollOutcome::Success(m))
        }
        "opendesign-go" => {
            let Some(device_secret) = extra_data
                .and_then(|e| e.get("_deviceSecret"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return pending_res("missing_device_secret", None, false, true);
            };
            let enc_code: String =
                url::form_urlencoded::byte_serialize(device_code.as_bytes()).collect();
            let ans = opendesign_request_json(
                state,
                &format!("{OPENDESIGN_API_BASE}/cli/device-authorizations/{enc_code}/token"),
                reqwest::Method::POST,
                None,
                Some(&json!({ "deviceSecret": device_secret })),
            )
            .await;
            let Ok((ok, status, body)) = ans else {
                return pending_res("authorization_pending", None, true, false);
            };
            let st_str = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let control_key = body
                .get("controlKey")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let runtime_key = [
                "runtimeKey",
                "apiKey",
                "api_key",
                "access_token",
                "accessToken",
            ]
            .iter()
            .find_map(|k| {
                body.get(*k)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
            if ok {
                if let Some(rk) = runtime_key {
                    // Best-effort workspace resolution via controlKey
                    let mut workspace_id: Option<String> = None;
                    if let Some(ck) = control_key {
                        if let Ok((true, _, cur)) = opendesign_request_json(
                            state,
                            &format!("{OPENDESIGN_API_BASE}/workspaces/current"),
                            reqwest::Method::GET,
                            Some(ck),
                            None,
                        )
                        .await
                        {
                            workspace_id = cur
                                .get("activeWorkspaceId")
                                .or_else(|| cur.get("workspaceId"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                        }
                        if workspace_id.is_none() {
                            if let Ok((true, _, list)) = opendesign_request_json(
                                state,
                                &format!("{OPENDESIGN_API_BASE}/workspaces"),
                                reqwest::Method::GET,
                                Some(ck),
                                None,
                            )
                            .await
                            {
                                let ids: Vec<String> = list
                                    .get("items")
                                    .and_then(Value::as_array)
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|item| {
                                                item.get("workspaceId")
                                                    .and_then(Value::as_str)
                                                    .map(str::trim)
                                                    .filter(|s| !s.is_empty())
                                                    .map(str::to_string)
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                if ids.len() == 1 {
                                    workspace_id = ids.into_iter().next();
                                }
                            }
                        }
                    }
                    let mut psd = Map::new();
                    psd.insert("authMethod".into(), json!("oauth"));
                    if let Some(ck) = control_key {
                        psd.insert("opendesignControlKey".into(), json!(ck));
                    }
                    if let Some(wid) = workspace_id {
                        psd.insert("opendesignWorkspaceId".into(), json!(wid));
                    }
                    let mut m = Map::new();
                    m.insert("accessToken".into(), json!(rk));
                    m.insert("refreshToken".into(), Value::Null);
                    m.insert(
                        "email".into(),
                        body.get("user")
                            .and_then(|u| u.get("email"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(|s| json!(s))
                            .unwrap_or(Value::Null),
                    );
                    m.insert("providerSpecificData".into(), Value::Object(psd));
                    return Ok(PollOutcome::Success(m));
                }
                if control_key.is_some() {
                    return pending_res("no_runtime_key", None, false, true);
                }
            }
            if matches!(status, 401 | 404 | 410)
                || matches!(
                    st_str.as_str(),
                    "expired" | "canceled" | "cancelled" | "denied" | "rejected"
                )
            {
                let denied = st_str == "denied" || st_str == "rejected";
                let desc = body
                    .get("message")
                    .or_else(|| body.get("error").and_then(|e| e.get("message")))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    if denied {
                        "access_denied"
                    } else {
                        "expired_token"
                    },
                    desc,
                    false,
                    false,
                );
            }
            pending_res("authorization_pending", None, true, false)
        }
        "minimax-code" | "minimax-code-global" => {
            let account = if provider == "minimax-code-global" {
                "https://account.minimax.io"
            } else {
                "https://account.minimax.cn"
            };
            let token_url = format!("{account}/oauth2/token");
            let poll_by_user = extra_data
                .and_then(|e| e.get("_minimaxPollByUser"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let verifier = code_verifier.unwrap_or("");
            let code_field = if poll_by_user {
                "user_code"
            } else {
                "device_code"
            };
            let client = state.http.client_for(&token_url, None)?;
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .post(&token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        (code_field, device_code),
                        ("client_id", "mcode-public"),
                        ("code_verifier", verifier),
                    ])
                    .send(),
            )
            .await
            .map_err(|_| "MiniMax poll timed out".to_string())?
            .map_err(|e| e.to_string())?;
            let status_code = resp.status().as_u16();
            let body: Value = resp.json().await.unwrap_or_else(
                |_| json!({ "error": format!("invalid_json_response (HTTP {status_code})") }),
            );
            if let Some(st) = body
                .get("status")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return match st {
                    "pending" => pending_res("authorization_pending", None, true, false),
                    "slow_down" => pending_res("slow_down", None, true, false),
                    "denied" | "access_denied" => pending_res("access_denied", None, false, false),
                    "expired" | "expired_token" => pending_res("expired_token", None, false, false),
                    other => pending_res(&format!("unexpected_status:{other}"), None, false, false),
                };
            }
            if let Some(err) = body
                .get("error")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let desc = body
                    .get("error_description")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                return pending_res(
                    err,
                    desc,
                    err == "authorization_pending" || err == "slow_down",
                    false,
                );
            }
            let Some(at) = body
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return pending_res("no_access_token", None, false, false);
            };
            let rt = body
                .get("refresh_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let exp = body
                .get("expires_in")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(3600);
            let mut m = Map::new();
            m.insert("accessToken".into(), json!(at));
            m.insert("refreshToken".into(), json!(rt));
            m.insert("expiresIn".into(), json!(exp));
            Ok(PollOutcome::Success(m))
        }
        _ => Err(format!(
            "Provider {provider} does not support device code flow"
        )),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Persist / Reconnect Connection (`saveOAuthConnection` in `[action]/route.js`)
// ─────────────────────────────────────────────────────────────────────────────

async fn persist_oauth_connection(
    state: &AppState,
    provider: &str,
    mut token_data: Map<String, Value>,
    reconnect_id: Option<&str>,
    auth_type: &str,
) -> Result<Connection, (u16, String)> {
    // Compute expiresAt if absent and expiresIn is a positive number
    let has_expires_at = token_data
        .get("expiresAt")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let computed_expires_at: Value = if has_expires_at {
        token_data.get("expiresAt").cloned().unwrap_or(Value::Null)
    } else if let Some(exp_in) = token_data
        .get("expiresIn")
        .and_then(Value::as_i64)
        .filter(|&v| v > 0)
    {
        json!(iso_from_now_secs(exp_in))
    } else {
        Value::Null
    };

    if let Some(cid) = reconnect_id.filter(|s| !s.is_empty()) {
        let existing = state
            .db
            .get_provider_connection_by_id(cid)
            .await
            .map_err(|e| (500, e.to_string()))?;
        let Some(existing) = existing.filter(|c| c.provider == provider) else {
            return Err((
                404,
                "Connection to reconnect not found for this provider".to_string(),
            ));
        };
        let test_status = if token_data.get("isActive") == Some(&Value::Bool(false)) {
            "unavailable"
        } else {
            "active"
        };
        let new_psd = token_data.remove("providerSpecificData");
        for skip in ["provider", "name", "priority", "isActive", "expiresAt"] {
            token_data.remove(skip);
        }
        let mut patch = Map::new();
        patch.insert("authType".into(), json!(auth_type));
        for (k, v) in token_data {
            if !v.is_null() {
                patch.insert(k, v);
            }
        }
        patch.insert("expiresAt".into(), computed_expires_at);
        patch.insert("testStatus".into(), json!(test_status));
        if let Some(Value::Object(npsd)) = new_psd {
            let mut merged = existing.provider_specific_data();
            for (k, v) in npsd {
                merged.insert(k, v);
            }
            patch.insert("providerSpecificData".into(), Value::Object(merged));
        }
        return state
            .db
            .update_provider_connection(&existing.id, patch)
            .await
            .map_err(|e| (500, e.to_string()))?
            .ok_or_else(|| (500, "Failed to update connection".to_string()));
    }

    let test_status = if token_data.get("isActive") == Some(&Value::Bool(false)) {
        "unavailable"
    } else {
        "active"
    };
    let mut data = Map::new();
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!(auth_type));
    for (k, v) in token_data {
        data.insert(k, v);
    }
    data.insert("expiresAt".into(), computed_expires_at);
    data.insert("testStatus".into(), json!(test_status));

    state
        .db
        .create_provider_connection(data)
        .await
        .map_err(|e| (500, e.to_string()))
}

fn conn_summary_full(conn: &Connection) -> Value {
    let mut obj = Map::new();
    obj.insert("id".into(), json!(conn.id));
    obj.insert("provider".into(), json!(conn.provider));
    obj.insert("email".into(), json!(conn.email));
    if let Some(dn) = conn.get("displayName") {
        obj.insert("displayName".into(), dn.clone());
    }
    Value::Object(obj)
}

// ─────────────────────────────────────────────────────────────────────────────
// HTTP Handlers: `GET /api/oauth/{provider}/{action}` & `POST /api/oauth/{provider}/{action}`
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/oauth/{provider}/{action}`
/// Handles: `authorize`, `start-proxy`, `poll-status`, `stop-proxy`, `ide-status`,
/// `device-code`, `lease-status`
/// (reference: `src/app/api/oauth/[provider]/[action]/route.js`).
pub async fn oauth_action_get(
    State(state): State<AppState>,
    Path((raw_provider, action)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let provider = canonical_oauth_provider(&raw_provider);
    let q: HashMap<String, String> = uri
        .query()
        .map(|s| {
            url::form_urlencoded::parse(s.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();

    match action.as_str() {
        "authorize" => {
            if provider == "xiaomi-mimo" {
                let (pub_b64, priv_key) = x25519_generate_keypair();
                let st = q
                    .get("state")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                let proxy_res =
                    start_provider_proxy(state.clone(), "xiaomi-mimo", None, false, None).await;
                if proxy_res.get("success") != Some(&Value::Bool(true)) {
                    let reason = proxy_res
                        .get("reason")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    return json_response(
                        500,
                        &json!({ "error": format!("Failed to start callback server: {reason}") }),
                        &[],
                    );
                }
                let redirect_uri = proxy_res
                    .get("callbackUrl")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let port = proxy_res.get("port").and_then(Value::as_u64).unwrap_or(0);
                if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                    g.insert(
                        st.clone(),
                        ProxySession {
                            state: st.clone(),
                            code_verifier: String::new(),
                            redirect_uri: redirect_uri.clone(),
                            nonce: None,
                            system_id: None,
                            reconnect_connection_id: None,
                            status: "pending".into(),
                            connection_id: None,
                            email: None,
                            error: None,
                            retried: false,
                            created_at: Instant::now(),
                            xiaomi_priv_key: Some(priv_key),
                            xiaomi_result: None,
                        },
                    );
                }
                let key_name = xiaomi_mimo_key_name();
                let authorize_url =
                    xiaomi_mimo_build_authorize_url(&pub_b64, &redirect_uri, &key_name);
                return json_response(
                    200,
                    &json!({
                        "state": st,
                        "authorizeUrl": authorize_url,
                        "redirectUri": redirect_uri,
                        "port": port,
                    }),
                    &[],
                );
            }

            let redirect_uri = q
                .get("redirect_uri")
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| "http://localhost:8080/callback".to_string());
            let mut meta = Map::new();
            for (k, v) in &q {
                if k != "redirect_uri" {
                    meta.insert(k.clone(), json!(v));
                }
            }
            if provider == "zed" {
                if let Ok(u) = url::Url::parse(&redirect_uri) {
                    if let Some(p) = u.port() {
                        meta.insert("nativeAppPort".into(), json!(p.to_string()));
                    }
                }
            }
            if provider == "chatgpt" && !meta.contains_key("clientId") {
                let mut known = get_chatgpt_client_id();
                if known.is_empty() {
                    known = saved_chatgpt_client_id(&state).await;
                }
                if !known.is_empty() {
                    meta.insert("clientId".into(), json!(known));
                }
            }
            match generate_auth_data(&state, &provider, &redirect_uri, &meta).await {
                Ok(data) => json_response(200, &data, &[]),
                Err(e) => json_response(500, &json!({ "error": e }), &[]),
            }
        }
        "start-proxy" => match provider.as_str() {
            "trae" | "windsurf" | "xiaomi-mimo" | "google-ai-plan" => {
                let res = start_provider_proxy(state.clone(), &provider, None, false, None).await;
                json_response(200, &res, &[])
            }
            "zed" => {
                let pref = q
                    .get("native_app_port")
                    .and_then(|s| s.parse::<u16>().ok())
                    .filter(|&p| p > 0)
                    .unwrap_or(ZED_DEFAULT_NATIVE_PORT);
                let res = start_provider_proxy(state.clone(), "zed", Some(pref), false, None).await;
                json_response(200, &res, &[])
            }
            "chatgpt" => {
                let mut res = start_provider_proxy(
                    state.clone(),
                    "chatgpt",
                    Some(CHATGPT_FIXED_PORT),
                    true,
                    None,
                )
                .await;
                let mut server_side = false;
                if res.get("success") == Some(&Value::Bool(true)) {
                    if let (Some(st), Some(cv), Some(ru), Some(nonce)) = (
                        q.get("state").filter(|s| !s.is_empty()),
                        q.get("code_verifier").filter(|s| !s.is_empty()),
                        q.get("redirect_uri").filter(|s| !s.is_empty()),
                        q.get("nonce").filter(|s| !s.is_empty()),
                    ) {
                        if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                            let now = Instant::now();
                            g.retain(|_, v| {
                                now.duration_since(v.created_at) < Duration::from_secs(300)
                            });
                            g.insert(
                                st.clone(),
                                ProxySession {
                                    state: st.clone(),
                                    code_verifier: cv.clone(),
                                    redirect_uri: ru.clone(),
                                    nonce: Some(nonce.clone()),
                                    system_id: None,
                                    reconnect_connection_id: q
                                        .get("reconnect_connection_id")
                                        .filter(|s| !s.is_empty())
                                        .cloned(),
                                    status: "pending".into(),
                                    connection_id: None,
                                    email: None,
                                    error: None,
                                    retried: false,
                                    created_at: now,
                                    xiaomi_priv_key: None,
                                    xiaomi_result: None,
                                },
                            );
                            server_side = true;
                        }
                    }
                }
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("serverSide".into(), json!(server_side));
                }
                json_response(200, &res, &[])
            }
            "codex" | "xai" => {
                let Some(app_port) = q.get("app_port").and_then(|s| s.parse::<u16>().ok()) else {
                    return json_response(400, &json!({ "error": "Missing app_port" }), &[]);
                };
                let fixed = if provider == "xai" {
                    XAI_FIXED_PORT
                } else {
                    CODEX_FIXED_PORT
                };
                let mut res = start_provider_proxy(
                    state.clone(),
                    &provider,
                    Some(fixed),
                    true,
                    Some(app_port),
                )
                .await;
                let mut server_side = false;
                if res.get("success") == Some(&Value::Bool(true)) {
                    if let (Some(st), Some(cv), Some(ru)) = (
                        q.get("state").filter(|s| !s.is_empty()),
                        q.get("code_verifier").filter(|s| !s.is_empty()),
                        q.get("redirect_uri").filter(|s| !s.is_empty()),
                    ) {
                        let store = if provider == "xai" {
                            &XAI_SESSIONS
                        } else {
                            &CODEX_SESSIONS
                        };
                        if let Ok(mut g) = store.lock() {
                            g.insert(
                                st.clone(),
                                ProxySession {
                                    state: st.clone(),
                                    code_verifier: cv.clone(),
                                    redirect_uri: ru.clone(),
                                    nonce: None,
                                    system_id: None,
                                    reconnect_connection_id: None,
                                    status: "pending".into(),
                                    connection_id: None,
                                    email: None,
                                    error: None,
                                    retried: false,
                                    created_at: Instant::now(),
                                    xiaomi_priv_key: None,
                                    xiaomi_result: None,
                                },
                            );
                            server_side = true;
                        }
                    }
                }
                if let Some(obj) = res.as_object_mut() {
                    obj.insert("serverSide".into(), json!(server_side));
                }
                json_response(200, &res, &[])
            }
            _ => json_response(
                400,
                &json!({ "error": "Proxy only supported for codex/xai/chatgpt/trae/windsurf/zed/xiaomi-mimo/google-ai-plan" }),
                &[],
            ),
        },
        "poll-status" => {
            let Some(st) = q.get("state").filter(|s| !s.is_empty()) else {
                return json_response(400, &json!({ "error": "Missing state" }), &[]);
            };
            let sess: Option<ProxySession> = match provider.as_str() {
                "trae" => TRAE_SESSION
                    .lock()
                    .ok()
                    .and_then(|g| g.clone().filter(|s| s.state == *st)),
                "windsurf" => WINDSURF_SESSION
                    .lock()
                    .ok()
                    .and_then(|g| g.clone().filter(|s| s.state == *st)),
                "zed" => ZED_SESSION
                    .lock()
                    .ok()
                    .and_then(|g| g.clone().filter(|s| s.state == *st)),
                "xai" => XAI_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned()),
                "codex" => CODEX_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned()),
                "chatgpt" => CHATGPT_SESSIONS
                    .lock()
                    .ok()
                    .and_then(|g| g.get(st).cloned()),
                "xiaomi-mimo" => XIAOMI_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned()),
                "google-ai-plan" => GOOGLE_AI_PLAN_SESSIONS
                    .lock()
                    .ok()
                    .and_then(|g| g.get(st).cloned()),
                _ => {
                    return json_response(
                        400,
                        &json!({ "error": "Poll only supported for codex/xai/trae/windsurf/zed/xiaomi-mimo/google-ai-plan" }),
                        &[],
                    );
                }
            };
            let Some(s) = sess else {
                return json_response(200, &json!({ "status": "unknown" }), &[]);
            };
            if s.status == "done" || s.status == "error" {
                if provider == "xiaomi-mimo" {
                    let payload = json!({
                        "status": s.status,
                        "result": s.xiaomi_result,
                        "error": s.error,
                    });
                    if s.status == "error" {
                        if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                            g.remove(st);
                        }
                        stop_proxy("xiaomi-mimo");
                    }
                    return json_response(200, &payload, &[]);
                }
                let payload = json!({
                    "status": s.status,
                    "connectionId": s.connection_id,
                    "email": s.email,
                    "error": s.error,
                });
                match provider.as_str() {
                    "trae" => {
                        if let Ok(mut g) = TRAE_SESSION.lock() {
                            if g.as_ref().is_some_and(|x| x.state == *st) {
                                *g = None;
                            }
                        }
                    }
                    "windsurf" => {
                        if let Ok(mut g) = WINDSURF_SESSION.lock() {
                            if g.as_ref().is_some_and(|x| x.state == *st) {
                                *g = None;
                            }
                        }
                    }
                    "zed" => {
                        if let Ok(mut g) = ZED_SESSION.lock() {
                            if g.as_ref().is_some_and(|x| x.state == *st) {
                                *g = None;
                            }
                        }
                    }
                    "xai" => {
                        if let Ok(mut g) = XAI_SESSIONS.lock() {
                            g.remove(st);
                        }
                    }
                    "codex" => {
                        if let Ok(mut g) = CODEX_SESSIONS.lock() {
                            g.remove(st);
                        }
                    }
                    "chatgpt" => {
                        if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                            g.remove(st);
                        }
                    }
                    "google-ai-plan" => {
                        if let Ok(mut g) = GOOGLE_AI_PLAN_SESSIONS.lock() {
                            g.remove(st);
                        }
                    }
                    _ => {}
                }
                return json_response(200, &payload, &[]);
            }
            json_response(200, &json!({ "status": s.status }), &[])
        }
        "stop-proxy" => {
            if !matches!(
                provider.as_str(),
                "trae"
                    | "windsurf"
                    | "zed"
                    | "xai"
                    | "codex"
                    | "chatgpt"
                    | "xiaomi-mimo"
                    | "google-ai-plan"
            ) {
                return json_response(
                    400,
                    &json!({ "error": "Proxy only supported for codex/xai/trae/windsurf/zed/xiaomi-mimo/google-ai-plan" }),
                    &[],
                );
            }
            stop_proxy(&provider);
            json_response(200, &json!({ "success": true }), &[])
        }
        "ide-status" => {
            if provider != "trae" && provider != "windsurf" {
                return json_response(
                    400,
                    &json!({ "error": "ide-status only supported for trae/windsurf" }),
                    &[],
                );
            }
            let status = detect_ide_installed(&provider).await;
            json_response(200, &status, &[])
        }
        "device-code" => {
            let Some((flow_type, _, _, pkce_bytes)) = provider_flow_info(&provider) else {
                return json_response(
                    500,
                    &json!({ "error": format!("Unknown provider: {raw_provider}") }),
                    &[],
                );
            };
            if flow_type != "device_code" {
                return json_response(
                    400,
                    &json!({ "error": "Provider does not support device code flow" }),
                    &[],
                );
            }
            let (pkce_verifier, pkce_challenge, _) = generate_pkce(pkce_bytes);
            match request_device_code(&state, &provider, &pkce_challenge, &q).await {
                Ok(mut dd) => {
                    if let Some(obj) = dd.as_object_mut() {
                        if !obj.contains_key("codeVerifier") {
                            obj.insert("codeVerifier".into(), json!(pkce_verifier));
                        }
                    }
                    json_response(200, &dd, &[])
                }
                Err(e) => json_response(500, &json!({ "error": e }), &[]),
            }
        }
        "lease-status" => {
            if provider != "minimax-code" && provider != "minimax-code-global" {
                return json_response(
                    400,
                    &json!({ "error": "lease-status only supported for minimax-code/minimax-code-global" }),
                    &[],
                );
            }
            let data_dir = resolve_mcode_data_dir(q.get("data_dir").map(String::as_str));
            match request_mcode_status(&data_dir).await {
                Ok(st) => {
                    let mut out = Map::new();
                    out.insert("found".into(), json!(true));
                    out.insert("dataDir".into(), json!(data_dir));
                    if let Some(obj) = st.as_object() {
                        for (k, v) in obj {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    json_response(200, &Value::Object(out), &[])
                }
                Err((code, msg)) => json_response(
                    200,
                    &json!({
                        "found": false,
                        "dataDir": data_dir,
                        "error": code,
                        "message": msg,
                    }),
                    &[],
                ),
            }
        }
        _ => json_response(400, &json!({ "error": "Unknown action" }), &[]),
    }
}

/// `POST /api/oauth/{provider}/{action}`
/// Handles: `lease-connect`, `register-session`, `exchange`, `poll`, `manual-code`
/// (reference: `src/app/api/oauth/[provider]/[action]/route.js`).
pub async fn oauth_action_post(
    State(state): State<AppState>,
    Path((raw_provider, action)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let provider = canonical_oauth_provider(&raw_provider);
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(
            400,
            &json!({ "error": "Invalid or empty request body" }),
            &[],
        );
    };

    match action.as_str() {
        "lease-connect" => {
            if provider != "minimax-code" && provider != "minimax-code-global" {
                return json_response(
                    400,
                    &json!({ "error": "lease-connect only supported for minimax-code/minimax-code-global" }),
                    &[],
                );
            }
            let data_dir = resolve_mcode_data_dir(body.get("dataDir").and_then(Value::as_str));
            if let Err((code, msg)) = request_mcode_lease(&data_dir).await {
                return json_response(409, &json!({ "error": msg, "code": code }), &[]);
            }
            if let Err((code, msg)) = resolve_mcode_lease_endpoint(&data_dir) {
                return json_response(409, &json!({ "error": msg, "code": code }), &[]);
            }
            let existing = state
                .db
                .get_provider_connections(ConnectionFilter {
                    provider: Some(provider.clone()),
                    is_active: None,
                })
                .await
                .unwrap_or_default()
                .into_iter()
                .find(|c| {
                    c.auth_type == "mcode-lease"
                        && resolve_mcode_data_dir(
                            c.provider_specific_data()
                                .get("mcodeDataDir")
                                .and_then(Value::as_str),
                        ) == data_dir
                });
            if let Some(ex) = existing {
                return json_response(
                    200,
                    &json!({
                        "success": true,
                        "connection": { "id": ex.id, "provider": ex.provider },
                        "reused": true,
                    }),
                    &[],
                );
            }
            let mut data = Map::new();
            data.insert("provider".into(), json!(provider));
            data.insert("authType".into(), json!("mcode-lease"));
            data.insert(
                "name".into(),
                json!(if provider == "minimax-code-global" {
                    "MiniMax Desktop (Lease, Global)"
                } else {
                    "MiniMax Desktop (Lease)"
                }),
            );
            data.insert(
                "providerSpecificData".into(),
                json!({ "mcodeDataDir": data_dir }),
            );
            data.insert("testStatus".into(), json!("active"));
            match state.db.create_provider_connection(data).await {
                Ok(conn) => json_response(
                    200,
                    &json!({
                        "success": true,
                        "connection": { "id": conn.id, "provider": conn.provider },
                    }),
                    &[],
                ),
                Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
            }
        }
        "register-session" => {
            let query_state = uri.query().and_then(|qs| {
                url::form_urlencoded::parse(qs.as_bytes())
                    .find(|(k, _)| k == "state")
                    .map(|(_, v)| v.into_owned())
            });
            let st = query_state.filter(|s| !s.is_empty()).or_else(|| {
                body.get("state")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
            let Some(st) = st else {
                return json_response(400, &json!({ "error": "Missing state" }), &[]);
            };
            let ok = match provider.as_str() {
                "trae" => {
                    if let Ok(mut g) = TRAE_SESSION.lock() {
                        *g = Some(ProxySession {
                            state: st,
                            code_verifier: String::new(),
                            redirect_uri: String::new(),
                            nonce: None,
                            system_id: None,
                            reconnect_connection_id: None,
                            status: "pending".into(),
                            connection_id: None,
                            email: None,
                            error: None,
                            retried: false,
                            created_at: Instant::now(),
                            xiaomi_priv_key: None,
                            xiaomi_result: None,
                        });
                        true
                    } else {
                        false
                    }
                }
                "windsurf" => {
                    if let Ok(mut g) = WINDSURF_SESSION.lock() {
                        *g = Some(ProxySession {
                            state: st,
                            code_verifier: String::new(),
                            redirect_uri: String::new(),
                            nonce: None,
                            system_id: None,
                            reconnect_connection_id: None,
                            status: "pending".into(),
                            connection_id: None,
                            email: None,
                            error: None,
                            retried: false,
                            created_at: Instant::now(),
                            xiaomi_priv_key: None,
                            xiaomi_result: None,
                        });
                        true
                    } else {
                        false
                    }
                }
                "zed" => {
                    let cv = body
                        .get("codeVerifier")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if cv.is_empty() {
                        false
                    } else if let Ok(mut g) = ZED_SESSION.lock() {
                        *g = Some(ProxySession {
                            state: st,
                            code_verifier: cv.to_string(),
                            redirect_uri: String::new(),
                            nonce: None,
                            system_id: body
                                .get("systemId")
                                .and_then(Value::as_str)
                                .map(str::to_string),
                            reconnect_connection_id: None,
                            status: "pending".into(),
                            connection_id: None,
                            email: None,
                            error: None,
                            retried: false,
                            created_at: Instant::now(),
                            xiaomi_priv_key: None,
                            xiaomi_result: None,
                        });
                        true
                    } else {
                        false
                    }
                }
                "google-ai-plan" => {
                    let cv = body
                        .get("codeVerifier")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let ru = body
                        .get("redirectUri")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let expected = get_running_proxy_info("google-ai-plan").map(|(p, _)| {
                        format!("http://127.0.0.1:{p}{GOOGLE_AI_PLAN_CALLBACK_PATH}")
                    });
                    if cv.is_empty() || ru.is_empty() || expected.as_deref() != Some(ru) {
                        false
                    } else if let Ok(mut g) = GOOGLE_AI_PLAN_SESSIONS.lock() {
                        let now = Instant::now();
                        g.retain(|_, v| {
                            now.duration_since(v.created_at) <= Duration::from_secs(600)
                        });
                        g.insert(
                            st.clone(),
                            ProxySession {
                                state: st,
                                code_verifier: cv.to_string(),
                                redirect_uri: ru.to_string(),
                                nonce: None,
                                system_id: None,
                                reconnect_connection_id: body
                                    .get("reconnectConnectionId")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_string),
                                status: "pending".into(),
                                connection_id: None,
                                email: None,
                                error: None,
                                retried: false,
                                created_at: now,
                                xiaomi_priv_key: None,
                                xiaomi_result: None,
                            },
                        );
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    return json_response(
                        400,
                        &json!({ "error": "register-session only supported for trae/windsurf/zed/google-ai-plan" }),
                        &[],
                    );
                }
            };
            json_response(200, &json!({ "success": ok }), &[])
        }
        "exchange" => {
            let code = body.get("code").and_then(Value::as_str).unwrap_or("");
            let redirect_uri = body
                .get("redirectUri")
                .or_else(|| body.get("redirect_uri"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let code_verifier = body
                .get("codeVerifier")
                .or_else(|| body.get("code_verifier"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let st = body.get("state").and_then(Value::as_str).unwrap_or("");
            let reconnect_id = body
                .get("reconnectConnectionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let mut meta = body
                .get("meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(sid) = body
                .get("systemId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                meta.insert("systemId".into(), json!(sid));
            }

            // 1. Xiaomi MiMo: callback already decrypted the sk
            if provider == "xiaomi-mimo" {
                if st.is_empty() {
                    return json_response(400, &json!({ "error": "Missing state" }), &[]);
                }
                let sess = XIAOMI_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned());
                let Some(sess) = sess.filter(|s| s.status == "done" && s.xiaomi_result.is_some())
                else {
                    let msg = XIAOMI_SESSIONS
                        .lock()
                        .ok()
                        .and_then(|g| g.get(st).and_then(|s| s.error.clone()))
                        .unwrap_or_else(|| {
                            "OAuth session not completed. Please restart the login flow.".into()
                        });
                    return json_response(400, &json!({ "error": msg }), &[]);
                };
                let res = sess.xiaomi_result.unwrap_or(Value::Null);
                let uid = match res.get("uid") {
                    Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
                    Some(Value::Number(n)) => Some(n.to_string()),
                    _ => None,
                };
                let at = res.get("accessToken").and_then(Value::as_str).unwrap_or("");
                let base_url = res
                    .get("baseUrl")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(XIAOMI_DEFAULT_BASE_URL);
                let pt = read_desktop_pass_token().await;

                let mut data = Map::new();
                data.insert("provider".into(), json!("xiaomi-mimo"));
                data.insert("authType".into(), json!("oauth"));
                data.insert("accessToken".into(), json!(at));
                data.insert("refreshToken".into(), Value::Null);
                data.insert(
                    "expiresAt".into(),
                    json!(iso_from_now_secs(365 * 24 * 60 * 60)),
                );
                data.insert(
                    "email".into(),
                    uid.as_ref()
                        .map(|u| json!(format!("{u}@xiaomi")))
                        .unwrap_or(Value::Null),
                );
                data.insert(
                    "displayName".into(),
                    json!(match &uid {
                        Some(u) => format!("Xiaomi {u}"),
                        None => "Xiaomi MiMo".to_string(),
                    }),
                );
                data.insert(
                    "providerSpecificData".into(),
                    json!({
                        "uid": uid,
                        "baseUrl": base_url,
                        "authMethod": "oauth",
                        "mimoPassToken": pt.as_ref().map(|p| p.pass_token.as_str()),
                        "mimoUserId": pt.as_ref().and_then(|p| p.user_id.as_deref()),
                        "mimoCUserId": pt.as_ref().and_then(|p| p.c_user_id.as_deref()),
                    }),
                );
                data.insert("testStatus".into(), json!("active"));
                let created = state.db.create_provider_connection(data).await;
                if let Ok(mut g) = XIAOMI_SESSIONS.lock() {
                    g.remove(st);
                }
                stop_proxy("xiaomi-mimo");
                return match created {
                    Ok(conn) => json_response(
                        200,
                        &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                        &[],
                    ),
                    Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
                };
            }

            // 2. Trae / Windsurf: raw callback URL or pasted token
            if provider == "trae" || provider == "windsurf" {
                let token = code.trim();
                if token.is_empty() {
                    return json_response(
                        400,
                        &json!({ "error": "Missing token or callback URL" }),
                        &[],
                    );
                }
                match exchange_tokens(&state, &provider, token, "", "", st, &meta).await {
                    Ok(tok_data) => {
                        let auth_type = if provider == "windsurf" {
                            "api_key"
                        } else {
                            "oauth"
                        };
                        match persist_oauth_connection(&state, &provider, tok_data, None, auth_type)
                            .await
                        {
                            Ok(conn) => json_response(
                                200,
                                &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                                &[],
                            ),
                            Err((sc, e)) => json_response(sc, &json!({ "error": e }), &[]),
                        }
                    }
                    Err(e) => json_response(500, &json!({ "error": e }), &[]),
                }
            } else if provider == "chatgpt" && !(code.starts_with("eyJ") && code.contains('.')) {
                // 3. ChatGPT (SIWC)
                let sess = CHATGPT_SESSIONS
                    .lock()
                    .ok()
                    .and_then(|g| g.get(st).cloned());
                let Some(sess) = sess else {
                    return json_response(
                        400,
                        &json!({ "error": "This ChatGPT sign-in expired or was already completed. Start sign-in again." }),
                        &[],
                    );
                };
                if sess.status == "done" {
                    return json_response(
                        200,
                        &json!({
                            "success": true,
                            "connection": {
                                "id": sess.connection_id,
                                "provider": provider,
                                "email": sess.email,
                            }
                        }),
                        &[],
                    );
                }
                if code.is_empty() {
                    return json_response(
                        400,
                        &json!({ "error": "No authorization code received" }),
                        &[],
                    );
                }
                if let Some(mcid) = meta.get("clientId").and_then(Value::as_str) {
                    remember_chatgpt_client_id(mcid);
                }
                if !meta.contains_key("clientId") {
                    let known = get_chatgpt_client_id();
                    if !known.is_empty() {
                        meta.insert("clientId".into(), json!(known));
                    }
                }
                if let Some(n) = &sess.nonce {
                    meta.insert("nonce".into(), json!(n));
                }
                match exchange_chatgpt_token(
                    &state,
                    code,
                    &sess.redirect_uri,
                    &sess.code_verifier,
                    &meta,
                )
                .await
                {
                    Ok(tok_data) => {
                        match persist_oauth_connection(
                            &state,
                            &provider,
                            tok_data,
                            reconnect_id,
                            "oauth",
                        )
                        .await
                        {
                            Ok(conn) => {
                                if let Ok(mut g) = CHATGPT_SESSIONS.lock() {
                                    if let Some(s) = g.get_mut(st) {
                                        s.status = "done".into();
                                        s.connection_id = Some(conn.id.clone());
                                        s.email = conn.email.clone();
                                    }
                                }
                                json_response(
                                    200,
                                    &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                                    &[],
                                )
                            }
                            Err((sc, e)) => json_response(sc, &json!({ "error": e }), &[]),
                        }
                    }
                    Err((_, e)) => json_response(500, &json!({ "error": e }), &[]),
                }
            } else if code.starts_with("eyJ") && code.contains('.') {
                // 4. Raw JWT access token pasted directly into exchange
                let info = extract_codex_account_info(code);
                let direct = decode_jwt_payload(code).unwrap_or(Value::Null);
                let account_id = info.chatgpt_account_id.or_else(|| {
                    direct
                        .get("account_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
                let plan_type = info.chatgpt_plan_type.or_else(|| {
                    direct
                        .get("plan_type")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
                let email = info.email.or_else(|| {
                    direct
                        .get("email")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
                let mut psd = Map::new();
                psd.insert("authMethod".into(), json!("access_token"));
                if let Some(a) = account_id {
                    psd.insert("chatgptAccountId".into(), json!(a));
                }
                if let Some(p) = plan_type {
                    psd.insert("chatgptPlanType".into(), json!(p));
                }
                let mut data = Map::new();
                data.insert("provider".into(), json!(provider));
                data.insert("authType".into(), json!("access_token"));
                data.insert("accessToken".into(), json!(code));
                data.insert("email".into(), json!(email));
                data.insert("providerSpecificData".into(), Value::Object(psd));
                data.insert("testStatus".into(), json!("active"));
                match state.db.create_provider_connection(data).await {
                    Ok(conn) => json_response(
                        200,
                        &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                        &[],
                    ),
                    Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
                }
            } else {
                // 5. Standard authorization_code / PKCE exchange
                let no_pkce = matches!(provider.as_str(), "cline" | "clinepass" | "kimchi");
                if code.is_empty()
                    || redirect_uri.is_empty()
                    || (code_verifier.is_empty() && !no_pkce)
                {
                    return json_response(400, &json!({ "error": "Missing required fields" }), &[]);
                }
                match exchange_tokens(
                    &state,
                    &provider,
                    code,
                    redirect_uri,
                    code_verifier,
                    st,
                    &meta,
                )
                .await
                {
                    Ok(tok_data) => {
                        match persist_oauth_connection(
                            &state,
                            &provider,
                            tok_data,
                            reconnect_id,
                            "oauth",
                        )
                        .await
                        {
                            Ok(conn) => json_response(
                                200,
                                &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                                &[],
                            ),
                            Err((sc, e)) => json_response(sc, &json!({ "error": e }), &[]),
                        }
                    }
                    Err(e) => json_response(500, &json!({ "error": e }), &[]),
                }
            }
        }
        "poll" => {
            let device_code = body
                .get("deviceCode")
                .or_else(|| body.get("device_code"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if device_code.is_empty() {
                return json_response(400, &json!({ "error": "Missing device code" }), &[]);
            }
            let code_verifier = body
                .get("codeVerifier")
                .or_else(|| body.get("code_verifier"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let extra_data = body.get("extraData").and_then(Value::as_object);
            let reconnect_id = body
                .get("reconnectConnectionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());

            let no_pkce = matches!(
                provider.as_str(),
                "github"
                    | "kimi"
                    | "kilocode"
                    | "codebuddy-cn"
                    | "codebuddy-intl"
                    | "glm"
                    | "nous"
                    | "opencode-go"
                    | "opencode-zen"
                    | "opendesign-go"
                    | "kiro"
            );
            if !no_pkce && code_verifier.is_none() {
                return json_response(400, &json!({ "error": "Missing code verifier" }), &[]);
            }

            match poll_for_token(&state, &provider, device_code, code_verifier, extra_data).await {
                Ok(PollOutcome::Success(tokens)) => {
                    let provider_id = if provider == "kimi-coding" {
                        "kimi"
                    } else {
                        provider.as_str()
                    };
                    match persist_oauth_connection(
                        &state,
                        provider_id,
                        tokens,
                        reconnect_id,
                        "oauth",
                    )
                    .await
                    {
                        Ok(conn) => json_response(
                            200,
                            &json!({
                                "success": true,
                                "connection": {
                                    "id": conn.id,
                                    "provider": conn.provider,
                                }
                            }),
                            &[],
                        ),
                        Err((sc, e)) => json_response(sc, &json!({ "error": e }), &[]),
                    }
                }
                Ok(PollOutcome::Pending {
                    error,
                    error_description,
                    pending,
                    fatal,
                }) => {
                    let is_pending =
                        pending || error == "authorization_pending" || error == "slow_down";
                    let mut out = Map::new();
                    out.insert("success".into(), json!(false));
                    out.insert("error".into(), json!(error));
                    if let Some(desc) = error_description {
                        out.insert("errorDescription".into(), json!(desc));
                    }
                    out.insert("pending".into(), json!(is_pending));
                    if fatal {
                        out.insert("fatal".into(), json!(true));
                    }
                    json_response(200, &Value::Object(out), &[])
                }
                Err(e) => json_response(500, &json!({ "error": e }), &[]),
            }
        }
        "manual-code" => {
            if provider != "xai" {
                return json_response(
                    400,
                    &json!({ "error": "Manual code only supported for xai" }),
                    &[],
                );
            }
            let code = body
                .get("code")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let st = body
                .get("state")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let sess = if st.is_empty() {
                None
            } else {
                XAI_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned())
            };
            let Some(sess) = sess else {
                return json_response(
                    500,
                    &json!({ "error": "xAI OAuth session not found; restart the login flow and paste the code again" }),
                    &[],
                );
            };
            if code.is_empty() {
                return json_response(
                    500,
                    &json!({ "error": "Missing xAI authorization code" }),
                    &[],
                );
            }
            let res = async {
                let tok_data = exchange_tokens(
                    &state,
                    "xai",
                    code,
                    &sess.redirect_uri,
                    &sess.code_verifier,
                    st,
                    &Map::new(),
                )
                .await?;
                persist_oauth_connection(&state, "xai", tok_data, None, "oauth")
                    .await
                    .map_err(|(_, e)| e)
            }
            .await;
            if let Ok(mut g) = XAI_SESSIONS.lock() {
                g.remove(st);
            }
            stop_proxy("xai");
            match res {
                Ok(conn) => json_response(
                    200,
                    &json!({ "success": true, "connection": conn_summary_full(&conn) }),
                    &[],
                ),
                Err(e) => json_response(500, &json!({ "error": e }), &[]),
            }
        }
        _ => json_response(400, &json!({ "error": "Unknown action" }), &[]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_project_and_tier_validation() {
        // `readProjectId` strips `projects/` and rejects local sentinels.
        assert_eq!(
            read_antigravity_project(&json!({ "cloudaicompanionProject": "projects/my-proj-1" }))
                .unwrap(),
            "my-proj-1"
        );
        assert_eq!(
            read_antigravity_project(&json!({ "cloudaicompanionProject": { "id": "my-proj-2" } }))
                .unwrap(),
            "my-proj-2"
        );
        assert_eq!(read_antigravity_project(&json!({})).unwrap(), "");
        assert!(read_antigravity_project(&json!({ "project": "default-cli-project" })).is_err());
        assert!(read_antigravity_project(&json!({ "project": "Bad_Project" })).is_err());
        // Non-string, non-object project is a hard error, not "missing".
        assert!(read_antigravity_project(&json!({ "project": 7 })).is_err());

        // `loginTier` prefers paidTier, then currentTier, then the default allowed tier.
        let paid = json!({
            "paidTier": { "id": "tier-paid" },
            "currentTier": { "id": "tier-cur" },
            "allowedTiers": [{ "id": "tier-def", "isDefault": true }],
        });
        assert_eq!(
            login_tier(&paid).unwrap(),
            ("tier-paid".into(), "tier-paid".into())
        );
        let free = json!({
            "allowedTiers": [{ "id": "tier-def", "is_default": true }],
        });
        assert_eq!(
            login_tier(&free).unwrap(),
            (String::new(), "tier-def".into())
        );
        // Missing `allowedTiers` is an eligibility failure.
        assert!(login_tier(&json!({ "paidTier": { "id": "x-y" } })).is_err());

        // Only a refusal for a *different*, understood tier is ignorable.
        let other_tier = json!({
            "ineligibleTiers": [
                { "tierId": "tier-a", "reasonCode": "DASHER_USER" }
            ]
        });
        assert!(check_antigravity_eligibility(&other_tier, "tier-b").is_ok());
        assert!(check_antigravity_eligibility(&other_tier, "tier-a").is_err());
        assert!(check_antigravity_eligibility(&other_tier, "").is_err());
        let unknown_reason = json!({
            "ineligibleTiers": [{ "tierId": "tier-a", "reasonCode": "SOMETHING_ELSE" }]
        });
        assert!(check_antigravity_eligibility(&unknown_reason, "tier-b").is_err());
        // Snake/camel mismatch inside one entry is a malformed payload.
        let mixed = json!({
            "ineligibleTiers": [
                { "tierId": "tier-a", "tier_id": "tier-z", "reasonCode": "DASHER_USER" }
            ]
        });
        assert!(check_antigravity_eligibility(&mixed, "tier-b").is_err());
        assert!(
            check_antigravity_eligibility(&json!({ "projectValidationError": 1 }), "t").is_err()
        );
    }

    #[test]
    fn antigravity_operation_url_stays_under_api_version() {
        let base = "https://cloudcode-pa.googleapis.com/v1internal:onboardUser";
        assert_eq!(
            antigravity_operation_url("v1internal/operations/abc", base).unwrap(),
            "https://cloudcode-pa.googleapis.com/v1internal/operations/abc"
        );
        assert_eq!(
            antigravity_operation_url("/operations/abc", base).unwrap(),
            "https://cloudcode-pa.googleapis.com/v1internal/operations/abc"
        );
        // Traversal, empty and version-prefixed-twice names are rejected.
        assert!(antigravity_operation_url("operations/../secret", base).is_err());
        assert!(antigravity_operation_url("", base).is_err());
        assert!(antigravity_operation_url("v1internal/v1internal/x", base).is_err());
        assert!(antigravity_operation_url(&"a".repeat(600), base).is_err());
    }

    #[test]
    fn x25519_rfc7748_test_vector() {
        // RFC 7748 §6.1 Alice's private key * Bob's public key
        let alice_priv: [u8; 32] =
            hex::decode("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")
                .unwrap()
                .try_into()
                .unwrap();
        let mut base = [0u8; 32];
        base[0] = 9;
        let alice_pub = x25519_scalarmult(&alice_priv, &base);
        assert_eq!(
            hex::encode(alice_pub),
            "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
        );
    }

    #[test]
    fn p256_dpop_es256_verifies_with_jsonwebtoken() {
        let key = DpopKey::generate().unwrap();
        let proof = key
            .sign_dpop_proof(
                "https://oauth2.googleapis.com/token",
                "jti-test-123",
                chrono::Utc::now().timestamp(),
                Some("nonce-abc"),
            )
            .unwrap();
        let dk = DecodingKey::from_ec_components(&key.x, &key.y).unwrap();
        let mut val = Validation::new(Algorithm::ES256);
        val.required_spec_claims.clear();
        val.validate_exp = false;
        let decoded = jsonwebtoken::decode::<Value>(&proof, &dk, &val).unwrap();
        assert_eq!(decoded.header.typ.as_deref(), Some("dpop+jwt"));
        assert_eq!(decoded.claims["htm"], json!("POST"));
        assert_eq!(
            decoded.claims["htu"],
            json!("https://oauth2.googleapis.com/token")
        );
        assert_eq!(decoded.claims["jti"], json!("jti-test-123"));
        assert_eq!(decoded.claims["nonce"], json!("nonce-abc"));
    }
}

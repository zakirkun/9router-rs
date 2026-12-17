//! Specialized native provider wire executors, transforms, signing helpers,
//! and provider-specific OAuth refresh handlers
//! (reference: `open-sse/executors/{github,vertex,codex,grok-cli,kiro,commandcode,zed,
//! codebuddy-cn,codebuddy-intl,iflow,kimi,mistral,minimax-code,mimo-free,opencode,trae,
//! google-ai-plan,cursor,windsurf,perplexity-web,deepseek-web}.js` and
//! `open-sse/services/tokenRefresh/providers.js`).

use crate::executor::default::RefreshedCredentials;
use crate::executor::refresh_lock::{is_unrecoverable_refresh_error, with_dedup_refresh};
use crate::executor::{ExecutorError, HttpClients};
use crate::secret::Secret;
use crate::translator::concerns::codex_schema::normalize_codex_tools;
use crate::translator::concerns::web_tools::apply_opencode_fingerprint_tools;
use crate::types::Credentials;
use base64::Engine;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use jsonwebtoken::{Algorithm, EncodingKey, Header as JwtHeader};
use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

// ─────────────────────────────────────────────────────────────────────────────
// Vertex AI Service Account (RS256 JWT) & ADC (`authorized_user`) Auth
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct VertexSaJson {
    pub project_id: String,
    pub client_email: String,
    pub private_key: String,
}

#[derive(Debug, Clone)]
pub struct VertexAdcJson {
    pub client_id: String,
    pub client_secret: String,
    pub refresh_token: String,
    pub quota_project_id: Option<String>,
}

/// Parse Google Service Account JSON stored in `credentials.apiKey`.
pub fn parse_vertex_sa_json(api_key: Option<&str>) -> Option<VertexSaJson> {
    let raw = api_key?.trim();
    if !raw.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("service_account") {
        return None;
    }
    Some(VertexSaJson {
        project_id: v.get("project_id").and_then(Value::as_str)?.to_string(),
        client_email: v.get("client_email").and_then(Value::as_str)?.to_string(),
        private_key: v.get("private_key").and_then(Value::as_str)?.to_string(),
    })
}

/// Parse Google ADC (`gcloud auth application-default login`) JSON stored in `credentials.apiKey`.
pub fn parse_vertex_adc_json(api_key: Option<&str>) -> Option<VertexAdcJson> {
    let raw = api_key?.trim();
    if !raw.starts_with('{') {
        return None;
    }
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.get("type").and_then(Value::as_str) != Some("authorized_user") {
        return None;
    }
    Some(VertexAdcJson {
        client_id: v.get("client_id").and_then(Value::as_str)?.to_string(),
        client_secret: v.get("client_secret").and_then(Value::as_str)?.to_string(),
        refresh_token: v.get("refresh_token").and_then(Value::as_str)?.to_string(),
        quota_project_id: v
            .get("quota_project_id")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

static VERTEX_TOKEN_CACHE: LazyLock<Mutex<HashMap<String, (String, i64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Serialize)]
struct GoogleJwtClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

/// Mint and cache a Google Cloud OAuth2 Bearer token from a Service Account JSON via RS256 JWT.
pub async fn mint_vertex_sa_token(
    clients: &HttpClients,
    sa: &VertexSaJson,
) -> Option<RefreshedCredentials> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(guard) = VERTEX_TOKEN_CACHE.lock() {
        if let Some((tok, exp_ms)) = guard.get(&sa.client_email) {
            if exp_ms - now_ms > 5 * 60 * 1000 {
                return Some(RefreshedCredentials {
                    access_token: Some(Secret::new(tok.clone())),
                    expires_in: Some(((exp_ms - now_ms) / 1000).max(60)),
                    ..Default::default()
                });
            }
        }
    }

    let pem = sa.private_key.replace("\\n", "\n");
    let key = EncodingKey::from_rsa_pem(pem.as_bytes()).ok()?;
    let now = chrono::Utc::now().timestamp();
    let claims = GoogleJwtClaims {
        iss: &sa.client_email,
        scope: "https://www.googleapis.com/auth/cloud-platform",
        aud: "https://oauth2.googleapis.com/token",
        iat: now,
        exp: now + 3600,
    };
    let assertion = jsonwebtoken::encode(&JwtHeader::new(Algorithm::RS256), &claims, &key).ok()?;

    let url = "https://oauth2.googleapis.com/token";
    let client = clients.client_for(url, None).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(20),
        client
            .post(url)
            .form(&[
                ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                ("assertion", assertion.as_str()),
            ])
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    let tok = data
        .get("access_token")
        .and_then(Value::as_str)?
        .to_string();
    let expires_in = data
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);
    let exp_ms = chrono::Utc::now().timestamp_millis() + expires_in * 1000;
    if let Ok(mut guard) = VERTEX_TOKEN_CACHE.lock() {
        guard.insert(sa.client_email.clone(), (tok.clone(), exp_ms));
    }
    Some(RefreshedCredentials {
        access_token: Some(Secret::new(tok)),
        expires_in: Some(expires_in),
        ..Default::default()
    })
}

/// Refresh a Google ADC `authorized_user` credential via `https://oauth2.googleapis.com/token`.
pub async fn refresh_google_oauth_token(
    clients: &HttpClients,
    refresh_token: &str,
    client_id: &str,
    client_secret: &str,
) -> Option<RefreshedCredentials> {
    let url = "https://oauth2.googleapis.com/token";
    let client = clients.client_for(url, None).ok()?;
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", client_id),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret));
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), client.post(url).form(&form).send())
        .await
        .ok()?
        .ok()?;
    if !resp.status().is_success() {
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        if is_unrecoverable_refresh_error(status, &text) {
            return Some(RefreshedCredentials::unrecoverable());
        }
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    let access_token = data
        .get("access_token")
        .and_then(Value::as_str)?
        .to_string();
    Some(RefreshedCredentials {
        access_token: Some(Secret::new(access_token)),
        refresh_token: data
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(Secret::new)
            .or_else(|| Some(Secret::new(refresh_token))),
        expires_in: data.get("expires_in").and_then(Value::as_i64),
        ..Default::default()
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// GitHub Copilot helpers (`/v1/messages` Claude routing & sanitization)
// ─────────────────────────────────────────────────────────────────────────────

pub fn is_copilot_claude_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("claude")
}

pub fn copilot_supports_responses(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    !(lower.contains("gemini") || lower.contains("claude"))
}

/// Sanitize non-`text`/non-`image_url` parts for Copilot `/chat/completions` (`github.js`).
pub fn sanitize_copilot_chat_messages(body: &mut Value) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    for msg in msgs.iter_mut() {
        let Some(parts) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut clean = Vec::with_capacity(parts.len());
        for part in parts.iter() {
            let ptype = part.get("type").and_then(Value::as_str).unwrap_or("");
            if ptype == "text" || ptype == "image_url" {
                if ptype == "text" && part.get("text").and_then(Value::as_str) == Some("") {
                    continue;
                }
                clean.push(part.clone());
            } else {
                let txt = part
                    .get("text")
                    .or_else(|| part.get("content"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| part.to_string());
                if !txt.is_empty() {
                    clean.push(json!({ "type": "text", "text": txt }));
                }
            }
        }
        if let Some(obj) = msg.as_object_mut() {
            if clean.is_empty() {
                obj.insert("content".into(), Value::Null);
            } else {
                obj.insert("content".into(), Value::Array(clean));
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CodeBuddy CN / Intl — WAF neutralization & code 6004 frequency-limit parser
// ─────────────────────────────────────────────────────────────────────────────

static CODEBUDDY_AGENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)you are claude code|claude.?code.+official.+cli|anthropic.+official.+cli|you are (?:cursor|windsurf|cline|aider|continue|copilot|cody)|you are an? (?:ai )?(?:coding |code )?agent|cc_entrypoint\s*=|<agent-identity>|<Behavior_Instructions>",
    )
    .unwrap_or_else(|_| Regex::new("$^").unwrap_or_else(|_| unreachable!()))
});

const CODEBUDDY_NEUTRAL_PROMPT: &str =
    "You are a helpful AI assistant that helps with software engineering tasks.";

/// Apply Tencent CodeBuddy WAF neutralization + forced stream + reasoning summary (`codebuddy-cn.js`).
pub fn transform_codebuddy_request(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.insert("stream".into(), Value::Bool(true));

    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        for msg in msgs.iter_mut() {
            if msg.get("role").and_then(Value::as_str) != Some("system") {
                continue;
            }
            let flat = match msg.get("content") {
                Some(Value::String(s)) => s.clone(),
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n"),
                _ => String::new(),
            };
            if !flat.is_empty() && (flat.len() > 2000 || CODEBUDDY_AGENT_RE.is_match(&flat)) {
                let is_str = msg.get("content").is_some_and(Value::is_string);
                if let Some(m) = msg.as_object_mut() {
                    if is_str {
                        m.insert("content".into(), json!(CODEBUDDY_NEUTRAL_PROMPT));
                    } else {
                        m.insert(
                            "content".into(),
                            json!([{ "type": "text", "text": CODEBUDDY_NEUTRAL_PROMPT }]),
                        );
                    }
                }
            }
        }
    }

    match obj.get("reasoning_effort").and_then(Value::as_str) {
        Some("none") | Some("off") => {
            obj.remove("reasoning_effort");
        }
        Some(_) => {
            obj.insert("reasoning_summary".into(), json!("auto"));
        }
        None => {}
    }
}

/// Detect CodeBuddy error code `6004` / Chinese frequency limit and map to HTTP 429 + reset ms.
pub fn parse_codebuddy_error(body_text: &str) -> Option<(u16, String, Option<i64>)> {
    let data: Value = serde_json::from_str(body_text).ok()?;
    let msg = data
        .get("msg")
        .or_else(|| data.get("message"))
        .or_else(|| data.get("error").and_then(|e| e.get("message")))
        .and_then(Value::as_str)
        .unwrap_or("");
    let code = data.get("code").and_then(Value::as_i64);
    let is_limit = code == Some(6004)
        || msg.contains("超出频率限制")
        || msg.contains("限额")
        || msg.to_ascii_lowercase().contains("frequency limit");
    if !is_limit {
        return None;
    }
    let out_msg = if msg.is_empty() {
        "CodeBuddy frequency limit (6004)".to_string()
    } else {
        msg.to_string()
    };
    Some((429, out_msg, None))
}

// ─────────────────────────────────────────────────────────────────────────────
// iFlow HMAC-SHA256 Signing & Stream Options
// ─────────────────────────────────────────────────────────────────────────────

pub fn create_iflow_signature(
    user_agent: &str,
    session_id: &str,
    timestamp_ms: i64,
    api_key: &str,
) -> String {
    if api_key.is_empty() {
        return String::new();
    }
    let payload = format!("{user_agent}:{session_id}:{timestamp_ms}");
    let Ok(mut mac) = HmacSha256::new_from_slice(api_key.as_bytes()) else {
        return String::new();
    };
    mac.update(payload.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn apply_iflow_headers(headers: &mut IndexMap<String, String>, credentials: &Credentials) {
    let session_id = format!("session-{}", uuid::Uuid::new_v4());
    let ts = chrono::Utc::now().timestamp_millis();
    let ua = headers
        .get("User-Agent")
        .cloned()
        .unwrap_or_else(|| "iFlow-Cli".to_string());
    let key = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str())
        .unwrap_or("");
    let sig = create_iflow_signature(&ua, &session_id, ts, key);
    headers.insert("session-id".into(), session_id);
    headers.insert("x-iflow-timestamp".into(), ts.to_string());
    headers.insert("x-iflow-signature".into(), sig);
}

// ─────────────────────────────────────────────────────────────────────────────
// Mistral, Kimi, MiniMax Code, MiMo Free, OpenCode, Grok CLI, Kiro, CommandCode
// ─────────────────────────────────────────────────────────────────────────────

/// Inject `metadata.call_source = "vibe_code"` for Mistral Vibe-scoped keys (`mistral.js`).
pub fn apply_mistral_vibe_metadata(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let meta = obj
        .entry("metadata".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if let Some(m) = meta.as_object_mut() {
        let missing = m
            .get("call_source")
            .and_then(Value::as_str)
            .is_none_or(|s| s.is_empty());
        if missing {
            m.insert("call_source".into(), json!("vibe_code"));
        }
    }
}

/// True when a Kimi API key is a Moonshot Platform key (`sk-...`, non-OAuth coding token).
pub fn is_kimi_platform_api_key(credentials: &Credentials) -> bool {
    if credentials.auth_type.as_deref() != Some("apikey") {
        return false;
    }
    credentials
        .api_key_str()
        .is_some_and(|k| k.starts_with("sk-") && !k.starts_with("sk-kimi-"))
}

/// Detect MiniMax Code 402/403 quota/balance messages that should remap to HTTP 429 failover.
pub fn is_minimax_quota_error(status: u16, text: &str) -> bool {
    if status != 402 && status != 403 {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    [
        "insufficient",
        "balance",
        "credit",
        "quota",
        "exhaust",
        "limit",
        "余额",
        "积分",
        "额度",
        "不足",
        "用完",
        "上限",
    ]
    .iter()
    .any(|kw| lower.contains(kw) || text.contains(kw))
}

const MIMO_SYSTEM_MARKER: &str =
    "You are MiMoCode, an interactive CLI tool that helps users with software engineering tasks.";

static MIMO_JWT_CACHE: LazyLock<Mutex<Option<(String, i64)>>> = LazyLock::new(|| Mutex::new(None));

/// Inject MiMo Free anti-abuse system marker (`mimo-free.js`).
pub fn apply_mimo_free_marker(body: &mut Value) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let has = msgs.iter().any(|m| {
        m.get("role").and_then(Value::as_str) == Some("system")
            && m.get("content")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(MIMO_SYSTEM_MARKER))
    });
    if !has {
        msgs.insert(
            0,
            json!({ "role": "system", "content": MIMO_SYSTEM_MARKER }),
        );
    }
}

/// Bootstrap and cache a MiMo Free short-lived JWT (`https://api.xiaomimimo.com/api/free-ai/bootstrap`).
pub async fn bootstrap_mimo_free_jwt(clients: &HttpClients) -> Option<String> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(guard) = MIMO_JWT_CACHE.lock() {
        if let Some((jwt, exp_ms)) = guard.as_ref() {
            if exp_ms - now_ms > 300_000 {
                return Some(jwt.clone());
            }
        }
    }
    let url = "https://api.xiaomimimo.com/api/free-ai/bootstrap";
    let client = clients.client_for(url, None).ok()?;
    let seed = format!(
        "{}|{}|{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::var("USERNAME")
            .or_else(|_| std::env::var("USER"))
            .unwrap_or_else(|_| "ninerouter".to_string())
    );
    let fingerprint = hex::encode(Sha256::digest(seed.as_bytes()));
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(url)
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            )
            .json(&json!({ "client": fingerprint }))
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    let jwt = data.get("jwt").and_then(Value::as_str)?.to_string();
    let exp_ms = chrono::Utc::now().timestamp_millis() + 3_000_000;
    if let Ok(mut guard) = MIMO_JWT_CACHE.lock() {
        *guard = Some((jwt.clone(), exp_ms));
    }
    Some(jwt)
}

/// Generate a valid OpenCode v2 `ses_<12-hex><14-base62>` session id (`opencode.js`).
pub fn generate_opencode_session_id() -> String {
    const BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv = !(now_ms.wrapping_mul(0x1000).wrapping_add(1)) & ((1u64 << 48) - 1);
    let mut rnd = [0u8; 14];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
    let tail: String = rnd
        .iter()
        .map(|&b| BASE62[(b as usize) % BASE62.len()] as char)
        .collect();
    format!("ses_{inv:012x}{tail}")
}

/// Apply OpenCode v2 headers & fingerprint tools (`opencode.js`).
pub fn apply_opencode_request(
    provider: &str,
    headers: &mut IndexMap<String, String>,
    body: &mut Value,
) {
    headers.insert("User-Agent".into(), "opencode/latest/2.0.26/cli".into());
    headers.insert("x-opencode-client".into(), "cli".into());
    headers
        .entry("x-opencode-session".into())
        .or_insert_with(generate_opencode_session_id);
    if provider == "opencode" {
        let _ = apply_opencode_fingerprint_tools(body);
    }
}

/// Apply Codex / Grok CLI Responses tool sanitization & headers (`codex.js`, `grok-cli.js`).
pub fn apply_codex_and_grok_cli(
    provider: &str,
    headers: &mut IndexMap<String, String>,
    body: &mut Value,
    credentials: &Credentials,
) {
    normalize_codex_tools(body);
    if provider == "codex" {
        if let Some(acct_id) = credentials
            .psd_str("accountId")
            .or_else(|| credentials.psd_str("workspaceId"))
            .filter(|s| !s.is_empty())
        {
            headers.insert("ChatGPT-Account-ID".into(), acct_id.to_string());
        }
        if let Some(sid) = credentials
            .raw_headers
            .get("x-session-id")
            .or_else(|| credentials.raw_headers.get("session_id"))
        {
            headers.insert("session_id".into(), sid.clone());
        }
    } else if provider == "grok-cli" {
        let turn_count = body
            .get("input")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|i| i.get("role").and_then(Value::as_str) == Some("user"))
                    .count()
                    .max(1)
            })
            .unwrap_or(1);
        headers.insert("x-grok-turn-idx".into(), turn_count.to_string());
        headers
            .entry("User-Agent".into())
            .or_insert_with(|| "grok-cli/1.0.0".into());
    }
}

/// Apply Kiro AWS CodeWhisperer identity headers (`kiro.js`).
pub fn apply_kiro_headers(
    headers: &mut IndexMap<String, String>,
    url: &str,
    credentials: &Credentials,
) {
    if let Some(tok) = credentials
        .access_token_str()
        .or_else(|| credentials.api_key_str())
    {
        headers.insert("Authorization".into(), format!("Bearer {tok}"));
    }
    headers.insert("Amz-Sdk-Request".into(), "attempt=1; max=3".into());
    headers.insert(
        "Amz-Sdk-Invocation-Id".into(),
        uuid::Uuid::new_v4().to_string(),
    );
    headers.insert(
        "x-amz-user-agent".into(),
        "aws-sdk-js/1.0.0 KiroIDE-0.8.0-9router".into(),
    );
    if url.contains("://codewhisperer.") {
        headers.insert(
            "X-Amz-Target".into(),
            "AmazonCodeWhispererStreamingService.GenerateAssistantResponse".into(),
        );
    }
}

/// Apply CommandCode CLI headers (`commandcode.js`).
pub fn apply_commandcode_headers(
    headers: &mut IndexMap<String, String>,
    body: &Value,
    credentials: &Credentials,
) {
    if let Some(tok) = credentials
        .api_key_str()
        .or_else(|| credentials.access_token_str())
    {
        headers.insert("Authorization".into(), format!("Bearer {tok}"));
    }
    if let Some(tid) = body.get("threadId").and_then(Value::as_str) {
        headers.insert("x-session-id".into(), tid.to_string());
    }
    headers
        .entry("User-Agent".into())
        .or_insert_with(|| "command-code-cli/1.0.0".into());
}

// ─────────────────────────────────────────────────────────────────────────────
// Binary Wire Framing Helpers (ConnectRPC for Cursor, gRPC-web for Windsurf,
// DeepSeekHashV1 PoW solver, Google AI Plan Interactions body transform)
// ─────────────────────────────────────────────────────────────────────────────

/// Wrap a protobuf payload in a 5-byte ConnectRPC envelope (optional gzip compression).
pub fn wrap_connect_rpc_frame(payload: &[u8], gzip: bool) -> Vec<u8> {
    let (flags, body) = if gzip {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        if enc.write_all(payload).is_ok() {
            if let Ok(compressed) = enc.finish() {
                (0x01u8, compressed)
            } else {
                (0x00u8, payload.to_vec())
            }
        } else {
            (0x00u8, payload.to_vec())
        }
    } else {
        (0x00u8, payload.to_vec())
    };
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(flags);
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// Parse one 5-byte ConnectRPC / gRPC-web frame, auto-decompressing gzip when flag bit 0 is set.
/// Returns `(flags, payload_bytes, consumed_len)`.
pub fn parse_connect_rpc_frame(buf: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    if buf.len() < 5 {
        return None;
    }
    let flags = buf[0];
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + len {
        return None;
    }
    let raw = &buf[5..5 + len];
    let payload = if (flags & 0x01) != 0 {
        let mut dec = GzDecoder::new(raw);
        let mut out = Vec::new();
        if dec.read_to_end(&mut out).is_ok() {
            out
        } else {
            raw.to_vec()
        }
    } else {
        raw.to_vec()
    };
    Some((flags, payload, 5 + len))
}

/// Generate Cursor `x-cursor-checksum` header from machine id (`cursorChecksum.js`).
pub fn build_cursor_checksum(machine_id: &str) -> String {
    let ts_min = (chrono::Utc::now().timestamp_millis() / 1_000_000) as u64;
    let bytes = [
        ((ts_min >> 40) & 0xff) as u8 ^ 0xa5,
        ((ts_min >> 32) & 0xff) as u8 ^ 0xa5,
        ((ts_min >> 24) & 0xff) as u8 ^ 0xa5,
        ((ts_min >> 16) & 0xff) as u8 ^ 0xa5,
        ((ts_min >> 8) & 0xff) as u8 ^ 0xa5,
        (ts_min & 0xff) as u8 ^ 0xa5,
    ];
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let hash = hex::encode(Sha256::digest(machine_id.as_bytes()));
    format!("{b64}{hash}")
}

/// Convert Gemini `generateContent` body into Google AI Plan Interactions API body (`google-ai-plan.js`).
pub fn transform_google_ai_plan_body(model: &str, body: &Value, stream: bool) -> Value {
    let mut input = Vec::new();
    if let Some(contents) = body.get("contents").and_then(Value::as_array) {
        for c in contents {
            let role = c.get("role").and_then(Value::as_str).unwrap_or("user");
            let parts = c.get("parts").and_then(Value::as_array);
            let texts: Vec<Value> = parts
                .into_iter()
                .flatten()
                .filter_map(|p| {
                    p.get("text")
                        .and_then(Value::as_str)
                        .map(|t| json!({ "type": "text", "text": t }))
                })
                .collect();
            if !texts.is_empty() {
                input.push(json!({
                    "type": if role == "model" { "model_output" } else { "user_input" },
                    "content": texts,
                }));
            }
        }
    }
    let mut out = Map::new();
    out.insert("model".into(), json!(model));
    out.insert("input".into(), Value::Array(input));
    out.insert("store".into(), Value::Bool(false));
    out.insert("stream".into(), Value::Bool(stream));
    if let Some(sys) = body
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)
    {
        let text = sys
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            out.insert("system_instruction".into(), json!(text));
        }
    }
    Value::Object(out)
}

/// Solve a DeepSeekHashV1-style SHA-256 prefix PoW challenge (bounded work cap).
pub fn solve_sha256_pow(
    challenge: &str,
    salt: &str,
    leading_zero_bits: u32,
    max_iters: u64,
) -> Option<u64> {
    let prefix = format!("{salt}_{challenge}_");
    for nonce in 0..max_iters {
        let digest = Sha256::digest(format!("{prefix}{nonce}").as_bytes());
        let mut bits = 0u32;
        for &b in &digest {
            if b == 0 {
                bits += 8;
            } else {
                bits += b.leading_zeros();
                break;
            }
        }
        if bits >= leading_zero_bits {
            return Some(nonce);
        }
    }
    None
}

// ─────────────────────────────────────────────────────────────────────────────
// Provider-Specific OAuth Refresh Handlers (matching `tokenRefresh/providers.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub async fn refresh_provider_specific(
    provider: &str,
    clients: &HttpClients,
    credentials: &Credentials,
) -> Option<RefreshedCredentials> {
    match provider {
        "vertex" | "vertex-partner" => {
            if let Some(sa) = parse_vertex_sa_json(credentials.api_key_str()) {
                return mint_vertex_sa_token(clients, &sa).await;
            }
            if let Some(adc) = parse_vertex_adc_json(credentials.api_key_str()) {
                return refresh_google_oauth_token(
                    clients,
                    &adc.refresh_token,
                    &adc.client_id,
                    &adc.client_secret,
                )
                .await;
            }
            None
        }
        "codex" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let cid = crate::registry::transport("codex")
                .and_then(|t| t.client_id.clone())
                .unwrap_or_else(|| "app_EMoamEEZ73f0CkXaXp7hrann".to_string());
            with_dedup_refresh("codex", &rt, || async {
                let url = "https://auth.openai.com/oauth/token";
                let client = clients.client_for(url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(20),
                    client
                        .post(url)
                        .json(&json!({
                            "client_id": cid,
                            "grant_type": "refresh_token",
                            "refresh_token": rt,
                        }))
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                if !resp.status().is_success() {
                    let status = resp.status().as_u16();
                    let err_txt = resp.text().await.unwrap_or_default();
                    if is_unrecoverable_refresh_error(status, &err_txt) {
                        return Some(RefreshedCredentials::unrecoverable());
                    }
                    return None;
                }
                let data: Value = resp.json().await.ok()?;
                let at = data
                    .get("access_token")
                    .and_then(Value::as_str)?
                    .to_string();
                Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt.clone()))),
                    id_token: data
                        .get("id_token")
                        .and_then(Value::as_str)
                        .map(Secret::new),
                    expires_in: data.get("expires_in").and_then(Value::as_i64),
                    ..Default::default()
                })
            })
            .await
        }
        "chatgpt" => {
            let client_id = credentials.psd_str("clientId")?;
            if !client_id.starts_with("oaiapp_") {
                return Some(RefreshedCredentials::unrecoverable());
            }
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let url = "https://auth.openai.com/oauth/token";
            let client = clients.client_for(url, Some(credentials)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .form(&[
                        ("grant_type", "refresh_token"),
                        ("client_id", client_id),
                        ("refresh_token", rt.as_str()),
                        ("resource", "https://api.openai.com/v1"),
                    ])
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            if !resp.status().is_success() {
                let status = resp.status().as_u16();
                let err_txt = resp.text().await.unwrap_or_default();
                if is_unrecoverable_refresh_error(status, &err_txt) {
                    return Some(RefreshedCredentials::unrecoverable());
                }
                return None;
            }
            let data: Value = resp.json().await.ok()?;
            let at = data
                .get("access_token")
                .and_then(Value::as_str)?
                .to_string();
            let mut psd_updates = Map::new();
            if let Some(er) = data.get("earliest_refresh_at") {
                psd_updates.insert("earliestRefreshAt".into(), er.clone());
            }
            Some(RefreshedCredentials {
                access_token: Some(Secret::new(at)),
                refresh_token: data
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .map(Secret::new)
                    .or_else(|| Some(Secret::new(rt))),
                id_token: data
                    .get("id_token")
                    .and_then(Value::as_str)
                    .map(Secret::new),
                expires_in: data.get("expires_in").and_then(Value::as_i64),
                psd_updates,
                ..Default::default()
            })
        }
        "codebuddy-cn" | "codebuddy-intl" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let domain = if provider == "codebuddy-intl" {
                "www.codebuddy.ai"
            } else {
                "copilot.tencent.com"
            };
            let url = format!("https://{domain}/v2/plugin/auth/token/refresh");
            with_dedup_refresh(provider, &rt, || async {
                let client = clients.client_for(&url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(20),
                    client
                        .post(&url)
                        .header("X-Requested-With", "XMLHttpRequest")
                        .header("X-Domain", domain)
                        .header("X-Refresh-Token", rt.as_str())
                        .header("X-Auth-Refresh-Source", "plugin")
                        .header("X-Product", "SaaS")
                        .json(&json!({}))
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let v: Value = resp.json().await.ok()?;
                if v.get("code").and_then(Value::as_i64) != Some(0) {
                    return None;
                }
                let d = v.get("data")?;
                let at = d.get("accessToken").and_then(Value::as_str)?.to_string();
                Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: d
                        .get("refreshToken")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt.clone()))),
                    expires_in: d.get("expiresIn").and_then(Value::as_i64),
                    ..Default::default()
                })
            })
            .await
        }
        "trae" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let url = "https://api-sg-central.trae.ai/cloudide/api/v3/common/ExchangeToken";
            let client = clients.client_for(url, Some(credentials)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(url)
                    .header("User-Agent", "Trae/1.0.0 antigravity-cockpit-tools")
                    .json(&json!({
                        "ClientID": "ono9krqynydwx5",
                        "RefreshToken": rt,
                        "ClientSecret": "-",
                        "UserID": ""
                    }))
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let payload: Value = resp.json().await.ok()?;
            let res = payload
                .get("Result")
                .or_else(|| payload.get("result"))
                .unwrap_or(&payload);
            let at = res
                .get("AccessToken")
                .or_else(|| res.get("accessToken"))
                .and_then(Value::as_str)?
                .to_string();
            let new_rt = res
                .get("RefreshToken")
                .or_else(|| res.get("refreshToken"))
                .and_then(Value::as_str)
                .map(Secret::new)
                .or_else(|| Some(Secret::new(rt)));
            Some(RefreshedCredentials {
                access_token: Some(Secret::new(at)),
                refresh_token: new_rt,
                expires_in: Some(3600),
                ..Default::default()
            })
        }
        "minimax-code" | "minimax-code-global" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let url = if provider == "minimax-code-global" {
                "https://account.minimax.io/oauth2/token"
            } else {
                "https://account.minimax.cn/oauth2/token"
            };
            with_dedup_refresh(provider, &rt, || async {
                let client = clients.client_for(url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(25),
                    client
                        .post(url)
                        .form(&[
                            ("grant_type", "refresh_token"),
                            ("refresh_token", rt.as_str()),
                            ("client_id", "mcode-public"),
                            ("scope", "agent.default"),
                            ("audience", "agent-backend"),
                        ])
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                let status = resp.status().as_u16();
                let data: Value = resp.json().await.unwrap_or(Value::Null);
                if status == 400
                    && data.get("error").and_then(Value::as_str) == Some("invalid_grant")
                {
                    return Some(RefreshedCredentials::unrecoverable());
                }
                if !(200..300).contains(&status) {
                    return None;
                }
                let at = data
                    .get("access_token")
                    .and_then(Value::as_str)?
                    .to_string();
                Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt.clone()))),
                    expires_in: data.get("expires_in").and_then(Value::as_i64),
                    ..Default::default()
                })
            })
            .await
        }
        "opencode-go" | "opencode-zen" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let oauth = crate::registry::oauth_config("opencode-go")?;
            let token_url = oauth.get("tokenUrl").and_then(Value::as_str)?.to_string();
            let client_id = oauth
                .get("clientId")
                .and_then(Value::as_str)
                .unwrap_or("opencode");
            with_dedup_refresh("opencode-console", &rt, || async {
                let client = clients.client_for(&token_url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(25),
                    client
                        .post(&token_url)
                        .header("User-Agent", "opencode/latest/2.0.26/cli")
                        .json(&json!({
                            "grant_type": "refresh_token",
                            "refresh_token": rt,
                            "client_id": client_id,
                        }))
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                let status = resp.status().as_u16();
                let data: Value = resp.json().await.unwrap_or(Value::Null);
                if status == 400
                    && data.get("error").and_then(Value::as_str) == Some("invalid_grant")
                {
                    return Some(RefreshedCredentials::unrecoverable());
                }
                if !(200..300).contains(&status) {
                    return None;
                }
                let at = data
                    .get("access_token")
                    .and_then(Value::as_str)?
                    .to_string();
                let mut psd_updates = Map::new();
                if let Some(org) = data.get("org_id").and_then(Value::as_str) {
                    psd_updates.insert("orgId".into(), json!(org));
                }
                Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt.clone()))),
                    expires_in: data.get("expires_in").and_then(Value::as_i64),
                    psd_updates,
                    ..Default::default()
                })
            })
            .await
        }
        "nous" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            with_dedup_refresh("nous", &rt, || async {
                let token_url = "https://portal.nousresearch.com/api/oauth/token";
                let client = clients.client_for(token_url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(25),
                    client
                        .post(token_url)
                        .header("x-nous-refresh-token", rt.as_str())
                        .form(&[
                            ("grant_type", "refresh_token"),
                            ("refresh_token", rt.as_str()),
                            ("client_id", "hermes-cli"),
                        ])
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let tok: Value = resp.json().await.ok()?;
                let at = tok.get("access_token").and_then(Value::as_str)?.to_string();
                let mut api_key = Secret::new(at.clone());
                let mut psd_updates = Map::new();
                if let Ok(Ok(ak_resp)) = tokio::time::timeout(
                    Duration::from_secs(15),
                    client
                        .post("https://portal.nousresearch.com/api/oauth/agent-key")
                        .header("Authorization", format!("Bearer {at}"))
                        .json(&json!({ "min_ttl_seconds": 7200 }))
                        .send(),
                )
                .await
                {
                    if ak_resp.status().is_success() {
                        if let Ok(ak_json) = ak_resp.json::<Value>().await {
                            if let Some(k) = ak_json.get("api_key").and_then(Value::as_str) {
                                api_key = Secret::new(k);
                            }
                            if let Some(kid) = ak_json.get("key_id") {
                                psd_updates.insert("agentKeyId".into(), kid.clone());
                            }
                            if let Some(exp) = ak_json.get("expires_at") {
                                psd_updates.insert("agentKeyExpiresAt".into(), exp.clone());
                            }
                        }
                    }
                }
                Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: tok
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt.clone()))),
                    api_key: Some(api_key),
                    expires_in: tok.get("expires_in").and_then(Value::as_i64),
                    psd_updates,
                    ..Default::default()
                })
            })
            .await
        }
        "kiro" => {
            let rt = credentials.refresh_token.as_ref()?.expose().to_string();
            let auth_method = credentials.psd_str("authMethod").unwrap_or("");
            if auth_method == "external_idp" {
                let endpoint = credentials.psd_str("tokenEndpoint")?;
                let client_id = credentials.psd_str("clientId")?;
                let client = clients.client_for(endpoint, Some(credentials)).ok()?;
                let mut form = vec![
                    ("grant_type", "refresh_token"),
                    ("refresh_token", rt.as_str()),
                    ("client_id", client_id),
                ];
                if let Some(cs) = credentials
                    .psd_str("clientSecret")
                    .filter(|s| !s.is_empty())
                {
                    form.push(("client_secret", cs));
                }
                let resp = tokio::time::timeout(
                    Duration::from_secs(20),
                    client.post(endpoint).form(&form).send(),
                )
                .await
                .ok()?
                .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let data: Value = resp.json().await.ok()?;
                let at = data
                    .get("access_token")
                    .and_then(Value::as_str)?
                    .to_string();
                return Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refresh_token")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt))),
                    expires_in: data.get("expires_in").and_then(Value::as_i64),
                    ..Default::default()
                });
            }
            if let (Some(cid), Some(csec)) = (
                credentials.psd_str("clientId").filter(|s| !s.is_empty()),
                credentials
                    .psd_str("clientSecret")
                    .filter(|s| !s.is_empty()),
            ) {
                let region = credentials
                    .psd_str("region")
                    .filter(|_| auth_method == "idc")
                    .unwrap_or("us-east-1");
                let endpoint = format!("https://oidc.{region}.amazonaws.com/token");
                let client = clients.client_for(&endpoint, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(20),
                    client
                        .post(&endpoint)
                        .json(&json!({
                            "clientId": cid,
                            "clientSecret": csec,
                            "refreshToken": rt,
                            "grantType": "refresh_token",
                        }))
                        .send(),
                )
                .await
                .ok()?
                .ok()?;
                if !resp.status().is_success() {
                    return None;
                }
                let data: Value = resp.json().await.ok()?;
                let at = data.get("accessToken").and_then(Value::as_str)?.to_string();
                return Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refreshToken")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt))),
                    expires_in: data.get("expiresIn").and_then(Value::as_i64),
                    ..Default::default()
                });
            }
            None // fall back to social refresh in default.rs
        }
        _ => None,
    }
}

/// Build an error result helper for specialized executors.
pub fn specialized_config_err(msg: impl Into<String>) -> ExecutorError {
    ExecutorError::Config(msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iflow_hmac_signature_is_deterministic_hex() {
        let sig = create_iflow_signature("iFlow-Cli", "session-1", 1_700_000_000_000, "secret-key");
        assert_eq!(sig.len(), 64);
        assert_eq!(
            sig,
            create_iflow_signature("iFlow-Cli", "session-1", 1_700_000_000_000, "secret-key")
        );
    }

    #[test]
    fn codebuddy_neutralizes_agent_system_prompt_and_parses_6004() {
        let mut body = json!({
            "model": "deepseek",
            "stream": false,
            "reasoning_effort": "high",
            "messages": [
                { "role": "system", "content": "You are Claude Code, Anthropic's official CLI." },
                { "role": "user", "content": "hi" }
            ]
        });
        transform_codebuddy_request(&mut body);
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["reasoning_summary"], json!("auto"));
        assert_eq!(
            body["messages"][0]["content"],
            json!(CODEBUDDY_NEUTRAL_PROMPT)
        );

        let err = parse_codebuddy_error(r#"{"code":6004,"msg":"超出频率限制"}"#).unwrap();
        assert_eq!(err.0, 429);
    }

    #[test]
    fn connect_rpc_gzip_roundtrip_and_pow_solver() {
        let payload = b"hello cursor connectrpc";
        let framed = wrap_connect_rpc_frame(payload, true);
        let (flags, decoded, used) = parse_connect_rpc_frame(&framed).unwrap();
        assert_eq!(flags, 0x01);
        assert_eq!(decoded, payload);
        assert_eq!(used, framed.len());

        let nonce = solve_sha256_pow("abc", "salt", 8, 100_000).unwrap();
        assert!(nonce < 100_000);
    }
}

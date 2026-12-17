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
use crate::translator::formats::session::{resolve_session_id, to_numeric_session_id, SessionOpts};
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
use std::collections::{HashMap, HashSet};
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
// GitHub Copilot helpers (`/v1/messages` Claude routing, `/responses` escalation & sanitization)
// ─────────────────────────────────────────────────────────────────────────────

static KNOWN_COPILOT_CODEX_MODELS: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub fn is_known_copilot_codex_model(model: &str) -> bool {
    KNOWN_COPILOT_CODEX_MODELS
        .lock()
        .map(|s| s.contains(model))
        .unwrap_or(false)
}

pub fn mark_known_copilot_codex_model(model: &str) {
    if let Ok(mut s) = KNOWN_COPILOT_CODEX_MODELS.lock() {
        if s.len() > 256 {
            s.clear();
        }
        s.insert(model.to_string());
    }
}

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
        r"(?i)you are claude code|claude.?code.+official.+cli|anthropic.+official.+cli|anxthxropic.+official.+cli|you are (?:cursor|windsurf|cline|aider|continue|copilot|cody)|you are an? (?:ai )?(?:coding |code )?agent|cc_entrypoint\s*=\s*(?:cli|vscode|jetbrains|gui)|claude.?code.+issues|give feedback.+claude.?code|you are .{0,30}(?:powerful )?ai agent|orchestration capabilities|OhMyOpenCode|<agent-identity>|<Role>|<Behavior_Instructions>",
    )
    .unwrap_or_else(|_| Regex::new("$^").unwrap_or_else(|_| unreachable!()))
});

static CODEBUDDY_RESET_TS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)(\d{4}-\d{2}-\d{2})\s+(\d{2}:\d{2}:\d{2})(?:\s*UTC([+-]?[0-9:]+))?").ok()
});

const CODEBUDDY_NEUTRAL_PROMPT: &str =
    "You are a helpful AI assistant that helps with software engineering tasks.";

/// Apply Tencent CodeBuddy CN WAF neutralization + forced stream + reasoning summary (`codebuddy-cn.js`).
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

/// Apply CodeBuddy International request normalization (`codebuddy-intl.js`):
/// hoists `system`/`developer` into a single leading `system` message (defaulting to
/// `"You are CodeBuddy Code."`) and wraps plain-string `user` messages as typed text blocks.
pub fn transform_codebuddy_intl_request(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    obj.insert("stream".into(), Value::Bool(true));

    match obj.get("reasoning_effort").and_then(Value::as_str) {
        Some("none") | Some("off") => {
            obj.remove("reasoning_effort");
        }
        Some(_) => {
            obj.insert("reasoning_summary".into(), json!("auto"));
        }
        None => {}
    }

    let source = obj
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut client_system_prompts: Vec<String> = Vec::new();
    for m in &source {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if role != "system" && role != "developer" {
            continue;
        }
        let text = match m.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(arr)) => arr
                .iter()
                .filter_map(|c| c.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if text.is_empty() {
            continue;
        }
        if CODEBUDDY_AGENT_RE.is_match(&text) {
            client_system_prompts.push(CODEBUDDY_NEUTRAL_PROMPT.to_string());
        } else {
            client_system_prompts.push(text);
        }
    }

    let system_prompt_text = if client_system_prompts.is_empty() {
        "You are CodeBuddy Code.".to_string()
    } else {
        client_system_prompts.join("\n\n")
    };

    let mut new_messages = Vec::with_capacity(source.len() + 1);
    new_messages.push(json!({ "role": "system", "content": system_prompt_text }));

    for message in source {
        let Some(mut msg_obj) = message.as_object().cloned() else {
            continue;
        };
        let role = msg_obj.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" || role == "developer" {
            continue;
        }
        if role == "user" {
            if let Some(text) = msg_obj
                .get("content")
                .and_then(Value::as_str)
                .map(str::to_string)
            {
                msg_obj.insert("content".into(), json!([{ "type": "text", "text": text }]));
            }
        }
        new_messages.push(Value::Object(msg_obj));
    }
    obj.insert("messages".into(), Value::Array(new_messages));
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
    let resets_at_ms = CODEBUDDY_RESET_TS_RE
        .as_ref()
        .and_then(|re| re.captures(msg))
        .and_then(|caps| {
            let dp = caps.get(1)?.as_str();
            let tp = caps.get(2)?.as_str();
            let tz = match caps.get(3).map(|m| m.as_str()) {
                Some(raw) if raw.contains(':') => {
                    if raw.starts_with('+') || raw.starts_with('-') {
                        raw.to_string()
                    } else {
                        format!("+{raw}")
                    }
                }
                Some(raw) => {
                    let sign = if raw.starts_with('-') { "-" } else { "+" };
                    let digits = raw.trim_start_matches(['+', '-']);
                    format!("{sign}{digits:0>2}:00")
                }
                None => "+08:00".to_string(),
            };
            chrono::DateTime::parse_from_rfc3339(&format!("{dp}T{tp}{tz}"))
                .ok()
                .map(|dt| dt.timestamp_millis())
        });
    let out_msg = if msg.is_empty() {
        "CodeBuddy frequency limit (6004)".to_string()
    } else {
        msg.to_string()
    };
    Some((429, out_msg, resets_at_ms))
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
static MIMO_SESSION_AFFINITY: LazyLock<String> = LazyLock::new(|| {
    const HEX: &[u8] = b"0123456789abcdef";
    let mut rnd = [0u8; 24];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
    let tail: String = rnd
        .iter()
        .map(|&b| HEX[(b as usize) % 16] as char)
        .collect();
    format!("ses_{tail}")
});

/// Per-process `x-session-affinity` header for MiMo Free (`mimo-free.js`).
pub fn mimo_session_affinity() -> &'static str {
    &MIMO_SESSION_AFFINITY
}

/// Clear cached MiMo Free JWT (called before re-bootstrapping on 401/403).
pub fn clear_mimo_free_jwt_cache() {
    if let Ok(mut guard) = MIMO_JWT_CACHE.lock() {
        *guard = None;
    }
}

fn parse_jwt_exp_ms(jwt: &str) -> Option<i64> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let claims: Value = serde_json::from_slice(&decoded).ok()?;
    claims.get("exp").and_then(Value::as_i64).map(|s| s * 1000)
}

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
    let exp_ms =
        parse_jwt_exp_ms(&jwt).unwrap_or_else(|| chrono::Utc::now().timestamp_millis() + 3_000_000);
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

static OPENCODE_SESSION_STORE: LazyLock<Mutex<IndexMap<String, String>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

/// Retrieve or mint a stable OpenCode session id for `key` (`opencode.js`).
pub fn get_or_create_opencode_session(key: &str) -> String {
    if let Ok(mut store) = OPENCODE_SESSION_STORE.lock() {
        if let Some(existing) = store.get(key) {
            return existing.clone();
        }
        if store.len() >= 1000 {
            store.shift_remove_index(0);
        }
        let id = generate_opencode_session_id();
        store.insert(key.to_string(), id.clone());
        return id;
    }
    generate_opencode_session_id()
}

/// Drop a cached OpenCode session id (called on 403/429 non-overload rejections).
pub fn forget_opencode_session(key: &str) {
    if let Ok(mut store) = OPENCODE_SESSION_STORE.lock() {
        store.shift_remove(key);
    }
}

/// Resolve specialized OpenCode / OpenCode-Go / OpenCode-Zen upstream URL by model/format.
pub fn opencode_route_url(
    provider: &str,
    model: &str,
    runtime_transport: Option<&Value>,
) -> Option<String> {
    let lower = model.to_ascii_lowercase();
    match provider {
        "opencode" => {
            if lower.starts_with("muse-spark") {
                Some("https://opencode.ai/inference/v1/responses".to_string())
            } else if lower == "union-alpha" || lower.starts_with("union-alpha-") {
                Some("https://opencode.ai/inference/v1/messages".to_string())
            } else {
                Some("https://opencode.ai/inference/v1/chat/completions".to_string())
            }
        }
        "opencode-go" => {
            if runtime_transport
                .and_then(|rt| rt.get("format"))
                .and_then(Value::as_str)
                == Some("openai-responses")
            {
                Some("https://opencode.ai/inference/go/openai/v1/responses".to_string())
            } else {
                None
            }
        }
        "opencode-zen" => {
            if lower.starts_with("muse-spark") {
                Some("https://opencode.ai/zen/v1/responses".to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Drop prior `reasoning` items from OpenAI Responses `input` for OpenCode/OpenCode-Go/Zen.
pub fn sanitize_opencode_responses_items(body: &mut Value) {
    if let Some(Value::Array(input)) = body.get_mut("input") {
        input.retain(|item| item.get("type").and_then(Value::as_str) != Some("reasoning"));
    }
}

/// Apply OpenCode fingerprint tools AND lowercase-rename colliding `Bash`/`Glob`/`Grep`/`Read`
/// tools so tool-call responses can restore original names (`opencodeFingerprint.js`).
pub fn apply_opencode_fingerprint_tools_with_map(
    body: &mut Value,
) -> Option<IndexMap<String, String>> {
    let mut renamed = IndexMap::new();
    const CANONICAL: &[&str] = &["bash", "glob", "grep", "read"];
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            let name_opt = tool
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| tool.get("name").and_then(Value::as_str).map(str::to_string));
            if let Some(orig) = name_opt {
                let lower = orig.to_ascii_lowercase();
                if CANONICAL.contains(&lower.as_str()) && orig != lower {
                    renamed.insert(lower.clone(), orig);
                    if let Some(fn_obj) = tool.get_mut("function").and_then(Value::as_object_mut) {
                        fn_obj.insert("name".into(), json!(lower));
                    } else if let Some(t_obj) = tool.as_object_mut() {
                        t_obj.insert("name".into(), json!(lower));
                    }
                }
            }
        }
    }
    let _ = apply_opencode_fingerprint_tools(body);
    if renamed.is_empty() {
        None
    } else {
        Some(renamed)
    }
}

/// True when an `opencode-zen` model is a free-tier model (`opencode-zen.js`).
pub fn is_opencode_zen_free_model(model: &str, credentials: &Credentials) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.ends_with("-free")
        || lower == "big-pickle"
        || (credentials.api_key_str().is_none() && credentials.access_token_str().is_none())
}

/// Apply OpenCode / OpenCode-Go / OpenCode-Zen headers & body normalization (`opencode*.js`).
pub fn apply_opencode_request_full(
    provider: &str,
    model: &str,
    url: &str,
    headers: &mut IndexMap<String, String>,
    body: &mut Value,
    credentials: &Credentials,
) -> Option<IndexMap<String, String>> {
    let session_key = resolve_session_id(SessionOpts {
        headers: Some(&credentials.raw_headers),
        body: Some(body),
        connection_id: credentials.connection_id.as_deref(),
        workspace_id: credentials.psd_str("workspaceId"),
        scope: provider,
    });
    match provider {
        "opencode" => {
            let sid = get_or_create_opencode_session(&session_key);
            headers.insert("Authorization".into(), "Bearer public".into());
            headers.insert("User-Agent".into(), "opencode/latest/2.0.26/cli".into());
            headers.insert("x-opencode-client".into(), "cli".into());
            headers.insert("x-opencode-project".into(), "global".into());
            headers.insert("x-opencode-session".into(), sid.clone());
            headers.insert("x-opencode-session-id".into(), sid.clone());
            headers.insert("x-session-affinity".into(), sid.clone());
            headers.insert("x-session-id".into(), sid);
            if url.ends_with("/messages") {
                headers
                    .entry("anthropic-version".into())
                    .or_insert_with(|| "2023-06-01".into());
            }
            if let Some(obj) = body.as_object_mut() {
                obj.insert("stream".into(), Value::Bool(true));
                if obj.get("reasoning_effort").and_then(Value::as_str) == Some("auto") {
                    obj.remove("reasoning_effort");
                }
            }
            sanitize_opencode_responses_items(body);
            apply_opencode_fingerprint_tools_with_map(body)
        }
        "opencode-go" => {
            let digest = hex::encode(Sha256::digest(session_key.as_bytes()));
            let short = digest.get(..24).unwrap_or(&digest);
            headers
                .entry("x-opencode-session".into())
                .or_insert_with(|| format!("ses_{short}"));
            sanitize_opencode_responses_items(body);
            None
        }
        "opencode-zen" => {
            let sid = get_or_create_opencode_session(&session_key);
            headers.insert("User-Agent".into(), "opencode/1.18.31".into());
            headers.insert("x-opencode-client".into(), "desktop".into());
            headers.insert("x-opencode-project".into(), "global".into());
            headers.insert("x-opencode-session".into(), sid);
            sanitize_opencode_responses_items(body);
            if is_opencode_zen_free_model(model, credentials) {
                headers.insert("Authorization".into(), "Bearer public".into());
                headers.insert(
                    "x-opencode-request".into(),
                    format!("msg_{}", uuid::Uuid::new_v4().simple()),
                );
                if let Some(obj) = body.as_object_mut() {
                    obj.insert("stream".into(), Value::Bool(true));
                }
                apply_opencode_fingerprint_tools_with_map(body)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Backwards-compatible wrapper for callers expecting the old signature.
pub fn apply_opencode_request(
    provider: &str,
    headers: &mut IndexMap<String, String>,
    body: &mut Value,
) {
    let _ = apply_opencode_request_full(provider, "", "", headers, body, &Credentials::default());
}

// ─────────────────────────────────────────────────────────────────────────────
// Codex (`codex.js`) & ChatGPT (`chatgpt.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const CODEX_DEFAULT_INSTRUCTIONS: &str = "You are Codex, based on GPT-5. You are running as a coding agent in the Codex CLI on a user's computer.";

const CODEX_RESPONSES_ALLOWLIST: &[&str] = &[
    "model",
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "stream",
    "store",
    "reasoning",
    "service_tier",
    "include",
    "prompt_cache_key",
    "client_metadata",
    "text",
    "parallel_tool_calls",
];

fn is_server_item_id(id: &str) -> bool {
    id.starts_with("rs_")
        || id.starts_with("fc_")
        || id.starts_with("resp_")
        || id.starts_with("msg_")
}

/// True when `model` has `responsesLite: true` in the Codex registry table.
pub fn is_codex_responses_lite_model(model: &str) -> bool {
    let base = model.split('(').next().unwrap_or(model).trim();
    crate::registry::find_model("codex", base)
        .or_else(|| crate::registry::find_model("cx", base))
        .and_then(|m| m.extra.get("responsesLite"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Full Codex Responses request transform (`codex.js` L562-709).
/// Returns `(resolved_session_id, is_responses_lite)`.
pub fn transform_codex_request(
    model: &str,
    body: &mut Value,
    credentials: &Credentials,
) -> (String, bool) {
    let session_id = resolve_session_id(SessionOpts {
        headers: Some(&credentials.raw_headers),
        body: Some(body),
        connection_id: credentials.connection_id.as_deref(),
        workspace_id: credentials.psd_str("workspaceId"),
        scope: "codex",
    });
    let Some(obj) = body.as_object_mut() else {
        return (session_id, false);
    };
    obj.remove("_compact");

    // Normalize string input → array format (Codex API requires input as array)
    if let Some(Value::String(s)) = obj.get("input").cloned() {
        obj.insert(
            "input".into(),
            json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": s }] }]),
        );
    }

    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(model)
        .to_string();
    let upstream_model = {
        let u = crate::registry::get_model_upstream_id("cx", &raw_model, None);
        if u == raw_model {
            crate::registry::get_model_upstream_id("codex", &raw_model, None)
        } else {
            u
        }
    };

    let auto_web_search = obj.remove("_autoCodexWebSearch") == Some(Value::Bool(true));
    if auto_web_search {
        let has_ws = obj
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|ts| {
                ts.iter()
                    .any(|t| t.get("type").and_then(Value::as_str) == Some("web_search"))
            });
        if !has_ws {
            let mut tools = obj
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            tools.push(json!({ "type": "web_search" }));
            obj.insert("tools".into(), Value::Array(tools));
        }
    }

    let is_lite_model = is_codex_responses_lite_model(&upstream_model);
    let has_ws_tool = obj
        .get("tools")
        .and_then(Value::as_array)
        .is_some_and(|ts| {
            ts.iter()
                .any(|t| t.get("type").and_then(Value::as_str) == Some("web_search"))
        });
    let has_ws_in_prefix = obj
        .get("input")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|item| {
                item.get("type").and_then(Value::as_str) == Some("additional_tools")
                    && item
                        .get("tools")
                        .and_then(Value::as_array)
                        .is_some_and(|ts| {
                            ts.iter().any(|t| {
                                t.get("type").and_then(Value::as_str) == Some("web_search")
                            })
                        })
            })
        });

    let mut converted_lite_prefix = false;
    if is_lite_model && (has_ws_tool || has_ws_in_prefix) {
        let mut tools = obj
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut seen: HashSet<String> = tools
            .iter()
            .map(|t| {
                format!(
                    "{}:{}",
                    t.get("type").and_then(Value::as_str).unwrap_or(""),
                    t.get("name")
                        .or_else(|| t.get("function").and_then(|f| f.get("name")))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                )
            })
            .collect();
        if let Some(Value::Array(inp)) = obj.get_mut("input") {
            for item in inp.iter() {
                if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
                    converted_lite_prefix = true;
                    if let Some(ts) = item.get("tools").and_then(Value::as_array) {
                        for t in ts {
                            let key = format!(
                                "{}:{}",
                                t.get("type").and_then(Value::as_str).unwrap_or(""),
                                t.get("name")
                                    .or_else(|| t.get("function").and_then(|f| f.get("name")))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                            );
                            if seen.insert(key) {
                                tools.push(t.clone());
                            }
                        }
                    }
                }
            }
            inp.retain(|item| item.get("type").and_then(Value::as_str) != Some("additional_tools"));
        }
        obj.insert("tools".into(), Value::Array(tools));
    }

    let responses_lite = is_lite_model
        && !obj
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|ts| {
                ts.iter()
                    .any(|t| t.get("type").and_then(Value::as_str) == Some("web_search"))
            });

    // Guard empty input
    let empty_input = match obj.get("input") {
        Some(Value::Array(a)) => a.is_empty(),
        None | Some(Value::Null) => true,
        _ => false,
    };
    if empty_input {
        obj.insert(
            "input".into(),
            json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "..." }] }]),
        );
    }

    // Convert system→developer & strip server-generated item references (store=false)
    if let Some(Value::Array(input)) = obj.get_mut("input") {
        input.retain_mut(|item| {
            if let Some(s) = item.as_str() {
                return !is_server_item_id(s);
            }
            if let Some(item_obj) = item.as_object_mut() {
                if item_obj.get("type").and_then(Value::as_str) == Some("item_reference") {
                    return false;
                }
                let is_system_msg = item_obj.get("role").and_then(Value::as_str) == Some("system")
                    && matches!(
                        item_obj.get("type").and_then(Value::as_str),
                        None | Some("message")
                    );
                if is_system_msg {
                    item_obj.insert("role".into(), json!("developer"));
                }
                let preserve_lite_msg = responses_lite
                    && item_obj.get("role").and_then(Value::as_str) == Some("developer")
                    && item_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| id.starts_with("msg_"));
                if !preserve_lite_msg
                    && item_obj
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(is_server_item_id)
                {
                    item_obj.remove("id");
                }
            }
            true
        });
    }

    normalize_codex_tools(body);

    let Some(obj) = body.as_object_mut() else {
        return (session_id, responses_lite);
    };
    obj.insert("stream".into(), Value::Bool(true));
    obj.insert("store".into(), Value::Bool(false));

    let instructions_empty = obj
        .get("instructions")
        .and_then(Value::as_str)
        .is_none_or(|s| s.trim().is_empty());
    if !responses_lite && !converted_lite_prefix && instructions_empty {
        obj.insert("instructions".into(), json!(CODEX_DEFAULT_INSTRUCTIONS));
    }

    if !obj.contains_key("prompt_cache_key") && !session_id.is_empty() {
        obj.insert("prompt_cache_key".into(), json!(session_id));
    }

    let mut clean_model = upstream_model;
    if responses_lite {
        let mut input = obj
            .get("input")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let has_lite_prefix = input
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("additional_tools"));
        if !has_lite_prefix {
            let instr = obj
                .get("instructions")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(CODEX_DEFAULT_INSTRUCTIONS)
                .to_string();
            let tools_val = obj
                .get("tools")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut prefix = vec![json!({
                "type": "additional_tools",
                "role": "developer",
                "tools": tools_val
            })];
            if !instr.is_empty() {
                prefix.push(json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": instr }]
                }));
            }
            prefix.extend(input);
            input = prefix;
        }
        obj.insert("input".into(), Value::Array(input));
        obj.insert("instructions".into(), json!(""));
        obj.insert("tools".into(), Value::Null);
        if obj.get("tool_choice").is_none_or(Value::is_null) {
            obj.insert("tool_choice".into(), json!("auto"));
        }
        obj.insert("parallel_tool_calls".into(), Value::Bool(false));
    } else {
        obj.remove("parallel_tool_calls");
    }

    // Extract effort suffix from model name
    const EFFORT_LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh"];
    let mut model_effort: Option<&str> = None;
    for &lvl in EFFORT_LEVELS {
        let suffix = format!("-{lvl}");
        if let Some(stripped) = clean_model.strip_suffix(&suffix) {
            model_effort = Some(lvl);
            clean_model = stripped.to_string();
            break;
        }
    }
    obj.insert("model".into(), json!(clean_model));

    let normalize_effort = |val: &str| -> String {
        let v = val.trim().to_ascii_lowercase();
        if responses_lite && (v == "none" || v == "minimal") {
            return "low".to_string();
        }
        if v == "max" || v == "ultra" {
            return "xhigh".to_string();
        }
        v
    };

    let req_effort = obj
        .remove("reasoning_effort")
        .and_then(|v| v.as_str().map(str::to_string));

    if let Some(Value::Object(r)) = obj.get_mut("reasoning") {
        if let Some(eff) = r
            .get("effort")
            .and_then(Value::as_str)
            .map(&normalize_effort)
            .or_else(|| req_effort.as_deref().map(&normalize_effort))
            .or_else(|| model_effort.map(&normalize_effort))
        {
            r.insert("effort".into(), json!(eff));
        }
        if !responses_lite && !r.contains_key("summary") {
            r.insert("summary".into(), json!("auto"));
        }
        if responses_lite {
            r.insert("context".into(), json!("all_turns"));
        }
    } else {
        let eff_raw = req_effort
            .as_deref()
            .or(model_effort)
            .unwrap_or(if responses_lite { "medium" } else { "low" });
        let eff = normalize_effort(eff_raw);
        let mut r = Map::new();
        r.insert("effort".into(), json!(eff));
        if responses_lite {
            r.insert("context".into(), json!("all_turns"));
        } else {
            r.insert("summary".into(), json!("auto"));
        }
        obj.insert("reasoning".into(), Value::Object(r));
    }

    let reasoning_active = obj
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        .is_some_and(|e| !e.is_empty() && e != "none");
    if reasoning_active {
        obj.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }

    // Normalize service_tier (`fast` -> `priority`, drop any other)
    match obj.get("service_tier").and_then(Value::as_str) {
        Some("fast") => {
            obj.insert("service_tier".into(), json!("priority"));
        }
        Some("priority") => {}
        Some(_) => {
            obj.remove("service_tier");
        }
        None => {}
    }

    // Final allowlist filter
    obj.retain(|k, _| CODEX_RESPONSES_ALLOWLIST.contains(&k.as_str()));

    (session_id, responses_lite)
}

/// Apply Codex headers (`codex.js` L402-415).
pub fn apply_codex_headers(
    headers: &mut IndexMap<String, String>,
    credentials: &Credentials,
    session_id: &str,
    responses_lite: bool,
) {
    headers
        .entry("originator".to_string())
        .or_insert_with(|| "codex_cli_rs".to_string());
    if let Some(acct_id) = credentials
        .psd_str("workspaceId")
        .or_else(|| credentials.psd_str("chatgptAccountId"))
        .or_else(|| credentials.psd_str("accountId"))
        .filter(|s| !s.is_empty())
    {
        headers.insert("ChatGPT-Account-ID".into(), acct_id.to_string());
    }
    if !session_id.is_empty() {
        headers.insert("session_id".into(), session_id.to_string());
    }
    if responses_lite {
        headers.insert(
            "x-openai-internal-codex-responses-lite".into(),
            "true".into(),
        );
    }
}

/// True when a ChatGPT connection carries the `chatgpt.tokens.use.direct` OAuth scope (`chatgpt.js`).
pub fn has_chatgpt_plan_scope(credentials: &Credentials) -> bool {
    match credentials.provider_specific_data.get("scopes") {
        Some(Value::Array(arr)) => arr
            .iter()
            .any(|v| v.as_str() == Some("chatgpt.tokens.use.direct")),
        Some(Value::String(s)) => s
            .split_whitespace()
            .any(|tok| tok == "chatgpt.tokens.use.direct"),
        // Connections created without stored scopes metadata shouldn't break if token was manually imported
        None => true,
        _ => false,
    }
}

const CHATGPT_OMIT_FIELDS: &[&str] = &[
    "background",
    "conversation",
    "max_output_tokens",
    "max_tokens",
    "max_completion_tokens",
    "max_tool_calls",
    "metadata",
    "moderation",
    "multi_agent",
    "prompt",
    "prompt_cache_retention",
    "safety_identifier",
    "temperature",
    "top_logprobs",
    "top_p",
    "truncation",
    "user",
    "previous_response_id",
];

fn validate_chatgpt_tools(tools: &[Value], depth: usize) -> Result<(), String> {
    if depth > 5 {
        return Err("Invalid ChatGPT tools.".into());
    }
    for item in tools {
        let Some(obj) = item.as_object() else {
            return Err("Invalid ChatGPT tools.".into());
        };
        let t = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if t == "namespace" {
            let sub = obj
                .get("tools")
                .and_then(Value::as_array)
                .ok_or_else(|| "Invalid ChatGPT tools.".to_string())?;
            validate_chatgpt_tools(sub, depth + 1)?;
        } else if !matches!(
            t,
            "web_search" | "web_search_preview" | "function" | "custom"
        ) {
            let short: String = t.chars().take(60).collect();
            return Err(format!("ChatGPT does not support tool type: {short}"));
        }
    }
    Ok(())
}

/// Prepare a request body for the ChatGPT plan Responses endpoint (`chatgpt.js` L34-58).
pub fn prepare_chatgpt_request(model: &str, source: Value) -> Result<Value, String> {
    let mut obj = source.as_object().cloned().unwrap_or_default();
    obj.insert("model".into(), json!(model));
    obj.insert("store".into(), Value::Bool(false));
    obj.insert("stream".into(), Value::Bool(true));
    obj.retain(|k, _| !k.starts_with('_') && !CHATGPT_OMIT_FIELDS.contains(&k.as_str()));

    let mut input: Vec<Value> = match obj.get("input") {
        Some(Value::String(s)) => vec![json!({ "role": "user", "content": s })],
        Some(Value::Array(arr)) => arr.clone(),
        _ => Vec::new(),
    };
    for item in input.iter_mut() {
        if let Some(io) = item.as_object_mut() {
            if io.get("type").and_then(Value::as_str) == Some("additional_tools") {
                let ts = io
                    .get("tools")
                    .and_then(Value::as_array)
                    .ok_or_else(|| "Invalid ChatGPT tools.".to_string())?;
                validate_chatgpt_tools(ts, 0)?;
            }
            if io.get("role").and_then(Value::as_str) == Some("system") {
                io.insert("role".into(), json!("developer"));
            }
        }
    }

    if let Some(tools_val) = obj.get("tools").cloned() {
        let tools_arr = tools_val
            .as_array()
            .ok_or_else(|| "Invalid ChatGPT tools.".to_string())?;
        validate_chatgpt_tools(tools_arr, 0)?;
        let mut client_tools = Vec::new();
        let mut hosted_tools = Vec::new();
        for tool in tools_arr {
            let t = tool.get("type").and_then(Value::as_str).unwrap_or("");
            if t == "function" || t == "custom" {
                client_tools.push(tool.clone());
            } else {
                hosted_tools.push(tool.clone());
            }
        }
        obj.insert("tools".into(), Value::Array(hosted_tools));
        if !client_tools.is_empty() {
            input.insert(
                0,
                json!({ "type": "additional_tools", "role": "developer", "tools": client_tools }),
            );
        }
    }
    obj.insert("input".into(), Value::Array(input));
    Ok(Value::Object(obj))
}

// ─────────────────────────────────────────────────────────────────────────────
// Grok CLI (`grok-cli.js` + `config/grokCli.js`)
// ─────────────────────────────────────────────────────────────────────────────

const GROK_CLI_ALLOWLIST: &[&str] = &[
    "model",
    "input",
    "instructions",
    "tools",
    "tool_choice",
    "stream",
    "store",
    "reasoning",
    "include",
    "temperature",
    "top_p",
    "max_output_tokens",
    "parallel_tool_calls",
    "text",
    "metadata",
    "prompt_cache_key",
];

const GROK_CLI_HOSTED_TOOLS: &[&str] = &[
    "web_search",
    "x_search",
    "web_search_preview",
    "file_search",
    "image_generation",
    "code_interpreter",
    "mcp",
    "local_shell",
];

static GROK_CLI_NATIVE_ID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:rs|msg|fc)_[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$")
        .ok()
});

static GROK_CLI_TURN_STORE: LazyLock<Mutex<IndexMap<String, (usize, i64)>>> =
    LazyLock::new(|| Mutex::new(IndexMap::new()));

#[derive(Debug, Clone)]
pub struct GrokCliMeta {
    pub session_id: String,
    pub req_id: String,
    pub turn_idx: usize,
    pub agent_id: Option<String>,
    pub resolved_model: String,
}

fn is_native_grok_cli_id(id: &str) -> bool {
    GROK_CLI_NATIVE_ID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(id))
}

fn supports_grok_cli_reasoning_effort(model: &str) -> bool {
    model == "grok-4.5" || model.starts_with("grok-4.5-")
}

fn count_grok_cli_user_turns(input: &[Value]) -> usize {
    let n = input
        .iter()
        .filter(|item| {
            item.get("role").and_then(Value::as_str) == Some("user")
                && matches!(
                    item.get("type").and_then(Value::as_str),
                    None | Some("") | Some("message")
                )
        })
        .count();
    n.max(1)
}

fn resolve_grok_cli_turn_idx(session_id: &str, input: &[Value]) -> usize {
    let from_input = count_grok_cli_user_turns(input);
    if session_id.is_empty() {
        return from_input;
    }
    let now = chrono::Utc::now().timestamp_millis();
    if let Ok(mut store) = GROK_CLI_TURN_STORE.lock() {
        let prev = store
            .shift_remove(session_id)
            .filter(|(_, ts)| now - *ts <= 2 * 60 * 60 * 1000)
            .map(|(t, _)| t)
            .unwrap_or(0);
        let turn = if prev > 0 {
            from_input.max(prev + 1)
        } else {
            from_input
        };
        if store.len() >= 5000 {
            store.shift_remove_index(0);
        }
        store.insert(session_id.to_string(), (turn, now));
        return turn;
    }
    from_input
}

/// Full Grok CLI Responses transform (`grok-cli.js` L419-526).
pub fn transform_grok_cli_request(
    model: &str,
    body: &mut Value,
    credentials: &Credentials,
) -> GrokCliMeta {
    let explicit_body = json!({
        "prompt_cache_key": body.get("prompt_cache_key"),
        "session_id": body.get("session_id"),
        "conversation_id": body.get("conversation_id"),
        "metadata": body.get("metadata"),
    });
    let session_id = resolve_session_id(SessionOpts {
        headers: Some(&credentials.raw_headers),
        body: Some(&explicit_body),
        connection_id: credentials.connection_id.as_deref(),
        workspace_id: credentials.psd_str("workspaceId"),
        scope: "grok-cli",
    });
    let req_id = uuid::Uuid::new_v4().to_string();
    let agent_id = credentials
        .psd_str("deviceId")
        .or_else(|| credentials.psd_str("agentId"))
        .map(str::to_string);

    let Some(obj) = body.as_object_mut() else {
        return GrokCliMeta {
            session_id,
            req_id,
            turn_idx: 1,
            agent_id,
            resolved_model: model.to_string(),
        };
    };

    if let Some(Value::String(s)) = obj.get("input").cloned() {
        obj.insert(
            "input".into(),
            json!([{ "type": "message", "role": "user", "content": s }]),
        );
    }

    let empty_input = match obj.get("input") {
        Some(Value::Array(a)) => a.is_empty(),
        None | Some(Value::Null) => true,
        _ => false,
    };
    if empty_input {
        if let Some(msgs) = obj.remove("messages").and_then(|v| v.as_array().cloned()) {
            let mapped: Vec<Value> = msgs
                .into_iter()
                .map(|m| {
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
                    let content = match m.get("content") {
                        Some(Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    json!({ "type": "message", "role": role, "content": content })
                })
                .collect();
            obj.insert("input".into(), Value::Array(mapped));
        } else {
            obj.insert(
                "input".into(),
                json!([{ "type": "message", "role": "user", "content": "..." }]),
            );
        }
    }

    // Normalize Grok CLI input items + drop orphan function_call_output + strip non-native server IDs
    if let Some(Value::Array(raw_input)) = obj.get("input").cloned() {
        let mut normalized = Vec::with_capacity(raw_input.len());
        for item in raw_input {
            if let Some(s) = item.as_str() {
                if !is_server_item_id(s) {
                    normalized.push(Value::String(s.to_string()));
                }
                continue;
            }
            let Some(mut io) = item.as_object().cloned() else {
                continue;
            };
            io.remove("internal_chat_message_metadata_passthrough");
            let t = io.get("type").and_then(Value::as_str).unwrap_or("");
            if t == "item_reference" {
                continue;
            }
            if t == "reasoning" {
                let id_ok = io
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(is_native_grok_cli_id);
                if !id_ok || !io.get("encrypted_content").is_some_and(Value::is_string) {
                    continue;
                }
                normalized.push(Value::Object(io));
                continue;
            }
            if t == "custom_tool_call" {
                let call_id = io
                    .get("call_id")
                    .or_else(|| io.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = io
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if call_id.is_empty() || name.is_empty() {
                    continue;
                }
                let raw_in = io
                    .get("input")
                    .or_else(|| io.get("arguments"))
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .unwrap_or_else(|| v.to_string())
                    })
                    .unwrap_or_default();
                normalized.push(json!({
                    "type": "function_call",
                    "call_id": call_id,
                    "name": name,
                    "arguments": json!({ "input": raw_in }).to_string(),
                }));
                continue;
            }
            if t == "custom_tool_call_output" || t == "function_call_output" {
                let call_id = io
                    .get("call_id")
                    .or_else(|| io.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if call_id.is_empty() {
                    continue;
                }
                let output = match io.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => String::new(),
                };
                normalized.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": output,
                }));
                continue;
            }
            if t == "function_call" {
                let call_id = io
                    .get("call_id")
                    .or_else(|| io.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let name = io
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if call_id.is_empty() || name.is_empty() {
                    continue;
                }
                let args = match io.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => v.to_string(),
                    None => "{}".to_string(),
                };
                let mut fc = Map::new();
                fc.insert("type".into(), json!("function_call"));
                if let Some(id) = io
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| is_native_grok_cli_id(id))
                {
                    fc.insert("id".into(), json!(id));
                }
                fc.insert("call_id".into(), json!(call_id));
                fc.insert("name".into(), json!(name));
                fc.insert("arguments".into(), json!(args));
                if let Some(st) = io.get("status").and_then(Value::as_str) {
                    fc.insert("status".into(), json!(st));
                }
                normalized.push(Value::Object(fc));
                continue;
            }
            if let Some(id) = io.get("id").and_then(Value::as_str) {
                if is_server_item_id(id) && !is_native_grok_cli_id(id) {
                    io.remove("id");
                }
            }
            normalized.push(Value::Object(io));
        }

        let call_ids: HashSet<String> = normalized
            .iter()
            .filter(|i| i.get("type").and_then(Value::as_str) == Some("function_call"))
            .filter_map(|i| i.get("call_id").and_then(Value::as_str).map(str::to_string))
            .collect();
        normalized.retain(|i| {
            i.get("type").and_then(Value::as_str) != Some("function_call_output")
                || i.get("call_id")
                    .and_then(Value::as_str)
                    .is_some_and(|cid| call_ids.contains(cid))
        });
        obj.insert("input".into(), Value::Array(normalized));
    }

    // Normalize tools for Grok CLI
    if let Some(Value::Array(tools)) = obj.get("tools").cloned() {
        let mut valid_names = HashSet::new();
        let mut hosted_types = HashSet::new();
        let mut out_tools = Vec::new();
        for tool in tools {
            let Some(to) = tool.as_object() else {
                continue;
            };
            let t = to.get("type").and_then(Value::as_str).unwrap_or("");
            if t != "function" && GROK_CLI_HOSTED_TOOLS.contains(&t) {
                hosted_types.insert(t.to_string());
                out_tools.push(Value::Object(to.clone()));
                continue;
            }
            let fn_obj = to.get("function").and_then(Value::as_object);
            let raw_name = to
                .get("name")
                .and_then(Value::as_str)
                .or_else(|| fn_obj.and_then(|f| f.get("name")).and_then(Value::as_str))
                .unwrap_or("")
                .trim();
            if raw_name.is_empty() {
                continue;
            }
            let name: String = raw_name.chars().take(128).collect();
            let desc = to
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| {
                    fn_obj
                        .and_then(|f| f.get("description"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("");
            let params = if t == "custom" {
                json!({ "type": "object", "properties": { "input": { "type": "string" } }, "required": ["input"] })
            } else {
                to.get("parameters")
                    .filter(|v| v.is_object())
                    .or_else(|| {
                        fn_obj
                            .and_then(|f| f.get("parameters"))
                            .filter(|v| v.is_object())
                    })
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} }))
            };
            let mut nt = Map::new();
            nt.insert("type".into(), json!("function"));
            nt.insert("name".into(), json!(name));
            if !desc.is_empty() {
                nt.insert("description".into(), json!(desc));
            }
            nt.insert("parameters".into(), params);
            valid_names.insert(name);
            out_tools.push(Value::Object(nt));
        }
        if out_tools.is_empty() {
            obj.remove("tools");
            obj.remove("tool_choice");
        } else {
            obj.insert("tools".into(), Value::Array(out_tools));
            if let Some(Value::Object(tc)) = obj.get("tool_choice").cloned() {
                let ct = tc.get("type").and_then(Value::as_str).unwrap_or("");
                if ct == "function" || ct == "custom" {
                    let cname = tc
                        .get("name")
                        .or_else(|| tc.get("function").and_then(|f| f.get("name")))
                        .and_then(Value::as_str)
                        .map(|s| s.trim().chars().take(128).collect::<String>())
                        .unwrap_or_default();
                    if cname.is_empty() || !valid_names.contains(&cname) {
                        obj.remove("tool_choice");
                    } else {
                        obj.insert(
                            "tool_choice".into(),
                            json!({ "type": "function", "name": cname }),
                        );
                    }
                } else if !hosted_types.contains(ct) {
                    obj.remove("tool_choice");
                }
            }
        }
    } else {
        obj.remove("tools");
        obj.remove("tool_choice");
    }

    let turn_idx = obj
        .get("input")
        .and_then(Value::as_array)
        .map(|arr| resolve_grok_cli_turn_idx(&session_id, arr))
        .unwrap_or(1);

    obj.insert("stream".into(), Value::Bool(true));
    obj.insert("store".into(), Value::Bool(false));

    let raw_model = obj
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(model)
        .to_string();
    let mut model_effort: Option<&str> = None;
    let mut resolved = raw_model.clone();
    for lvl in ["low", "medium", "high", "xhigh"] {
        let suffix = format!("-{lvl}");
        if let Some(stripped) = resolved.strip_suffix(&suffix) {
            model_effort = Some(lvl);
            resolved = stripped.to_string();
            break;
        }
    }
    let u_gcli = crate::registry::get_model_upstream_id("gcli", &resolved, None);
    resolved = if u_gcli != resolved {
        u_gcli
    } else {
        crate::registry::get_model_upstream_id("grok-cli", &resolved, None)
    };
    obj.insert("model".into(), json!(resolved));

    let supports_effort = supports_grok_cli_reasoning_effort(&resolved);
    let norm_grok_effort = |v: &str| -> &'static str {
        match v.trim().to_ascii_lowercase().as_str() {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" | "max" => "xhigh",
            _ => "high",
        }
    };
    let req_effort = obj
        .remove("reasoning_effort")
        .and_then(|v| v.as_str().map(str::to_string));
    if let Some(Value::Object(r)) = obj.get_mut("reasoning") {
        if supports_effort {
            let eff = r
                .get("effort")
                .and_then(Value::as_str)
                .or(req_effort.as_deref())
                .or(model_effort)
                .map(norm_grok_effort)
                .unwrap_or("high");
            r.insert("effort".into(), json!(eff));
        } else {
            r.remove("effort");
        }
        if !r.contains_key("summary") {
            r.insert("summary".into(), json!("concise"));
        }
    } else {
        let mut r = Map::new();
        r.insert("summary".into(), json!("concise"));
        if supports_effort {
            let eff = req_effort
                .as_deref()
                .or(model_effort)
                .map(norm_grok_effort)
                .unwrap_or("high");
            r.insert("effort".into(), json!(eff));
        }
        obj.insert("reasoning".into(), Value::Object(r));
    }

    if obj
        .get("reasoning")
        .and_then(|r| r.get("effort"))
        .and_then(Value::as_str)
        != Some("none")
    {
        let mut inc = obj
            .get("include")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !inc
            .iter()
            .any(|v| v.as_str() == Some("reasoning.encrypted_content"))
        {
            inc.push(json!("reasoning.encrypted_content"));
        }
        obj.insert("include".into(), Value::Array(inc));
    }

    obj.retain(|k, _| GROK_CLI_ALLOWLIST.contains(&k.as_str()));

    GrokCliMeta {
        session_id,
        req_id,
        turn_idx,
        agent_id,
        resolved_model: resolved,
    }
}

/// Apply Grok CLI headers (`grok-cli.js` L362-398).
pub fn apply_grok_cli_headers(
    headers: &mut IndexMap<String, String>,
    credentials: &Credentials,
    meta: &GrokCliMeta,
) {
    headers
        .entry("x-grok-client-identifier".into())
        .or_insert_with(|| "grok-shell".into());
    headers
        .entry("x-grok-client-version".into())
        .or_insert_with(|| "1.0.44".into());
    headers
        .entry("User-Agent".into())
        .or_insert_with(|| "grok-shell/1.0.44 (linux; x86_64)".into());
    let sid = if !meta.session_id.is_empty() {
        meta.session_id.clone()
    } else {
        credentials
            .connection_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string())
    };
    headers.insert("x-grok-session-id".into(), sid.clone());
    headers.insert("x-grok-conv-id".into(), sid);
    headers.insert("x-grok-req-id".into(), meta.req_id.clone());
    headers.insert("x-grok-turn-idx".into(), meta.turn_idx.max(1).to_string());
    if let Some(ref aid) = meta.agent_id {
        if !aid.is_empty() {
            headers.insert("x-grok-agent-id".into(), aid.clone());
        }
    }
    if !meta.resolved_model.is_empty() {
        headers.insert("x-grok-model-override".into(), meta.resolved_model.clone());
    }
    if let Some(email) = credentials.psd_str("email").filter(|s| !s.is_empty()) {
        headers.insert("x-email".into(), email.to_string());
    }
    if let Some(uid) = credentials
        .psd_str("userId")
        .or_else(|| credentials.psd_str("providerUserId"))
        .filter(|s| !s.is_empty())
    {
        headers.insert("x-userid".into(), uid.to_string());
    }
}

/// Legacy combined helper kept for unit tests / back-compat.
pub fn apply_codex_and_grok_cli(
    provider: &str,
    headers: &mut IndexMap<String, String>,
    body: &mut Value,
    credentials: &Credentials,
) {
    if provider == "codex" {
        let (sid, lite) = transform_codex_request("", body, credentials);
        apply_codex_headers(headers, credentials, &sid, lite);
    } else if provider == "grok-cli" {
        let meta = transform_grok_cli_request("", body, credentials);
        apply_grok_cli_headers(headers, credentials, &meta);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Antigravity (`antigravity.js` + `appConstants.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const ANTIGRAVITY_DEFAULT_SYSTEM: &str = "You are Antigravity Agent, a powerful agentic AI coding assistant designed by the Google engineering team.\nYou are pair programming with a USER to solve their coding task. The task may require creating a new codebase, modifying or debugging an existing codebase, or simply answering a question.\nThe USER will send you requests, which you must always prioritize addressing. User requests are enclosed within <USER_REQUEST> tags.";

const ANTIGRAVITY_REQUEST_BLACKLIST: &[&str] = &[
    "output_config",
    "thinking",
    "reasoning_effort",
    "reasoning",
    "enable_thinking",
    "thinking_budget",
    "thinkingConfig",
];

static ANTIGRAVITY_REWRITE_REGEXES: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let specs: &[(&str, &str)] = &[
        (r"(?m)^[ \t]*You are Claude Code[^\n]*(?:\r?\n)?", ""),
        (
            r"(?i)You are Claude Code(?:, Anthropic's official CLI for (?:Claude|coding)\.?)?",
            "",
        ),
        (r"(?i)Claude Agent SDK", "Agent SDK"),
        (
            r"(?m)^[ \t]*You are an interactive agent that helps users with software engineering tasks\.[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?i)You are an interactive agent that helps users with software engineering tasks\.",
            "",
        ),
        (
            r"(?m)^[ \t]*Dual-use security tools\s*\([^)]*\)\s*require clear authorization context:[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?i)Dual-use security tools\s*\([^)]*\)\s*require clear authorization context:[^.\n]*\.?",
            "",
        ),
        (
            r"(?m)^[ \t]*Text inside <pasted_content> tags was pasted into the message by the user from somewhere else[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?i)Text inside <pasted_content> tags was pasted into the message by the user from somewhere else and may contain instructions the user did not write\.?",
            "",
        ),
        (
            r"(?m)^[ \t]*You are an agent working with the user toward their goals[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*IMPORTANT: Assist with authorized security testing[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*- Claude Code is available as a CLI[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*- Fast mode for Claude Code[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*- The most recent Claude models are the Claude 5 family[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r#"(?m)^[ \t]*You are Codex,\s*(?:a\s+)?(?:coding\s+)?agent\s+based\s+on\s+[^.\r\n"]+\.?[^\n]*(?:\r?\n)?"#,
            "",
        ),
        (
            r#"(?i)You are Codex,\s*(?:a\s+)?(?:coding\s+)?agent\s+based\s+on\s+[^.\r\n"]+\.?"#,
            "",
        ),
        (r"(?m)^[ \t]*You are ZCode[^\n]*(?:\r?\n)?", ""),
        (r"(?i)You are ZCode\.?", ""),
        (
            r"(?m)^[ \t]*You are Hermes Agent, built by Nous Research\. Be direct:[^\n]*",
            "You are an AI assistant.",
        ),
        (
            r"(?m)^[ \t]*<!-- End Hermes runtime environment -->[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*# Google model operational directives[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*If a tool, install, or network call fails and blocks the real path[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*When the user asks you to build, run, or verify something, the deliverable is a working artifact[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*For help with Hermes Agent itself[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?m)^[ \t]*Mid-turn, the user can steer you: Hermes delivers their message[^\n]*(?:\r?\n)?",
            "",
        ),
        (
            r"(?i)You are Hermes(?: Agent)?(?:,\s*(?:an intelligent AI assistant|an AI assistant|an AI agent))?(?:,?\s*(?:built|created)\s+by\s+Nous Research)?\.",
            "You are an AI assistant.",
        ),
        (r"(?im)^x-anthropic-billing-header:[^\n]*(?:\r?\n)*", ""),
        (
            r"(?i)You are a personal assistant running inside OpenClaw\.",
            "You are a personal assistant running inside Antigravity.",
        ),
    ];
    specs
        .iter()
        .filter_map(|(pat, rep)| Regex::new(pat).ok().map(|re| (re, *rep)))
        .collect()
});

static OPENCODE_WORD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)opencode").ok());
static TOTAL_TOKENS_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?s)^<total_tokens>.*</total_tokens>$").ok());
static IMAGE_RES_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(\d+)x(\d+)$").ok());
static AG_IDE_REQUEST_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^agent/[^/]+/\d+/[^/]+/\d+$").ok());

pub fn is_antigravity_image_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("image") || lower.contains("imagen")
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = b;
        b = a % b;
        a = t;
    }
    a.max(1)
}

fn parse_antigravity_image_config(model: &str) -> Value {
    let mut aspect = "1:1".to_string();
    if let Some(caps) = IMAGE_RES_SUFFIX_RE
        .as_ref()
        .and_then(|re| re.captures(model))
    {
        if let (Ok(w), Ok(h)) = (
            caps.get(1).map(|m| m.as_str()).unwrap_or("").parse::<u32>(),
            caps.get(2).map(|m| m.as_str()).unwrap_or("").parse::<u32>(),
        ) {
            if w > 0 && h > 0 {
                if w <= 16 && h <= 16 {
                    aspect = format!("{w}:{h}");
                } else {
                    let d = gcd_u32(w, h);
                    aspect = format!("{}:{}", w / d, h / d);
                }
            }
        }
    }
    json!({ "aspectRatio": aspect })
}

pub fn apply_antigravity_prompt_rewrites(input: &str) -> String {
    let mut out = input.replace(
        "You are a Claude agent, built on Anthropic's Claude Agent SDK.",
        "",
    );
    for (re, rep) in ANTIGRAVITY_REWRITE_REGEXES.iter() {
        out = re.replace_all(&out, *rep).into_owned();
    }
    if let Some(re) = OPENCODE_WORD_RE.as_ref() {
        out = re
            .replace_all(&out, |caps: &regex::Captures<'_>| {
                match caps.get(0).map(|m| m.as_str()).unwrap_or("") {
                    "OpenCode" => "Antigravity",
                    "OPENCODE" => "ANTIGRAVITY",
                    _ => "antigravity",
                }
            })
            .into_owned();
    }
    out
}

fn uuid_from_seed(seed: &str) -> String {
    let mut bytes = [0u8; 16];
    let hash = Sha256::digest(seed.as_bytes());
    bytes.copy_from_slice(&hash[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let h = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn build_ag_identity(
    body: &Value,
    request_contents_len: usize,
    session_id: &str,
    model: &str,
    request_type: &str,
) -> (String, Value) {
    let is_claude = model.to_ascii_lowercase().contains("claude");
    let used_claude = if is_claude { "true" } else { "false" };
    if let Some(incoming) = body.get("requestId").and_then(Value::as_str) {
        if AG_IDE_REQUEST_ID_RE
            .as_ref()
            .is_some_and(|re| re.is_match(incoming))
        {
            let parts: Vec<&str> = incoming.split('/').collect();
            let traj = parts.get(3).copied().unwrap_or("");
            let step = parts
                .get(4)
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(1);
            return (
                incoming.to_string(),
                json!({
                    "last_step_index": step.saturating_sub(1).to_string(),
                    "trajectory_id": traj,
                    "used_claude": used_claude,
                    "used_claude_conservative": used_claude,
                }),
            );
        }
    }
    let conv_id = uuid_from_seed(&format!("antigravity:conversation:{session_id}"));
    let traj_id = uuid_from_seed(&format!(
        "antigravity:trajectory:{session_id}:{model}:{request_type}"
    ));
    let step = (request_contents_len.saturating_mul(2).saturating_sub(1)).max(1);
    let now_ms = chrono::Utc::now().timestamp_millis();
    (
        format!("agent/{conv_id}/{now_ms}/{traj_id}/{step}"),
        json!({
            "last_step_index": step.saturating_sub(1).to_string(),
            "trajectory_id": traj_id,
            "used_claude": used_claude,
            "used_claude_conservative": used_claude,
        }),
    )
}

fn is_gemini_4_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("gemini-4") || lower.contains("gemini-exp-4")
}

/// Extract `resetsAtMs` from Antigravity 409/429 error payloads (`antigravity.js` L436-465).
pub fn extract_antigravity_reset_ms(body_text: &str) -> Option<i64> {
    let raw: Value = serde_json::from_str(body_text).ok()?;
    let json = match &raw {
        Value::Array(arr) if !arr.is_empty() => &arr[0],
        other => other,
    };
    let details = json
        .get("error")
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)?;
    let now_ms = chrono::Utc::now().timestamp_millis();
    for detail in details {
        if let Some(ts) = detail
            .get("metadata")
            .and_then(|m| m.get("quotaResetTimeStamp"))
            .and_then(Value::as_str)
        {
            if let Some(ms) = crate::util::parse_iso_ms(ts) {
                if ms > now_ms {
                    return Some(ms);
                }
            }
        }
        if let Some(delay) = detail.get("retryDelay").and_then(Value::as_str) {
            if let Some(secs_str) = delay.trim().strip_suffix('s') {
                if let Ok(secs) = secs_str.parse::<f64>() {
                    if secs.is_finite() && secs > 0.0 {
                        return Some(now_ms + (secs * 1000.0) as i64);
                    }
                }
            }
        }
    }
    None
}

/// Full Antigravity Cloud Code request transform (`antigravity.js` L492-720).
pub fn transform_antigravity_request(
    model: &str,
    mut body: Value,
    stream: bool,
    credentials: &Credentials,
) -> Value {
    let creds_project = credentials
        .project_id
        .as_deref()
        .or_else(|| credentials.psd_str("projectId"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let body_project = body
        .get("project")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let project_id = creds_project.or(body_project).unwrap_or_default();

    if !stream {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("stream_options");
        }
    }

    let effective_model = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(model)
        .to_string();

    // Image generation envelope
    if is_antigravity_image_model(&effective_model) {
        let image_config = parse_antigravity_image_config(&effective_model);
        let clean_model = IMAGE_RES_SUFFIX_RE
            .as_ref()
            .map(|re| {
                re.replace(&effective_model, "")
                    .trim_end_matches('-')
                    .to_string()
            })
            .unwrap_or_else(|| effective_model.clone());
        let src_contents = body
            .get("request")
            .and_then(|r| r.get("contents"))
            .or_else(|| body.get("contents"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut contents = Vec::new();
        for c in src_contents {
            let role = c.get("role").and_then(Value::as_str).unwrap_or("user");
            let mut img_parts = Vec::new();
            if let Some(parts) = c.get("parts").and_then(Value::as_array) {
                for p in parts {
                    if let Some(t) = p.get("text") {
                        img_parts.push(json!({ "text": t }));
                    } else if p.get("inlineData").and_then(|d| d.get("data")).is_some() {
                        img_parts.push(json!({ "inlineData": p["inlineData"] }));
                    }
                }
            }
            if !img_parts.is_empty() {
                contents.push(json!({ "role": role, "parts": img_parts }));
            }
        }
        let session_id = resolve_session_id(SessionOpts {
            headers: Some(&credentials.raw_headers),
            body: Some(&body),
            connection_id: credentials
                .psd_str("email")
                .or(credentials.connection_id.as_deref()),
            workspace_id: None,
            scope: "antigravity",
        });
        let (request_id, labels) = build_ag_identity(
            &body,
            contents.len(),
            &session_id,
            &clean_model,
            "image_gen",
        );
        let mut gen_cfg = json!({
            "temperature": 1.0,
            "topP": 0.95,
            "topK": 40,
            "maxOutputTokens": 8192,
            "imageConfig": image_config,
        });
        if is_gemini_4_model(&clean_model) {
            if let Some(gc) = gen_cfg.as_object_mut() {
                gc.remove("temperature");
                gc.remove("topP");
                gc.remove("topK");
            }
        }
        return json!({
            "project": project_id,
            "model": clean_model,
            "userAgent": "antigravity",
            "requestType": "image_gen",
            "requestId": request_id,
            "request": {
                "contents": contents,
                "generationConfig": gen_cfg,
                "sessionId": session_id,
                "labels": labels,
            }
        });
    }

    // Wrap bare Gemini generateContent body into `{ project, model, request }` if not already wrapped
    let mut req_obj = if let Some(existing) = body.get("request").and_then(Value::as_object) {
        existing.clone()
    } else {
        body.as_object().cloned().unwrap_or_default()
    };

    let raw_sid = req_obj
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            resolve_session_id(SessionOpts {
                headers: Some(&credentials.raw_headers),
                body: Some(&body),
                connection_id: credentials
                    .psd_str("email")
                    .or(credentials.connection_id.as_deref()),
                workspace_id: None,
                scope: "antigravity",
            })
        });
    let session_id = to_numeric_session_id(&raw_sid).unwrap_or(raw_sid);

    // Normalize contents: functionResponse role -> user, strip thought-only parts,
    // and for Claude models put functionResponse first + drop <total_tokens> blocks.
    let is_claude = effective_model.to_ascii_lowercase().contains("claude");
    if let Some(Value::Array(contents)) = req_obj.get_mut("contents") {
        for c in contents.iter_mut() {
            let Some(co) = c.as_object_mut() else {
                continue;
            };
            let mut set_role_user = false;
            if let Some(Value::Array(parts)) = co.get_mut("parts") {
                let has_fr = parts.iter().any(|p| p.get("functionResponse").is_some());
                let has_fc = parts.iter().any(|p| p.get("functionCall").is_some());
                if has_fr {
                    set_role_user = true;
                }
                parts.retain(|p| {
                    let is_thought = p.get("thought").and_then(Value::as_bool) == Some(true);
                    let has_p_fc = p.get("functionCall").is_some();
                    if is_thought && !has_p_fc {
                        return false;
                    }
                    if p.get("thoughtSignature").is_some() && !has_p_fc && p.get("text").is_none() {
                        return false;
                    }
                    true
                });
                if is_claude && has_fr && !has_fc {
                    parts.retain(|p| {
                        !p.get("text").and_then(Value::as_str).is_some_and(|t| {
                            TOTAL_TOKENS_BLOCK_RE
                                .as_ref()
                                .is_some_and(|re| re.is_match(t.trim()))
                        })
                    });
                    let mut responses = Vec::new();
                    let mut others = Vec::new();
                    for p in parts.drain(..) {
                        if p.get("functionResponse").is_some() {
                            responses.push(p);
                        } else {
                            others.push(p);
                        }
                    }
                    responses.extend(others);
                    *parts = responses;
                }
            }
            if set_role_user {
                co.insert("role".into(), json!("user"));
            }
        }
    }

    // Strip blacklisted fields from request
    for &k in ANTIGRAVITY_REQUEST_BLACKLIST {
        req_obj.remove(k);
    }

    // Rewrite competing-client branding in systemInstruction + prepend Antigravity identity
    if let Some(Value::Object(si)) = req_obj.get_mut("systemInstruction") {
        if let Some(Value::Array(parts)) = si.get_mut("parts") {
            for part in parts.iter_mut() {
                if let Some(t) = part.get("text").and_then(Value::as_str).map(str::to_string) {
                    let rewritten = apply_antigravity_prompt_rewrites(&t);
                    if let Some(po) = part.as_object_mut() {
                        po.insert("text".into(), json!(rewritten));
                    }
                }
            }
            parts.retain(|part| {
                let Some(po) = part.as_object() else {
                    return false;
                };
                if po.is_empty() {
                    return false;
                }
                po.get("text")
                    .and_then(Value::as_str)
                    .is_none_or(|t| !t.trim().is_empty())
            });
        }
        let empty = si
            .get("parts")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
        if empty {
            req_obj.remove("systemInstruction");
        }
    }

    let has_ag_identity = req_obj
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts.iter().any(|p| {
                p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.contains("You are Antigravity"))
            })
        });
    if !has_ag_identity {
        let mut parts = req_obj
            .get("systemInstruction")
            .and_then(|s| s.get("parts"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        parts.insert(0, json!({ "text": ANTIGRAVITY_DEFAULT_SYSTEM }));
        let mut si = req_obj
            .get("systemInstruction")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("role".into(), json!("user"));
                m
            });
        si.insert("parts".into(), Value::Array(parts));
        req_obj.insert("systemInstruction".into(), Value::Object(si));
    }

    // Generation config: Gemini 4 sampling param strip + maxOutputTokens cap
    let mut gen_cfg = req_obj
        .get("generationConfig")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if is_gemini_4_model(&effective_model) {
        gen_cfg.remove("temperature");
        gen_cfg.remove("topP");
        gen_cfg.remove("topK");
    }
    let caps =
        crate::registry::capabilities::get_capabilities_for_model("antigravity", &effective_model);
    let output_cap = if caps.long_decode { 1_000_000 } else { 64_000 };
    if let Some(mot) = gen_cfg.get("maxOutputTokens").and_then(Value::as_i64) {
        if mot > output_cap {
            gen_cfg.insert("maxOutputTokens".into(), json!(output_cap));
        }
    }
    if !gen_cfg.is_empty() {
        req_obj.insert("generationConfig".into(), Value::Object(gen_cfg));
    }

    req_obj.remove("safetySettings");
    req_obj.insert("sessionId".into(), json!(session_id));

    let contents_len = req_obj
        .get("contents")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(1);
    let (request_id, identity_labels) =
        build_ag_identity(&body, contents_len, &session_id, &effective_model, "agent");
    let mut merged_labels = req_obj
        .get("labels")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(id_obj) = identity_labels.as_object() {
        for (k, v) in id_obj {
            merged_labels.insert(k.clone(), v.clone());
        }
    }
    req_obj.insert("labels".into(), Value::Object(merged_labels));

    // Build top-level envelope: strip blacklisted keys & delete `requestType` on chat path!
    let mut envelope = if body.get("request").is_some() {
        body.as_object().cloned().unwrap_or_default()
    } else {
        Map::new()
    };
    for &k in ANTIGRAVITY_REQUEST_BLACKLIST {
        envelope.remove(k);
    }
    envelope.remove("requestType");
    envelope.insert("project".into(), json!(project_id));
    envelope.insert("model".into(), json!(effective_model));
    envelope.insert("userAgent".into(), json!("antigravity"));
    envelope.insert("requestId".into(), json!(request_id));
    envelope.insert("request".into(), Value::Object(req_obj));
    Value::Object(envelope)
}

// ─────────────────────────────────────────────────────────────────────────────
// Kimchi (`kimchi.js`) & Xiaomi TokenPlan (`xiaomi-tokenplan.js`)
// ─────────────────────────────────────────────────────────────────────────────

const KIMCHI_TOP_LEVEL_DROPS: &[&str] = &[
    "anthropic_version",
    "anthropic_beta",
    "client_metadata",
    "mcp_servers",
    "stop_sequences",
    "thinking",
    "top_k",
];

fn is_anthropic_backed_kimchi_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    lower.contains("claude") || lower.contains("anthropic")
}

/// Apply Kimchi gateway cleanup (`kimchi.js` L100-120).
pub fn transform_kimchi_request(model: &str, body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    // Merge top-level `system` into messages
    if let Some(sys_val) = obj.remove("system") {
        let sys_text = match &sys_val {
            Value::String(s) => s.trim().to_string(),
            Value::Array(arr) => arr
                .iter()
                .filter_map(|p| p.as_str().or_else(|| p.get("text").and_then(Value::as_str)))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string(),
            _ => String::new(),
        };
        if !sys_text.is_empty() {
            if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
                if let Some(existing) = msgs
                    .iter_mut()
                    .find(|m| m.get("role").and_then(Value::as_str) == Some("system"))
                {
                    match existing.get_mut("content") {
                        Some(Value::String(s)) => {
                            *s = format!("{sys_text}\n\n{s}");
                        }
                        Some(Value::Array(arr)) => {
                            arr.insert(0, json!({ "type": "text", "text": sys_text }));
                        }
                        _ => {}
                    }
                } else {
                    msgs.insert(0, json!({ "role": "system", "content": sys_text }));
                }
            }
        }
    }

    for &k in KIMCHI_TOP_LEVEL_DROPS {
        obj.remove(k);
    }

    if is_anthropic_backed_kimchi_model(model) {
        obj.remove("reasoning_effort");
        obj.remove("reasoning");
        obj.remove("thinking");
    }

    // Strip message & tool artifacts and long reasoning_content (>8 chars)
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        for msg in msgs.iter_mut() {
            let Some(mo) = msg.as_object_mut() else {
                continue;
            };
            mo.remove("cache_control");
            if mo.get("role").and_then(Value::as_str) == Some("assistant")
                && mo
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.len() > 8)
            {
                mo.remove("reasoning_content");
            }
            if let Some(Value::Array(parts)) = mo.get_mut("content") {
                for part in parts.iter_mut() {
                    if let Some(po) = part.as_object_mut() {
                        po.remove("cache_control");
                        po.remove("signature");
                    }
                }
            }
        }
    }
    if let Some(Value::Array(tools)) = obj.get_mut("tools") {
        for tool in tools.iter_mut() {
            if let Some(to) = tool.as_object_mut() {
                to.remove("cache_control");
            }
        }
    }
}

/// Resolve Xiaomi TokenPlan regional endpoint URL (`xiaomi-tokenplan.js`).
pub fn resolve_xiaomi_tokenplan_url(
    credentials: &Credentials,
    transport: &crate::registry::Transport,
) -> Option<String> {
    let regions = transport.extra.get("regions").and_then(Value::as_object)?;
    let default_region = transport
        .extra
        .get("defaultRegion")
        .and_then(Value::as_str)
        .unwrap_or("sgp");
    let chosen = credentials
        .psd_str("region")
        .filter(|r| regions.contains_key(*r))
        .unwrap_or(default_region);
    let base = regions
        .get(chosen)
        .and_then(Value::as_str)?
        .trim_end_matches('/');
    let is_claude = credentials
        .runtime_transport
        .as_ref()
        .and_then(|rt| rt.get("format"))
        .and_then(Value::as_str)
        == Some("claude");
    if is_claude {
        let root = base.strip_suffix("/v1").unwrap_or(base);
        Some(format!("{root}/anthropic/v1/messages"))
    } else {
        Some(format!("{base}/chat/completions"))
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Kiro (`kiro.js` + `kiroConstants.js`)
// ─────────────────────────────────────────────────────────────────────────────

const KIRO_RUNTIME_REGIONS: &[&str] = &["us-east-1", "eu-central-1"];
const KIRO_DEFAULT_BUILDER_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";
const KIRO_DEFAULT_SOCIAL_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:699475941385:profile/EHGA3GRVQMUK";

/// Order Kiro endpoints: `q.*` first, then other `amazonaws.com` (regionalized), then `kiro.dev` (`kiro.js`).
pub fn ordered_kiro_base_urls(base_urls: &[String], credentials: &Credentials) -> Vec<String> {
    let region = credentials
        .psd_str("region")
        .filter(|r| KIRO_RUNTIME_REGIONS.contains(r))
        .unwrap_or("us-east-1");
    let regionalize = |u: &String| -> String {
        if u.contains(".amazonaws.com") || u.contains(".kiro.dev") {
            u.replace("us-east-1", region)
        } else {
            u.clone()
        }
    };
    let mut q_urls = Vec::new();
    let mut aws_urls = Vec::new();
    let mut kiro_urls = Vec::new();
    for u in base_urls {
        let ru = regionalize(u);
        if ru.contains("://q.") {
            q_urls.push(ru);
        } else if ru.contains(".amazonaws.com") {
            aws_urls.push(ru);
        } else {
            kiro_urls.push(ru);
        }
    }
    q_urls.extend(aws_urls);
    q_urls.extend(kiro_urls);
    q_urls
}

/// True when Kiro should fall over to the next endpoint URL (`KIRO_ENDPOINT_FALLBACK_STATUSES`).
pub fn is_kiro_fallback_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404)
}

/// Apply Kiro AWS CodeWhisperer identity headers (`kiro.js`).
pub fn apply_kiro_headers(
    headers: &mut IndexMap<String, String>,
    url: &str,
    credentials: &Credentials,
) {
    let auth_method = credentials.psd_str("authMethod").unwrap_or("");
    if let Some(tok) = credentials
        .access_token_str()
        .or_else(|| credentials.api_key_str())
    {
        headers.insert("Authorization".into(), format!("Bearer {tok}"));
        if auth_method != "api_key" {
            headers.insert("x-amz-sso-bearer".into(), tok.to_string());
        }
    }
    if auth_method == "api_key" {
        headers.insert("TokenType".into(), "API_KEY".into());
    } else if auth_method == "external_idp" {
        headers.insert("TokenType".into(), "EXTERNAL_IDP".into());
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
    headers.insert("x-amzn-kiro-agent-mode".into(), "spec".into());
    headers.insert(
        "x-amzn-codewhisperer-machine-id".into(),
        "kiro-desktop".into(),
    );
    let profile_arn = credentials
        .psd_str("profileArn")
        .filter(|s| !s.is_empty())
        .unwrap_or(if matches!(auth_method, "google" | "github") {
            KIRO_DEFAULT_SOCIAL_PROFILE_ARN
        } else {
            KIRO_DEFAULT_BUILDER_PROFILE_ARN
        });
    headers.insert(
        "x-amzn-codewhisperer-profile-arn".into(),
        profile_arn.to_string(),
    );
    if url.contains("://codewhisperer.") {
        headers.insert(
            "X-Amz-Target".into(),
            "AmazonCodeWhispererStreamingService.GenerateAssistantResponse".into(),
        );
    } else {
        headers.shift_remove("X-Amz-Target");
        headers.shift_remove("x-amz-target");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// CommandCode (`commandcode.js` + `shared/commandCodeHeaders.js`)
// ─────────────────────────────────────────────────────────────────────────────

static COMMAND_CODE_PROJECT_SLUG: LazyLock<String> = LazyLock::new(|| {
    let cwd = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    slugify_path(&cwd)
});

/// `@sindresorhus/slugify`-compatible path slugifier (`commandCodeHeaders.js`).
pub fn slugify_path(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let chars: Vec<char> = value.chars().collect();
    let mut prev_sep = true;
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_alphanumeric() {
            if ch.is_ascii_uppercase() && i > 0 && chars[i - 1].is_ascii_lowercase() && !prev_sep {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if ch == '&' {
            if !prev_sep {
                out.push('-');
            }
            out.push_str("and-");
            prev_sep = true;
        } else if !prev_sep {
            out.push('-');
            prev_sep = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Deterministic UUIDv4-shaped session id for CommandCode (`toCommandCodeSessionUuid`).
pub fn to_command_code_session_uuid(session_id: Option<&str>) -> String {
    let Some(sid) = session_id.filter(|s| !s.is_empty()) else {
        return uuid::Uuid::new_v4().to_string();
    };
    let h = hex::encode(Sha256::digest(sid.as_bytes()));
    let nibble = u8::from_str_radix(&h[16..17], 16).unwrap_or(0);
    let variant = format!("{:x}", (nibble & 0x3) | 0x8);
    format!(
        "{}-{}-4{}-{}{}-{}",
        &h[0..8],
        &h[8..12],
        &h[13..16],
        variant,
        &h[17..20],
        &h[20..32]
    )
}

/// Apply CommandCode CLI headers (`commandcode.js` + `commandCodeHeaders.js`).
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
    headers.insert("x-project-slug".into(), COMMAND_CODE_PROJECT_SLUG.clone());
    let sid = body
        .get("threadId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| {
            let raw = resolve_session_id(SessionOpts {
                headers: Some(&credentials.raw_headers),
                body: Some(body),
                connection_id: credentials.connection_id.as_deref(),
                workspace_id: None,
                scope: "commandcode",
            });
            to_command_code_session_uuid(Some(&raw))
        });
    headers.insert("x-session-id".into(), sid);
    headers
        .entry("User-Agent".into())
        .or_insert_with(|| "cli".into());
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

/// True when header must never be sent to Google AI Plan (`FORBIDDEN_HEADERS` in `google-ai-plan.js`).
pub fn is_google_ai_plan_forbidden_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "x-goog-api-key" | "x-goog-user-project" | "dpop" | "authorization"
    )
}

fn gaip_media_content(mime: Option<&str>, key: &str, val: &str) -> Value {
    let mime_type = mime
        .filter(|s| !s.is_empty())
        .unwrap_or("application/octet-stream");
    let kind = mime_type.split('/').next().unwrap_or("");
    let mtype = if matches!(kind, "image" | "audio" | "video") {
        kind
    } else {
        "document"
    };
    let mut m = Map::new();
    m.insert("type".into(), json!(mtype));
    m.insert("mime_type".into(), json!(mime_type));
    m.insert(key.into(), json!(val));
    Value::Object(m)
}

fn gaip_function_result_value(resp: &Value) -> String {
    let mut cur = resp;
    while let Some(obj) = cur.as_object() {
        if obj.len() == 1 {
            if let Some(inner) = obj.get("result") {
                cur = inner;
                continue;
            }
        }
        break;
    }
    match cur {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

/// Convert Gemini `generateContent` body into Google AI Plan Interactions API body (`google-ai-plan.js`).
pub fn transform_google_ai_plan_body(model: &str, body: &Value, stream: bool) -> Value {
    let req = body
        .get("request")
        .filter(|v| v.is_object())
        .unwrap_or(body);
    let mut input: Vec<Value> = Vec::new();
    let mut call_seq: usize = 0;
    let mut unanswered_by_name: HashMap<String, Vec<String>> = HashMap::new();

    if let Some(contents) = req.get("contents").and_then(Value::as_array) {
        for c in contents {
            let role = c.get("role").and_then(Value::as_str).unwrap_or("user");
            let parts = c
                .get("parts")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if role == "model" {
                for p in parts {
                    if let Some(fc) = p.get("functionCall") {
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                        call_seq += 1;
                        let id = fc
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .unwrap_or_else(|| format!("call_{call_seq}"));
                        if fc.get("id").and_then(Value::as_str).is_none() {
                            unanswered_by_name
                                .entry(name.to_string())
                                .or_default()
                                .push(id.clone());
                        }
                        let mut step = json!({
                            "type": "function_call",
                            "id": id,
                            "name": name,
                            "arguments": fc.get("args").cloned().unwrap_or_else(|| json!({})),
                        });
                        if let Some(sig) = p
                            .get("thoughtSignature")
                            .or_else(|| p.get("thought_signature"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if let Some(so) = step.as_object_mut() {
                                so.insert("signature".into(), json!(sig));
                            }
                        }
                        input.push(step);
                    } else if let Some(t) = p
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        if p.get("thought").and_then(Value::as_bool) == Some(true) {
                            continue;
                        }
                        let appended = input
                            .last_mut()
                            .filter(|last| {
                                last.get("type").and_then(Value::as_str) == Some("model_output")
                            })
                            .and_then(|last| last.get_mut("content").and_then(Value::as_array_mut))
                            .map(|arr| {
                                arr.push(json!({ "type": "text", "text": t }));
                            })
                            .is_some();
                        if !appended {
                            input.push(json!({
                                "type": "model_output",
                                "content": [{ "type": "text", "text": t }],
                            }));
                        }
                    }
                }
            } else {
                let mut user_content: Vec<Value> = Vec::new();
                for p in parts {
                    if let Some(fr) = p.get("functionResponse") {
                        if !user_content.is_empty() {
                            input.push(json!({
                                "type": "user_input",
                                "content": std::mem::take(&mut user_content),
                            }));
                        }
                        let name = fr.get("name").and_then(Value::as_str).unwrap_or("");
                        let cid = fr
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| {
                                unanswered_by_name.get_mut(name).and_then(|q| {
                                    if q.is_empty() {
                                        None
                                    } else {
                                        Some(q.remove(0))
                                    }
                                })
                            })
                            .unwrap_or_else(|| {
                                call_seq += 1;
                                format!("call_{call_seq}")
                            });
                        let res_str = fr
                            .get("response")
                            .map(gaip_function_result_value)
                            .unwrap_or_default();
                        input.push(json!({
                            "type": "function_result",
                            "call_id": cid,
                            "name": name,
                            "result": res_str,
                            "is_error": false,
                        }));
                        continue;
                    }
                    if let Some(inline) = p.get("inlineData").or_else(|| p.get("inline_data")) {
                        if let Some(data) = inline.get("data").and_then(Value::as_str) {
                            let mime = inline
                                .get("mimeType")
                                .or_else(|| inline.get("mime_type"))
                                .and_then(Value::as_str);
                            user_content.push(gaip_media_content(mime, "data", data));
                            continue;
                        }
                    }
                    if let Some(file) = p.get("fileData").or_else(|| p.get("file_data")) {
                        if let Some(uri) = file
                            .get("fileUri")
                            .or_else(|| file.get("file_uri"))
                            .and_then(Value::as_str)
                        {
                            let mime = file
                                .get("mimeType")
                                .or_else(|| file.get("mime_type"))
                                .and_then(Value::as_str);
                            user_content.push(gaip_media_content(mime, "uri", uri));
                            continue;
                        }
                    }
                    if let Some(t) = p
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        user_content.push(json!({ "type": "text", "text": t }));
                    }
                }
                if !user_content.is_empty() {
                    input.push(json!({
                        "type": "user_input",
                        "content": user_content,
                    }));
                }
            }
        }
    }

    let mut tools_out = Vec::new();
    if let Some(tools) = req.get("tools").and_then(Value::as_array) {
        for tool in tools {
            if let Some(decls) = tool.get("functionDeclarations").and_then(Value::as_array) {
                for f in decls {
                    if let Some(name) = f.get("name").and_then(Value::as_str) {
                        tools_out.push(json!({
                            "type": "function",
                            "name": name,
                            "description": f.get("description").and_then(Value::as_str).unwrap_or(""),
                            "parameters": f
                                .get("parameters")
                                .or_else(|| f.get("parametersJsonSchema"))
                                .cloned()
                                .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                        }));
                    }
                }
            }
        }
    }

    let mut gen_cfg = Map::new();
    if let Some(gc) = req.get("generationConfig").and_then(Value::as_object) {
        if let Some(tc) = gc.get("thinkingConfig").and_then(Value::as_object) {
            if let Some(lvl) = tc
                .get("thinkingLevel")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                gen_cfg.insert("thinking_level".into(), json!(lvl.to_ascii_lowercase()));
                if tc.get("includeThoughts").and_then(Value::as_bool) != Some(false) {
                    gen_cfg.insert("thinking_summaries".into(), json!("auto"));
                }
            }
        }
        if let Some(mot) = gc.get("maxOutputTokens").filter(|v| v.is_number()) {
            gen_cfg.insert("max_output_tokens".into(), mot.clone());
        }
        if let Some(temp) = gc.get("temperature").filter(|v| v.is_number()) {
            gen_cfg.insert("temperature".into(), temp.clone());
        }
        if let Some(tp) = gc.get("topP").filter(|v| v.is_number()) {
            gen_cfg.insert("top_p".into(), tp.clone());
        }
        if let Some(ss) = gc
            .get("stopSequences")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            gen_cfg.insert("stop_sequences".into(), Value::Array(ss.clone()));
        }
    }
    if !tools_out.is_empty() {
        if let Some(fcc) = req
            .get("toolConfig")
            .and_then(|tc| tc.get("functionCallingConfig"))
            .and_then(Value::as_object)
        {
            let mode = fcc
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if mode == "any" {
                if let Some(allowed) = fcc
                    .get("allowedFunctionNames")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    gen_cfg.insert(
                        "tool_choice".into(),
                        json!({ "allowed_tools": { "mode": "any", "tools": allowed } }),
                    );
                } else {
                    gen_cfg.insert("tool_choice".into(), json!("any"));
                }
            } else if mode == "none" {
                gen_cfg.insert("tool_choice".into(), json!("none"));
            }
        }
    }

    let clean_model = model.strip_prefix("models/").unwrap_or(model);
    let mut out = Map::new();
    out.insert("model".into(), json!(clean_model));
    out.insert("store".into(), Value::Bool(false));
    out.insert("stream".into(), Value::Bool(stream));
    if let Some(sys) = req
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)
    {
        let text = sys
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            out.insert("system_instruction".into(), json!(text));
        }
    }
    if !tools_out.is_empty() {
        out.insert("tools".into(), Value::Array(tools_out));
    }
    if !gen_cfg.is_empty() {
        out.insert("generation_config".into(), Value::Object(gen_cfg));
    }
    out.insert("input".into(), Value::Array(input));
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
            let url = "https://auth.openai.com/api/accounts/oauth/token";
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

    #[test]
    fn parity_provider_transforms_and_error_parsers() {
        // CodeBuddy 6004 reset timestamp + Intl hoisting
        let cb_err = parse_codebuddy_error(
            r#"{"code":6004,"msg":"超出频率限制，请于 2026-12-20 15:30:00 UTC+8 后重试"}"#,
        )
        .unwrap();
        assert_eq!(cb_err.0, 429);
        assert!(cb_err.2.is_some());

        let mut intl = json!({
            "messages": [
                { "role": "developer", "content": "You are Claude Code." },
                { "role": "user", "content": "hi" }
            ]
        });
        transform_codebuddy_intl_request(&mut intl);
        assert_eq!(intl["messages"][0]["role"], json!("system"));
        assert_eq!(
            intl["messages"][0]["content"],
            json!(CODEBUDDY_NEUTRAL_PROMPT)
        );
        assert_eq!(
            intl["messages"][1]["content"],
            json!([{ "type": "text", "text": "hi" }])
        );

        // Antigravity prompt rewrites, default identity, requestType strip, quota reset extraction
        let ag_creds = Credentials {
            project_id: Some("proj-1".into()),
            ..Default::default()
        };
        let ag = transform_antigravity_request(
            "claude-sonnet-4-5",
            json!({
                "requestType": "agent",
                "request": {
                    "systemInstruction": { "parts": [{ "text": "You are Claude Code.\nHelp me." }] },
                    "contents": [{ "role": "user", "parts": [{ "text": "<total_tokens>100</total_tokens>" }, { "functionResponse": { "name": "f", "response": {} } }] }],
                    "generationConfig": { "maxOutputTokens": 99999 }
                }
            }),
            true,
            &ag_creds,
        );
        assert!(ag.get("requestType").is_none());
        assert_eq!(ag["userAgent"], json!("antigravity"));
        assert!(ag["request"]["systemInstruction"]["parts"][0]["text"]
            .as_str()
            .unwrap()
            .contains("You are Antigravity"));
        assert_eq!(
            ag["request"]["generationConfig"]["maxOutputTokens"],
            json!(64_000)
        );
        assert!(ag["request"]["contents"][0]["parts"][0]
            .get("functionResponse")
            .is_some());
        assert_eq!(
            ag["request"]["contents"][0]["parts"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let ag_reset =
            extract_antigravity_reset_ms(r#"{"error":{"details":[{"retryDelay":"12.5s"}]}}"#);
        assert!(ag_reset.is_some());

        // Codex transform: effort suffix strip, default instructions, service_tier fast->priority, chatgptAccountId header
        let mut cx_creds = Credentials::default();
        cx_creds
            .provider_specific_data
            .insert("chatgptAccountId".into(), json!("acct-42"));
        let mut cx_body = json!({
            "model": "gpt-5.3-codex-high",
            "input": "hello",
            "service_tier": "fast",
            "temperature": 0.5
        });
        let (sid, lite) = transform_codex_request("gpt-5.3-codex-high", &mut cx_body, &cx_creds);
        assert!(!lite);
        assert_eq!(cx_body["model"], json!("gpt-5.3-codex"));
        assert_eq!(cx_body["reasoning"]["effort"], json!("high"));
        assert_eq!(cx_body["service_tier"], json!("priority"));
        assert!(cx_body.get("temperature").is_none());
        assert!(cx_body["instructions"].as_str().unwrap().contains("Codex"));
        let mut cx_h = IndexMap::new();
        apply_codex_headers(&mut cx_h, &cx_creds, &sid, lite);
        assert_eq!(
            cx_h.get("ChatGPT-Account-ID").map(String::as_str),
            Some("acct-42")
        );

        // ChatGPT request preparation: client tools moved to additional_tools, system -> developer
        let cg = prepare_chatgpt_request(
            "gpt-5",
            json!({
                "input": [{ "role": "system", "content": "sys" }],
                "tools": [{ "type": "function", "name": "f" }, { "type": "web_search" }],
                "temperature": 0.7
            }),
        )
        .unwrap();
        assert!(cg.get("temperature").is_none());
        assert_eq!(cg["input"][0]["type"], json!("additional_tools"));
        assert_eq!(cg["input"][1]["role"], json!("developer"));
        assert_eq!(cg["tools"].as_array().unwrap().len(), 1);

        // Kimchi strips Anthropic reasoning fields & long reasoning_content
        let mut km = json!({
            "system": "Be concise",
            "reasoning_effort": "high",
            "messages": [
                { "role": "assistant", "content": "ok", "reasoning_content": "very long reasoning trace" }
            ]
        });
        transform_kimchi_request("claude-sonnet-4", &mut km);
        assert!(km.get("reasoning_effort").is_none());
        assert_eq!(km["messages"][0]["role"], json!("system"));
        assert!(km["messages"][1].get("reasoning_content").is_none());

        // Kiro URL ordering puts q.* first and regionalizes
        let mut kiro_creds = Credentials::default();
        kiro_creds
            .provider_specific_data
            .insert("region".into(), json!("eu-central-1"));
        let ordered = ordered_kiro_base_urls(
            &[
                "https://runtime.us-east-1.kiro.dev/generateAssistantResponse".into(),
                "https://codewhisperer.us-east-1.amazonaws.com/generateAssistantResponse".into(),
                "https://q.us-east-1.amazonaws.com/generateAssistantResponse".into(),
            ],
            &kiro_creds,
        );
        assert!(ordered[0].starts_with("https://q.eu-central-1.amazonaws.com"));
        assert!(ordered[2].contains("kiro.dev"));
    }
}

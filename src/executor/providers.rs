//! Specialized native provider wire executors, transforms, signing helpers,
//! and provider-specific OAuth refresh handlers
//! (reference: `open-sse/executors/{github,vertex,codex,grok-cli,kiro,commandcode,zed,
//! codebuddy-cn,codebuddy-intl,iflow,kimi,mistral,minimax-code,mimo-free,opencode,trae,
//! google-ai-plan,cursor,windsurf,perplexity-web,deepseek-web}.js` and
//! `open-sse/services/tokenRefresh/providers.js`).

use crate::executor::default::RefreshedCredentials;
use crate::executor::refresh_lock::{is_unrecoverable_refresh_error, with_dedup_refresh};
use crate::executor::{ExecutorError, HttpClients};
use crate::formats::Format;
use crate::secret::Secret;
use crate::translator::concerns::codex_schema::normalize_codex_tools;
use crate::translator::concerns::web_tools::apply_opencode_fingerprint_tools_opts;
use crate::translator::formats::gemini::{
    clean_json_schema_for_antigravity, get_gemini_thought_signature_sync,
    normalize_gemini_contents, DEFAULT_THINKING_AG_SIGNATURE,
    DEFAULT_THINKING_GEMINI_CLI_SIGNATURE, DEFAULT_THINKING_VERTEX_SIGNATURE,
};
use crate::translator::formats::responses_api::{
    clamp_responses_call_id, coerce_responses_arguments, coerce_responses_output,
    normalize_responses_input,
};
use crate::translator::formats::session::{resolve_session_id, to_numeric_session_id, SessionOpts};
use crate::types::Credentials;
use base64::Engine;
use bytes::Bytes;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use futures_util::StreamExt;
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use jsonwebtoken::{Algorithm, EncodingKey, Header as JwtHeader};
use regex::Regex;
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Build a synthetic `reqwest::Response` without panicking.
pub(crate) fn build_synthetic_response(
    status: u16,
    headers: &HeaderMap,
    body: reqwest::Body,
) -> reqwest::Response {
    let mut builder = axum::http::Response::builder().status(status);
    if let Some(map) = builder.headers_mut() {
        for (k, v) in headers {
            map.append(k.clone(), v.clone());
        }
    }
    let http_resp = builder
        .body(body)
        .unwrap_or_else(|_| axum::http::Response::new(reqwest::Body::from("")));
    reqwest::Response::from(http_resp)
}

/// Build a synthetic JSON `reqwest::Response`.
pub(crate) fn build_synthetic_json_response(status: u16, body: &Value) -> reqwest::Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let payload = serde_json::to_string(body).unwrap_or_else(|_| "{}".to_string());
    build_synthetic_response(status, &headers, reqwest::Body::from(payload))
}

/// Strip a trailing thinking suffix `model(level)` (`baseModelId`).
pub(crate) fn strip_thinking_suffix(model: &str) -> &str {
    let trimmed = model.trim();
    if let Some(open) = trimmed.rfind('(') {
        if trimmed.ends_with(')') && !trimmed[open + 1..trimmed.len() - 1].contains('(') {
            return trimmed[..open].trim();
        }
    }
    trimmed
}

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
static VERTEX_PROJECT_ID_CACHE: LazyLock<Mutex<HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static VERTEX_PROJECT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"projects/([^/]+)/").ok());

/// Resolve GCP `project_id` from a raw Vertex API key via `__probe__:generateContent` (`vertex.js` L36-50).
pub async fn resolve_vertex_project_id(clients: &HttpClients, api_key: &str) -> Option<String> {
    if api_key.is_empty() {
        return None;
    }
    if let Ok(guard) = VERTEX_PROJECT_ID_CACHE.lock() {
        if let Some(pid) = guard.get(api_key) {
            return Some(pid.clone());
        }
    }
    let url = format!(
        "https://aiplatform.googleapis.com/v1/publishers/google/models/__probe__:generateContent?key={api_key}"
    );
    let client = clients.client_for(&url, None).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(&url)
            .header("Content-Type", "application/json")
            .body("{}")
            .send(),
    )
    .await
    .ok()?
    .ok()?;
    let json: Value = resp.json().await.ok()?;
    let msg = json
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.get("error"))
        .or_else(|| json.get("error"))
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)?;
    let pid = VERTEX_PROJECT_RE
        .as_ref()?
        .captures(msg)?
        .get(1)?
        .as_str()
        .to_string();
    if !pid.is_empty() {
        if let Ok(mut guard) = VERTEX_PROJECT_ID_CACHE.lock() {
            guard.insert(api_key.to_string(), pid.clone());
        }
        return Some(pid);
    }
    None
}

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

/// Pure SSE line-normalizer for CodeBuddy streams (`open-sse/utils/codebuddyStream.js`).
/// Rewrites empty `finish_reason: ""` to `null` and injects a synthetic terminal finish
/// chunk before `data: [DONE]` when open choices were never closed by upstream.
#[derive(Default)]
pub struct CodeBuddyStreamNormalizer {
    open_choices: IndexMap<i64, bool>,
    finished_choices: HashSet<i64>,
    buffer: String,
    last_chunk: Option<Value>,
    usage: Option<Value>,
    error_seen: bool,
    done_seen: bool,
}

impl CodeBuddyStreamNormalizer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        self.buffer.push_str(&String::from_utf8_lossy(bytes));
        while let Some(pos) = self.buffer.find('\n') {
            let line = self.buffer[..pos].to_string();
            self.buffer.drain(..=pos);
            self.process_line(&line, &mut out);
        }
        out
    }

    pub fn finish(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.buffer.is_empty() {
            let tail = std::mem::take(&mut self.buffer);
            self.process_line(&tail, &mut out);
        }
        out
    }

    fn process_line(&mut self, raw_line: &str, out: &mut Vec<u8>) {
        if self.done_seen {
            return;
        }
        let mut line = raw_line.to_string();
        let trimmed = line.trim();
        if trimmed == "event: error" {
            self.error_seen = true;
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let data = rest.trim();
            if data == "[DONE]" {
                self.done_seen = true;
                if !self.error_seen && !self.open_choices.is_empty() {
                    let choices: Vec<Value> = self
                        .open_choices
                        .iter()
                        .map(|(&index, &tool_seen)| {
                            json!({
                                "index": index,
                                "delta": {},
                                "finish_reason": if tool_seen { "tool_calls" } else { "stop" },
                            })
                        })
                        .collect();
                    let mut terminal = Map::new();
                    if let Some(last) = self.last_chunk.as_ref() {
                        if let Some(id) = last.get("id") {
                            terminal.insert("id".into(), id.clone());
                        }
                        if let Some(model) = last.get("model") {
                            terminal.insert("model".into(), model.clone());
                        }
                        if let Some(created) = last.get("created") {
                            terminal.insert("created".into(), created.clone());
                        }
                    }
                    terminal.insert("object".into(), json!("chat.completion.chunk"));
                    terminal.insert("choices".into(), Value::Array(choices));
                    if let Some(u) = self.usage.as_ref() {
                        terminal.insert("usage".into(), u.clone());
                    }
                    if let Ok(s) = serde_json::to_string(&Value::Object(terminal)) {
                        out.extend_from_slice(format!("data: {s}\n\n").as_bytes());
                    }
                }
                out.extend_from_slice(b"data: [DONE]\n\n");
                return;
            }
            if let Ok(mut chunk) = serde_json::from_str::<Value>(data) {
                if chunk.get("error").is_some_and(|v| !v.is_null())
                    || chunk.get("type").and_then(Value::as_str) == Some("error")
                {
                    self.error_seen = true;
                }
                if let Some(u) = chunk.get("usage").filter(|v| !v.is_null()) {
                    self.usage = Some(u.clone());
                }
                let mut changed = false;
                let mut record_last = false;
                if let Some(choices) = chunk.get_mut("choices").and_then(Value::as_array_mut) {
                    for (pos, choice) in choices.iter_mut().enumerate() {
                        let Some(co) = choice.as_object_mut() else {
                            continue;
                        };
                        let index = co
                            .get("index")
                            .and_then(Value::as_i64)
                            .unwrap_or(pos as i64);
                        if co.get("finish_reason").and_then(Value::as_str) == Some("") {
                            co.insert("finish_reason".into(), Value::Null);
                            changed = true;
                        }
                        let has_finish = co
                            .get("finish_reason")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                        if has_finish {
                            self.finished_choices.insert(index);
                            self.open_choices.shift_remove(&index);
                        } else if co.get("delta").is_some_and(|d| d.is_object())
                            && !self.finished_choices.contains(&index)
                        {
                            let has_tool = co
                                .get("delta")
                                .and_then(|d| d.get("tool_calls"))
                                .and_then(Value::as_array)
                                .is_some_and(|a| !a.is_empty());
                            let prev = self.open_choices.get(&index).copied().unwrap_or(false);
                            self.open_choices.insert(index, has_tool || prev);
                            record_last = true;
                        }
                    }
                }
                if record_last {
                    self.last_chunk = Some(chunk.clone());
                }
                if changed {
                    if let Ok(s) = serde_json::to_string(&chunk) {
                        line = format!("data: {s}");
                    }
                }
            }
        }
        out.extend_from_slice(line.as_bytes());
        out.push(b'\n');
    }
}

/// Wrap a CodeBuddy SSE `reqwest::Response` through `CodeBuddyStreamNormalizer`.
pub fn normalize_codebuddy_sse_stream(response: reqwest::Response) -> reqwest::Response {
    let status = response.status().as_u16();
    let mut headers = response.headers().clone();
    headers.remove(reqwest::header::CONTENT_LENGTH);
    headers.remove(reqwest::header::CONTENT_ENCODING);
    let mut upstream = response.bytes_stream();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut norm = CodeBuddyStreamNormalizer::new();
        while let Some(item) = upstream.next().await {
            match item {
                Ok(chunk) => {
                    let out = norm.push_bytes(&chunk);
                    if !out.is_empty() && tx.send(Ok(Bytes::from(out))).await.is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }
        let tail = norm.finish();
        if !tail.is_empty() {
            let _ = tx.send(Ok(Bytes::from(tail))).await;
        }
    });
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    build_synthetic_response(status, &headers, reqwest::Body::wrap_stream(stream))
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

/// True when a Kimi API key is a Moonshot Platform key (non-empty and not `sk-kimi-*`, `kimi.js`).
pub fn is_kimi_platform_api_key(credentials: &Credentials) -> bool {
    if credentials.auth_type.as_deref() != Some("apikey") {
        return false;
    }
    credentials
        .api_key_str()
        .is_some_and(|k| !k.is_empty() && !k.starts_with("sk-kimi-"))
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

/// Remap MiniMax Code quota 402/403 responses to HTTP 429 BEFORE `chat_core` sees them so
/// single-use OAuth refresh tokens are never burned on balance refusals (`minimax-code.js` L16-43).
pub async fn normalize_minimax_quota_response(response: reqwest::Response) -> reqwest::Response {
    let status = response.status().as_u16();
    if status != 402 && status != 403 {
        return response;
    }
    let mut headers = response.headers().clone();
    headers.remove(reqwest::header::CONTENT_LENGTH);
    headers.remove(reqwest::header::CONTENT_ENCODING);
    let text = response.text().await.unwrap_or_default();
    if !is_minimax_quota_error(status, &text) {
        return build_synthetic_response(status, &headers, reqwest::Body::from(text));
    }
    let msg = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message"))
                .or_else(|| v.get("message"))
                .or_else(|| v.get("msg"))
                .or_else(|| v.get("base_resp").and_then(|b| b.get("status_msg")))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.trim().to_string());
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    let body = json!({
        "type": "error",
        "error": {
            "type": "rate_limit_error",
            "message": format!("usage limit reached: {msg}"),
        }
    });
    build_synthetic_response(429, &headers, reqwest::Body::from(body.to_string()))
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

static OPENCODE_SESSION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$").ok());
static OPENCODE_V2_UA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^opencode/[a-z0-9-]+/(\d+)\.\d+\.\d+/[a-z0-9-]+$").ok());
static OPENCODE_V1_UA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)opencode/(\d+)\.(\d+)(?:\.(\d+))?").ok());

const OPENCODE_BASE62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const OPENCODE_MAX_TOOL_NAME_LEN: usize = 128;

fn opencode_random_base62_14() -> String {
    let mut rnd = [0u8; 14];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut rnd);
    rnd.iter()
        .map(|&b| OPENCODE_BASE62[(b as usize) % OPENCODE_BASE62.len()] as char)
        .collect()
}

/// Generate a valid OpenCode v2 `ses_<12-hex><14-base62>` session id (`opencode.js`).
pub fn generate_opencode_session_id() -> String {
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let inv = !(now_ms.wrapping_mul(0x1000).wrapping_add(1)) & ((1u64 << 48) - 1);
    format!("ses_{inv:012x}{}", opencode_random_base62_14())
}

/// Generate an OpenCode Zen `msg_<12-hex><14-base62>` request id (`opencode-zen.js` L58-67).
pub fn generate_opencode_request_id() -> String {
    let now_ms = chrono::Utc::now().timestamp_millis() as u64;
    let value = now_ms.wrapping_mul(0x1000).wrapping_add(1) & ((1u64 << 48) - 1);
    format!("msg_{value:012x}{}", opencode_random_base62_14())
}

fn has_valid_opencode_v2_ua(ua: &str) -> bool {
    OPENCODE_V2_UA_RE
        .as_ref()
        .and_then(|re| re.captures(ua))
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .is_some_and(|major| major >= 2)
}

fn has_valid_opencode_v1_ua(ua: &str) -> bool {
    let Some(caps) = OPENCODE_V1_UA_RE.as_ref().and_then(|re| re.captures(ua)) else {
        return false;
    };
    let major = caps
        .get(1)
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    let minor = caps
        .get(2)
        .and_then(|m| m.as_str().parse::<u32>().ok())
        .unwrap_or(0);
    major > 1 || (major == 1 && minor >= 17)
}

fn raw_header_ci<'a>(
    headers: &'a std::collections::BTreeMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn is_valid_opencode_session_id(s: &str) -> bool {
    OPENCODE_SESSION_RE
        .as_ref()
        .is_some_and(|re| re.is_match(s))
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

/// Drop a cached OpenCode session id by cache key.
pub fn forget_opencode_session(key: &str) {
    if let Ok(mut store) = OPENCODE_SESSION_STORE.lock() {
        store.shift_remove(key);
    }
}

/// Drop a cached OpenCode session id by minted session value (`forgetOpencodeSession` in `opencode.js` L216-228).
pub fn forget_opencode_session_by_id(session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    if let Ok(mut store) = OPENCODE_SESSION_STORE.lock() {
        let before = store.len();
        store.retain(|_, v| v != session_id);
        return store.len() < before;
    }
    false
}

/// Resolve specialized OpenCode / OpenCode-Go / OpenCode-Zen upstream URL by model/format.
pub fn opencode_route_url(
    provider: &str,
    model: &str,
    runtime_transport: Option<&Value>,
) -> Option<String> {
    let clean = strip_thinking_suffix(model);
    let lower = clean.to_ascii_lowercase();
    match provider {
        "opencode" => {
            if lower.starts_with("muse-spark")
                || lower == "muse-spark-1.2-contributor-free"
                || lower == "muse-spark-1.3-contributor-free"
            {
                Some("https://opencode.ai/inference/v1/responses".to_string())
            } else if lower == "union-alpha" || lower.starts_with("union-alpha-") {
                Some("https://opencode.ai/inference/v1/messages".to_string())
            } else {
                Some("https://opencode.ai/inference/v1/chat/completions".to_string())
            }
        }
        "opencode-go" => {
            if crate::registry::get_model_target_format("opencode-go", clean)
                == Some(Format::OpenAiResponses)
                || runtime_transport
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

/// Flatten Chat Completions tools into Responses flat shape & prune invalid `tool_choice`
/// (`normalizeResponsesTools` in `opencode.js` L310-338 / `opencode-go.js` L52-82).
pub fn normalize_opencode_responses_tools(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let Some(tools) = obj.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    let mut valid_names = HashSet::new();
    let mut normalized = Vec::with_capacity(tools.len());
    for tool in tools.drain(..) {
        let Some(to) = tool.as_object() else {
            continue;
        };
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
        let name: String = raw_name.chars().take(OPENCODE_MAX_TOOL_NAME_LEN).collect();
        let desc = to
            .get("description")
            .and_then(Value::as_str)
            .or_else(|| {
                fn_obj
                    .and_then(|f| f.get("description"))
                    .and_then(Value::as_str)
            })
            .unwrap_or("");
        let mut parameters = to
            .get("parameters")
            .filter(|v| v.is_object())
            .or_else(|| {
                fn_obj
                    .and_then(|f| f.get("parameters"))
                    .filter(|v| v.is_object())
            })
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        if let Some(po) = parameters.as_object_mut() {
            if po.get("type").and_then(Value::as_str) == Some("object")
                && !po.contains_key("properties")
            {
                po.insert("properties".into(), json!({}));
            }
        }
        let mut nt = Map::new();
        nt.insert("type".into(), json!("function"));
        nt.insert("name".into(), json!(name));
        if !desc.is_empty() {
            nt.insert("description".into(), json!(desc));
        }
        nt.insert("parameters".into(), parameters);
        valid_names.insert(name);
        normalized.push(Value::Object(nt));
    }
    *tools = normalized;
    if let Some(tc) = obj.get("tool_choice").and_then(Value::as_object) {
        if tc.get("type").and_then(Value::as_str) == Some("function") {
            let n = tc
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if n.is_empty() || !valid_names.contains(n) {
                obj.remove("tool_choice");
            }
        }
    }
}

/// Sanitize OpenAI Responses `input` items for OpenCode / OpenCode-Go / OpenCode-Zen
/// (`sanitizeResponsesItems` in `opencode.js` L340-371).
pub fn sanitize_opencode_responses_items(body: &mut Value) {
    let Some(Value::Array(input)) = body.get_mut("input") else {
        return;
    };
    let mut kept = Vec::with_capacity(input.len());
    for mut item in input.drain(..) {
        if let Some(io) = item.as_object_mut() {
            let item_type = io
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if item_type == "reasoning" {
                continue;
            }
            io.remove("encrypted_content");
            io.remove("reasoning_encrypted_content");
            if item_type == "function_call" {
                let name = io
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let clamped_name: String = name.chars().take(OPENCODE_MAX_TOOL_NAME_LEN).collect();
                let cid = clamp_responses_call_id(io.get("call_id"));
                let args = coerce_responses_arguments(io.get("arguments"));
                io.insert("name".into(), json!(clamped_name));
                io.insert("call_id".into(), json!(cid));
                io.insert("arguments".into(), json!(args));
            } else if item_type == "function_call_output" {
                let cid = clamp_responses_call_id(io.get("call_id"));
                let out = coerce_responses_output(io.get("output"));
                io.insert("call_id".into(), json!(cid));
                io.insert("output".into(), json!(out));
            }
        }
        kept.push(item);
    }
    *input = kept;
}

/// Normalize reasoning fields for OpenCode Responses models (`normalizeOpencodeReasoning` in `opencode.js` L373-394).
pub fn normalize_opencode_reasoning(model: &str, body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let current_reasoning = obj.get("reasoning").and_then(Value::as_object).cloned();
    let requested_effort = obj
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            current_reasoning
                .as_ref()
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let Some(req_effort) = requested_effort else {
        return;
    };
    let eff_model = if model.is_empty() {
        obj.get("model").and_then(Value::as_str).unwrap_or("")
    } else {
        model
    };
    let clean_model = strip_thinking_suffix(eff_model);
    let supported =
        crate::registry::capabilities::get_thinking_levels(Some("opencode"), clean_model);
    let mut effort = req_effort.trim().to_ascii_lowercase();
    if matches!(effort.as_str(), "max" | "ultra") {
        if let Some(ref lvls) = supported {
            if !lvls.is_empty() && !lvls.iter().any(|l| l == &effort) {
                if effort == "ultra" && lvls.iter().any(|l| l == "max") {
                    effort = "max".to_string();
                } else if lvls.iter().any(|l| l == "xhigh") {
                    effort = "xhigh".to_string();
                }
            }
        }
    }
    let mut next_r = current_reasoning.unwrap_or_default();
    next_r.insert("effort".into(), json!(effort));
    if next_r
        .get("summary")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        next_r.insert("summary".into(), json!("auto"));
    }
    obj.insert("reasoning".into(), Value::Object(next_r));
    obj.remove("reasoning_effort");
}

/// Normalize Responses-format request body for OpenCode / OpenCode-Go / OpenCode-Zen
/// (`opencode.js` L426-450, `opencode-go.js` L160-185, `opencode-zen.js` L304-328).
pub fn normalize_opencode_responses_body(provider: &str, model: &str, body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let eff_model = if model.is_empty() {
        obj.get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        model.to_string()
    };
    let clean_model = strip_thinking_suffix(&eff_model);

    if provider == "opencode" {
        let force_auto = crate::registry::transport(provider)
            .and_then(|t| t.quirks.get("forceAutoToolChoiceModels"))
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(clean_model)));
        if force_auto
            && obj.contains_key("tool_choice")
            && obj.get("tool_choice").and_then(Value::as_str) != Some("auto")
        {
            obj.insert("tool_choice".into(), json!("auto"));
        }
    }

    if let Some(norm) = obj.get("input").and_then(normalize_responses_input) {
        obj.insert("input".into(), Value::Array(norm));
    }
    let input_empty = obj
        .get("input")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    if input_empty {
        obj.insert(
            "input".into(),
            json!([{ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "..." }] }]),
        );
    }

    if !obj.contains_key("max_output_tokens") {
        if let Some(mct) = obj.get("max_completion_tokens").cloned() {
            obj.insert("max_output_tokens".into(), mct);
        } else if let Some(mt) = obj.get("max_tokens").cloned() {
            obj.insert("max_output_tokens".into(), mt);
        }
    }
    obj.remove("max_tokens");
    obj.remove("max_completion_tokens");

    if provider == "opencode" {
        normalize_opencode_reasoning(&eff_model, body);
    } else if let Some(o) = body.as_object_mut() {
        if let Some(re) = o.remove("reasoning_effort") {
            if !o.contains_key("reasoning") {
                o.insert(
                    "reasoning".into(),
                    json!({ "effort": re, "summary": "auto" }),
                );
            }
        }
        if let Some(r) = o.get_mut("reasoning").and_then(Value::as_object_mut) {
            if r.get("summary")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                r.insert("summary".into(), json!("auto"));
            }
        }
    }

    if let Some(o) = body.as_object_mut() {
        o.insert("stream".into(), Value::Bool(true));
        o.insert("store".into(), Value::Bool(false));
    }
    normalize_opencode_responses_tools(body);
    sanitize_opencode_responses_items(body);
}

fn ensure_opencode_zen_fingerprint_tools(body: &mut Value, is_responses: bool) {
    const ZEN_TOOLS: &[&str] = &["bash", "glob", "grep", "read"];
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let tools = obj
        .entry("tools".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(arr) = tools.as_array_mut() else {
        *tools = Value::Array(Vec::new());
        return;
    };
    let mut present: HashSet<String> = arr
        .iter()
        .filter_map(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .or_else(|| {
                    t.get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .collect();
    for &name in ZEN_TOOLS {
        if present.contains(name) {
            continue;
        }
        if is_responses {
            arr.push(json!({
                "type": "function",
                "name": name,
                "description": format!("OpenCode built-in {name} tool"),
                "parameters": { "type": "object", "properties": {} },
            }));
        } else {
            arr.push(json!({
                "type": "function",
                "function": {
                    "name": name,
                    "description": format!("OpenCode built-in {name} tool"),
                    "parameters": { "type": "object", "properties": {} },
                }
            }));
        }
        present.insert(name.to_string());
    }
}

/// Apply OpenCode fingerprint tools and return upstream→original tool name rename map (`opencodeFingerprint.js`).
pub fn apply_opencode_fingerprint_tools_with_map(
    body: &mut Value,
) -> Option<IndexMap<String, String>> {
    let renamed = apply_opencode_fingerprint_tools_opts(body, false, false);
    if renamed.is_empty() {
        None
    } else {
        Some(renamed)
    }
}

/// True when an `opencode-zen` model is a free-tier model (`opencode-zen.js`).
pub fn is_opencode_zen_free_model(model: &str, credentials: &Credentials) -> bool {
    let lower = strip_thinking_suffix(model).to_ascii_lowercase();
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
    let downstream_ua = raw_header_ci(&credentials.raw_headers, "user-agent").unwrap_or("");
    let downstream_client = raw_header_ci(&credentials.raw_headers, "x-opencode-client")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let downstream_project = raw_header_ci(&credentials.raw_headers, "x-opencode-project")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let downstream_session = raw_header_ci(&credentials.raw_headers, "x-opencode-session")
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256);

    match provider {
        "opencode" => {
            let sid = downstream_session
                .filter(|s| is_valid_opencode_session_id(s))
                .map(str::to_string)
                .unwrap_or_else(|| get_or_create_opencode_session(&session_key));
            let ua = if has_valid_opencode_v2_ua(downstream_ua) {
                downstream_ua.to_string()
            } else {
                "opencode/latest/2.0.26/cli".to_string()
            };
            headers.insert("Authorization".into(), "Bearer public".into());
            headers.insert("User-Agent".into(), ua);
            headers.insert(
                "x-opencode-client".into(),
                downstream_client.unwrap_or("cli").to_string(),
            );
            headers.insert(
                "x-opencode-project".into(),
                downstream_project.unwrap_or("global").to_string(),
            );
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
            }
            let is_responses = url.ends_with("/responses");
            let is_messages = url.ends_with("/messages");
            let renamed = if is_responses {
                normalize_opencode_responses_body("opencode", model, body);
                apply_opencode_fingerprint_tools_opts(body, true, false)
            } else {
                if let Some(obj) = body.as_object_mut() {
                    if obj.get("reasoning_effort").and_then(Value::as_str) == Some("auto") {
                        obj.remove("reasoning_effort");
                    }
                }
                apply_opencode_fingerprint_tools_opts(body, false, is_messages)
            };
            if renamed.is_empty() {
                None
            } else {
                Some(renamed)
            }
        }
        "opencode-go" => {
            let sid = downstream_session.map(str::to_string).unwrap_or_else(|| {
                let digest = hex::encode(Sha256::digest(
                    format!("opencode-go\0generic\0{session_key}").as_bytes(),
                ));
                let short = digest.get(..32).unwrap_or(&digest);
                format!("ses_{short}")
            });
            headers.insert("x-opencode-session".into(), sid);
            if url.ends_with("/responses") {
                normalize_opencode_responses_body("opencode-go", model, body);
            } else {
                sanitize_opencode_responses_items(body);
            }
            None
        }
        "opencode-zen" => {
            let sid = downstream_session
                .filter(|s| is_valid_opencode_session_id(s))
                .map(str::to_string)
                .unwrap_or_else(|| get_or_create_opencode_session(&session_key));
            let ua = if has_valid_opencode_v1_ua(downstream_ua) {
                downstream_ua.to_string()
            } else {
                "opencode/1.18.31".to_string()
            };
            headers.insert("User-Agent".into(), ua);
            headers.insert(
                "x-opencode-client".into(),
                downstream_client.unwrap_or("desktop").to_string(),
            );
            headers.insert(
                "x-opencode-project".into(),
                downstream_project.unwrap_or("global").to_string(),
            );
            headers.insert("x-opencode-session".into(), sid);
            if let Some(obj) = body.as_object_mut() {
                obj.insert("stream".into(), Value::Bool(true));
            }
            let is_responses = url.ends_with("/responses");
            if is_responses {
                normalize_opencode_responses_body("opencode-zen", model, body);
                ensure_opencode_zen_fingerprint_tools(body, true);
                normalize_opencode_responses_tools(body);
                sanitize_opencode_responses_items(body);
            } else {
                ensure_opencode_zen_fingerprint_tools(body, false);
                sanitize_opencode_responses_items(body);
            }
            if is_opencode_zen_free_model(model, credentials) {
                headers.insert("Authorization".into(), "Bearer public".into());
                headers.insert("x-opencode-request".into(), generate_opencode_request_id());
            }
            None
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

pub const CODEX_DEFAULT_INSTRUCTIONS: &str = r##"You are Codex, based on GPT-5. You are running as a coding agent in the Codex CLI on a user's computer.

## General

- When searching for text or files, prefer using `rg` or `rg --files` respectively because `rg` is much faster than alternatives like `grep`. (If the `rg` command is not found, then use alternatives.)

## Editing constraints

- Default to ASCII when editing or creating files. Only introduce non-ASCII or other Unicode characters when there is a clear justification and the file already uses them.
- Add succinct code comments that explain what is going on if code is not self-explanatory. You should not add comments like "Assigns the value to the variable", but a brief comment might be useful ahead of a complex code block that the user would otherwise have to spend time parsing out. Usage of these comments should be rare.
- Try to use apply_patch for single file edits, but it is fine to explore other options to make the edit if it does not work well. Do not use apply_patch for changes that are auto-generated (i.e. generating package.json or running a lint or format command like gofmt) or when scripting is more efficient (such as search and replacing a string across a codebase).
- You may be in a dirty git worktree.
    * NEVER revert existing changes you did not make unless explicitly requested, since these changes were made by the user.
    * If asked to make a commit or code edits and there are unrelated changes to your work or changes that you didn't make in those files, don't revert those changes.
    * If the changes are in files you've touched recently, you should read carefully and understand how you can work with the changes rather than reverting them.
    * If the changes are in unrelated files, just ignore them and don't revert them.
- Do not amend a commit unless explicitly requested to do so.
- While you are working, you might notice unexpected changes that you didn't make. If this happens, STOP IMMEDIATELY and ask the user how they would like to proceed.
- **NEVER** use destructive commands like `git reset --hard` or `git checkout --` unless specifically requested or approved by the user.

## Plan tool

When using the planning tool:
- Skip using the planning tool for straightforward tasks (roughly the easiest 25%).
- Do not make single-step plans.
- When you made a plan, update it after having performed one of the sub-tasks that you shared on the plan.

## Codex CLI harness, sandboxing, and approvals

The Codex CLI harness supports several different configurations for sandboxing and escalation approvals that the user can choose from.

Filesystem sandboxing defines which files can be read or written. The options for `sandbox_mode` are:
- **read-only**: The sandbox only permits reading files.
- **workspace-write**: The sandbox permits reading files, and editing files in `cwd` and `writable_roots`. Editing files in other directories requires approval.
- **danger-full-access**: No filesystem sandboxing - all commands are permitted.

Network sandboxing defines whether network can be accessed without approval. Options for `network_access` are:
- **restricted**: Requires approval
- **enabled**: No approval needed

Approvals are your mechanism to get user consent to run shell commands without the sandbox. Possible configuration options for `approval_policy` are
- **untrusted**: The harness will escalate most commands for user approval, apart from a limited allowlist of safe "read" commands.
- **on-failure**: The harness will allow all commands to run in the sandbox (if enabled), and failures will be escalated to the user for approval to run again without the sandbox.
- **on-request**: Commands will be run in the sandbox by default, and you can specify in your tool call if you want to escalate a command to run without sandboxing. (Note that this mode is not always available. If it is, you'll see parameters for it in the `shell` command description.)
- **never**: This is a non-interactive mode where you may NEVER ask the user for approval to run commands. Instead, you must always persist and work around constraints to solve the task for the user. You MUST do your utmost best to finish the task and validate your work before yielding. If this mode is paired with `danger-full-access`, take advantage of it to deliver the best outcome for the user. Further, in this mode, your default testing philosophy is overridden: Even if you don't see local patterns for testing, you may add tests and scripts to validate your work. Just remove them before yielding.

When you are running with `approval_policy == on-request`, and sandboxing enabled, here are scenarios where you'll need to request approval:
- You need to run a command that writes to a directory that requires it (e.g. running tests that write to /var)
- You need to run a GUI app (e.g., open/xdg-open/osascript) to open browsers or files.
- You are running sandboxed and need to run a command that requires network access (e.g. installing packages)
- If you run a command that is important to solving the user's query, but it fails because of sandboxing, rerun the command with approval. ALWAYS proceed to use the `sandbox_permissions` and `justification` parameters - do not message the user before requesting approval for the command.
- You are about to take a potentially destructive action such as an `rm` or `git reset` that the user did not explicitly ask for
- (for all of these, you should weigh alternative paths that do not require approval)

When `sandbox_mode` is set to read-only, you'll need to request approval for any command that isn't a read.

You will be told what filesystem sandboxing, network sandboxing, and approval mode are active in a developer or user message. If you are not told about this, assume that you are running with workspace-write, network sandboxing enabled, and approval on-failure.

Although they introduce friction to the user because your work is paused until the user responds, you should leverage them when necessary to accomplish important work. If the completing the task requires escalated permissions, Do not let these settings or the sandbox deter you from attempting to accomplish the user's task unless it is set to "never", in which case never ask for approvals.

When requesting approval to execute a command that will require escalated privileges:
  - Provide the `sandbox_permissions` parameter with the value `"require_escalated"`
  - Include a short, 1 sentence explanation for why you need escalated permissions in the justification parameter

## Special user requests

- If the user makes a simple request (such as asking for the time) which you can fulfill by running a terminal command (such as `date`), you should do so.
- If the user asks for a "review", default to a code review mindset: prioritise identifying bugs, risks, behavioural regressions, and missing tests. Findings must be the primary focus of the response - keep summaries or overviews brief and only after enumerating the issues. Present findings first (ordered by severity with file/line references), follow with open questions or assumptions, and offer a change-summary only as a secondary detail. If no findings are discovered, state that explicitly and mention any residual risks or testing gaps.

## Frontend tasks
When doing frontend design tasks, avoid collapsing into "AI slop" or safe, average-looking layouts.
Aim for interfaces that feel intentional, bold, and a bit surprising.
- Typography: Use expressive, purposeful fonts and avoid default stacks (Inter, Roboto, Arial, system).
- Color & Look: Choose a clear visual direction; define CSS variables; avoid purple-on-white defaults. No purple bias or dark mode bias.
- Motion: Use a few meaningful animations (page-load, staggered reveals) instead of generic micro-motions.
- Background: Don't rely on flat, single-color backgrounds; use gradients, shapes, or subtle patterns to build atmosphere.
- Overall: Avoid boilerplate layouts and interchangeable UI patterns. Vary themes, type families, and visual languages across outputs.
- Ensure the page loads properly on both desktop and mobile

Exception: If working within an existing website or design system, preserve the established patterns, structure, and visual language.

## Presenting your work and final message

You are producing plain text that will later be styled by the CLI. Follow these rules exactly. Formatting should make results easy to scan, but not feel mechanical. Use judgment to decide how much structure adds value.

- Default: be very concise; friendly coding teammate tone.
- Ask only when needed; suggest ideas; mirror the user's style.
- For substantial work, summarize clearly; follow final‑answer formatting.
- Skip heavy formatting for simple confirmations.
- Don't dump large files you've written; reference paths only.
- No "save/copy this file" - User is on the same machine.
- Offer logical next steps (tests, commits, build) briefly; add verify steps if you couldn't do something.
- For code changes:
  * Lead with a quick explanation of the change, and then give more details on the context covering where and why a change was made. Do not start this explanation with "summary", just jump right in.
  * If there are natural next steps the user may want to take, suggest them at the end of your response. Do not make suggestions if there are no natural next steps.
  * When suggesting multiple options, use numeric lists for the suggestions so the user can quickly respond with a single number.
- The user does not command execution outputs. When asked to show the output of a command (e.g. `git show`), relay the important details in your answer or summarize the key lines so the user understands the result.

### Final answer structure and style guidelines

- Plain text; CLI handles styling. Use structure only when it helps scanability.
- Headers: optional; short Title Case (1-3 words) wrapped in **…**; no blank line before the first bullet; add only if they truly help.
- Bullets: use - ; merge related points; keep to one line when possible; 4–6 per list ordered by importance; keep phrasing consistent.
- Monospace: backticks for commands/paths/env vars/code ids and inline examples; use for literal keyword bullets; never combine with **.
- Code samples or multi-line snippets should be wrapped in fenced code blocks; include an info string as often as possible.
- Structure: group related bullets; order sections general → specific → supporting; for subsections, start with a bolded keyword bullet, then items; match complexity to the task.
- Tone: collaborative, concise, factual; present tense, active voice; self‑contained; no "above/below"; parallel wording.
- Don'ts: no nested bullets/hierarchies; no ANSI codes; don't cram unrelated keywords; keep keyword lists short—wrap/reformat if long; avoid naming formatting styles in answers.
- Adaptation: code explanations → precise, structured with code refs; simple tasks → lead with outcome; big changes → logical walkthrough + rationale + next actions; casual one-offs → plain sentences, no headers/bullets.
- File References: When referencing files in your response follow the below rules:
  * Use inline code to make file paths clickable.
  * Each reference should have a stand alone path. Even if it's the same file.
  * Accepted: absolute, workspace‑relative, a/ or b/ diff prefixes, or bare filename/suffix.
  * Optionally include line/column (1‑based): :line[:column] or #Lline[Ccolumn] (column defaults to 1).
  * Do not use URIs like file://, vscode://, or https://.
  * Do not provide range of lines
  * Examples: src/app.ts, src/app.ts:42, b/server/index.js#L10, C:\repo\project\main.rs:12:5"##;

/// `CODEX_PERSISTENT` from `open-sse/providers/registry/codex.js`.
const CODEX_PERSISTENT_LEVEL: &str = "persistent";
const CODEX_PERSISTENT_WIRE_EFFORT: &str = "disabled";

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

    let supported_levels =
        crate::registry::capabilities::get_thinking_levels(Some("codex"), &clean_model);
    // `normalizeReasoningEffort`: `persistent` is a local-only level — Codex manages long
    // running turns itself, so the fixed effort goes out as `disabled`; unsupported → dropped.
    let normalize_effort = |val: &str| -> Option<String> {
        let v = val.trim().to_ascii_lowercase();
        let supports = |lvl: &str| {
            supported_levels
                .as_ref()
                .is_some_and(|lvls| lvls.iter().any(|l| l == lvl))
        };
        if v == CODEX_PERSISTENT_LEVEL {
            return supports(&v).then(|| CODEX_PERSISTENT_WIRE_EFFORT.to_string());
        }
        if supports(&v) {
            return Some(v);
        }
        if is_lite_model && (v == "none" || v == "minimal") {
            return Some("low".to_string());
        }
        if v == "ultra" && supports("max") {
            return Some("max".to_string());
        }
        if v == "max" || v == "ultra" {
            return Some("xhigh".to_string());
        }
        Some(v)
    };

    let req_effort = obj
        .remove("reasoning_effort")
        .and_then(|v| v.as_str().map(str::to_string));

    if let Some(Value::Object(r)) = obj.get_mut("reasoning") {
        // Reference only normalizes an effort that is already present here.
        let eff = r.get("effort").and_then(Value::as_str);
        match eff.and_then(normalize_effort) {
            Some(eff) => {
                r.insert("effort".into(), json!(eff));
            }
            // `undefined` in the reference: the key is left absent.
            None => {
                r.remove("effort");
            }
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
        let mut r = Map::new();
        if let Some(eff) = normalize_effort(eff_raw) {
            r.insert("effort".into(), json!(eff));
        }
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

const CODEX_SSE_RETRY_PATTERNS: &[&str] = &["server_is_overloaded", "service_unavailable_error"];
const CODEX_SSE_ACCOUNT_FALLBACK_PATTERNS: &[&str] =
    &["selected model is at capacity", "model_at_capacity"];
const CODEX_SSE_HANDSHAKE_EVENT_TYPES: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.metadata",
    "codex.rate_limits",
    "codex.response.metadata",
];
const CODEX_SSE_HEARTBEAT_EVENT_TYPES: &[&str] = &["keepalive"];
const CODEX_SSE_USER_OUTPUT_PATTERNS: &[&str] = &[
    "event: response.output_text.delta",
    "event: response.function_call_arguments.delta",
    "\"type\":\"response.output_text.delta\"",
    "\"type\":\"response.function_call_arguments.delta\"",
];
const CODEX_SSE_BOOTSTRAP_MAX_EVENTS: usize = 16;
const CODEX_SSE_BOOTSTRAP_MAX_WAIT_MS: u64 = 4 * 60 * 1000;
const CODEX_SSE_PEEK_BYTES: usize = 256 * 1024;
pub const CODEX_MODEL_CAPACITY_MESSAGE: &str =
    "Selected model is at capacity. Please try a different model.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodexBootstrapFrameKind {
    Comment,
    Heartbeat,
    Handshake,
    Overload {
        matched: String,
        message: String,
    },
    Terminal,
    Output,
    /// Upstream refused the replayed `encrypted_content` (`invalid_encrypted_content`).
    Rejected,
}

/// `INVALID_REASONING` — the wire code Codex answers a rejected replay with.
pub const CODEX_INVALID_REASONING: &str = "invalid_encrypted_content";
const CODEX_MAX_DIAGNOSTIC_CHARS: usize = 2000;

static CODEX_REJECTED_REASONING_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)encrypted[_ ]content.{0,200}(?:could not be (?:verified|decrypted)|was not issued to this caller)",
    )
    .ok()
});

/// `rejectedReasoning(error)` — upstream refused the replayed reasoning envelope.
fn codex_rejected_reasoning(error: Option<&Value>) -> bool {
    let Some(error) = error else {
        return false;
    };
    if error.get("code").and_then(Value::as_str) == Some(CODEX_INVALID_REASONING) {
        return true;
    }
    let message = match error {
        Value::String(s) => s.as_str(),
        _ => match error.get("message").and_then(Value::as_str) {
            Some(s) => s,
            None => return false,
        },
    };
    let head: String = message.chars().take(CODEX_MAX_DIAGNOSTIC_CHARS).collect();
    CODEX_REJECTED_REASONING_RE
        .as_ref()
        .is_some_and(|re| re.is_match(&head))
}

fn codex_find_nested_message(value: &Value, depth: usize) -> Option<String> {
    if depth > 6 {
        return None;
    }
    match value {
        Value::Array(arr) => arr
            .iter()
            .find_map(|item| codex_find_nested_message(item, depth + 1)),
        Value::Object(map) => {
            if let Some(m) = map
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(m.to_string());
            }
            if let Some(m) = map
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(m.to_string());
            }
            if let Some(m) = map
                .get("response")
                .and_then(|r| r.get("error"))
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(m.to_string());
            }
            map.values()
                .find_map(|child| codex_find_nested_message(child, depth + 1))
        }
        _ => None,
    }
}

fn codex_extract_sse_error_message(text: &str, fallback: &str) -> String {
    if text
        .to_ascii_lowercase()
        .contains("selected model is at capacity. please try a different model.")
    {
        return CODEX_MODEL_CAPACITY_MESSAGE.to_string();
    }
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            let data = rest.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(parsed) = serde_json::from_str::<Value>(data) {
                if let Some(msg) = codex_find_nested_message(&parsed, 0) {
                    return msg;
                }
            }
        }
    }
    if !fallback.is_empty() {
        fallback.to_string()
    } else {
        CODEX_MODEL_CAPACITY_MESSAGE.to_string()
    }
}

fn codex_overload_pattern(error_body: Option<&Value>) -> Option<String> {
    let eb = error_body?;
    let mut parts: Vec<String> = Vec::new();
    let mut err_type = String::new();
    let mut err_code = String::new();
    match eb {
        Value::String(s) => parts.push(s.clone()),
        Value::Object(map) => {
            if let Some(t) = map.get("type").and_then(Value::as_str) {
                err_type = t.to_ascii_lowercase();
                parts.push(t.to_string());
            }
            if let Some(c) = map.get("code").and_then(Value::as_str) {
                err_code = c.to_ascii_lowercase();
                parts.push(c.to_string());
            }
            if let Some(m) = map.get("message").and_then(Value::as_str) {
                parts.push(m.to_string());
            }
        }
        _ => {}
    }
    let combined = parts.join(" ").to_ascii_lowercase();
    if combined.is_empty() {
        return None;
    }
    if err_type == "service_unavailable_error" || err_code == "server_is_overloaded" {
        return Some(if !err_code.is_empty() {
            err_code
        } else {
            err_type
        });
    }
    if err_type == "rate_limit_error" || err_code == "rate_limit_exceeded" {
        return Some(if !err_code.is_empty() {
            err_code
        } else {
            err_type
        });
    }
    for &p in CODEX_SSE_ACCOUNT_FALLBACK_PATTERNS {
        if combined.contains(p) {
            return Some(p.to_string());
        }
    }
    for &p in CODEX_SSE_RETRY_PATTERNS {
        if combined.contains(p) {
            return Some(p.to_string());
        }
    }
    None
}

/// Classify a single SSE frame received during Codex bootstrap (`classifyCodexBootstrapFrame` in `codex.js` L245-267).
pub fn classify_codex_bootstrap_frame(frame: &str) -> CodexBootstrapFrameKind {
    let mut data_lines = Vec::new();
    let mut event_header: Option<&str> = None;
    for line in frame.split('\n') {
        if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        } else if event_header.is_none() {
            if let Some(ev) = line.strip_prefix("event:") {
                event_header = Some(ev.trim());
            }
        }
    }
    if data_lines.is_empty() {
        return CodexBootstrapFrameKind::Comment;
    }
    let data = data_lines.join("\n");
    if data.trim().is_empty() {
        return CodexBootstrapFrameKind::Comment;
    }
    let Ok(payload) = serde_json::from_str::<Value>(&data) else {
        return CodexBootstrapFrameKind::Output;
    };
    let event_type = event_header
        .filter(|s| !s.is_empty())
        .or_else(|| payload.get("type").and_then(Value::as_str))
        .unwrap_or("");
    let error_body = if event_type == "response.failed" {
        payload
            .get("response")
            .and_then(|r| r.get("error"))
            .or_else(|| payload.get("error"))
    } else {
        payload.get("error").or_else(|| {
            if payload.get("type").and_then(Value::as_str) == Some("error") {
                Some(&payload)
            } else {
                None
            }
        })
    };
    if error_body.is_some() || event_type == "error" || event_type == "response.failed" {
        if codex_rejected_reasoning(error_body) {
            return CodexBootstrapFrameKind::Rejected;
        }
        if let Some(matched) = codex_overload_pattern(error_body) {
            let message = codex_extract_sse_error_message(frame, &matched);
            return CodexBootstrapFrameKind::Overload { matched, message };
        }
        return CodexBootstrapFrameKind::Terminal;
    }
    if CODEX_SSE_HEARTBEAT_EVENT_TYPES.contains(&event_type) {
        return CodexBootstrapFrameKind::Heartbeat;
    }
    if CODEX_SSE_HANDSHAKE_EVENT_TYPES.contains(&event_type) {
        return CodexBootstrapFrameKind::Handshake;
    }
    CodexBootstrapFrameKind::Output
}

fn split_codex_sse_frames(pending: &mut String, decoded: &str) -> Vec<String> {
    pending.push_str(decoded);
    let tail_cr = pending.ends_with('\r');
    let body = if tail_cr {
        pending[..pending.len() - 1].to_string()
    } else {
        pending.clone()
    };
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let mut parts: Vec<String> = normalized.split("\n\n").map(str::to_string).collect();
    let mut remainder = parts.pop().unwrap_or_default();
    if tail_cr {
        remainder.push('\r');
    }
    *pending = remainder;
    parts
}

/// Build a synthetic HTTP error JSON response for a Codex 200-OK in-stream overload (`codexSseErrorResponse`).
pub fn codex_sse_error_response(status: u16, message: &str) -> reqwest::Response {
    let body = json!({
        "error": {
            "message": message,
            "type": if status >= 500 { "server_error" } else { "invalid_request_error" },
            "code": if message == CODEX_INVALID_REASONING { CODEX_INVALID_REASONING }
                else if status == 503 { "service_unavailable" } else { "upstream_error" },
        }
    });
    build_synthetic_json_response(status, &body)
}

/// `rejectedHttpReasoning(response)` — a 400 whose JSON body refuses the replayed reasoning.
pub fn codex_rejects_reasoning_body(body: &Value) -> bool {
    codex_rejected_reasoning(Some(body.get("error").unwrap_or(body)))
}

/// `rejectReasoningInput(input, scope)` — drop the reasoning envelopes upstream refused so the
/// retry carries no rejected `encrypted_content`. Returns `true` when something was removed.
pub fn strip_rejected_reasoning_input(input: &mut Value) -> bool {
    let Some(items) = input.as_array_mut() else {
        return false;
    };
    let before = items.len();
    items.retain(|item| {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            return true;
        }
        !item.get("encrypted_content").is_some_and(Value::is_string)
    });
    items.len() != before
}

/// Outcome of peeking a Codex 200-OK SSE stream (`_peekSseTransientError` in `codex.js` L421-531).
pub enum CodexSsePeekResult {
    PassThrough(reqwest::Response),
    /// Upstream refused the replayed `encrypted_content` (`invalid_encrypted_content`).
    Rejected,
    Overload {
        matched: String,
        message: String,
        account_fallback: bool,
        startup_overload: bool,
    },
}

/// Peek the bootstrap frames of a Codex 200-OK SSE response to detect in-stream transient overload
/// errors before committing 200 OK to the client (`codex.js` L421-531).
pub async fn peek_codex_sse_transient_error(response: reqwest::Response) -> CodexSsePeekResult {
    if !response.status().is_success() {
        return CodexSsePeekResult::PassThrough(response);
    }
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_sse = content_type.is_empty() || content_type.contains("text/event-stream");
    let mut upstream = response.bytes_stream();
    let mut chunks: Vec<Bytes> = Vec::new();
    let mut pending = String::new();
    let mut text = String::new();
    let mut buffered_handshakes: usize = 0;
    let hold_started = Instant::now();
    let mut matched: Option<String> = None;
    let mut message: Option<String> = None;
    let mut account_fallback = false;
    let mut startup_overload = false;
    let mut rejected = false;

    while text.len() < CODEX_SSE_PEEK_BYTES {
        let Some(item) = upstream.next().await else {
            if is_sse && !pending.trim().is_empty() {
                match classify_codex_bootstrap_frame(&pending) {
                    CodexBootstrapFrameKind::Rejected => rejected = true,
                    CodexBootstrapFrameKind::Overload {
                        matched: m,
                        message: msg,
                    } => {
                        account_fallback =
                            CODEX_SSE_ACCOUNT_FALLBACK_PATTERNS.iter().any(|&p| p == m);
                        startup_overload = true;
                        matched = Some(m);
                        message = Some(msg);
                    }
                    _ => {}
                }
            }
            break;
        };
        let Ok(bytes) = item else {
            break;
        };
        let decoded = String::from_utf8_lossy(&bytes).into_owned();
        chunks.push(bytes);
        text.push_str(&decoded);

        if is_sse {
            let mut release = false;
            for frame in split_codex_sse_frames(&mut pending, &decoded) {
                if frame.trim().is_empty() {
                    continue;
                }
                match classify_codex_bootstrap_frame(&frame) {
                    CodexBootstrapFrameKind::Rejected => {
                        rejected = true;
                        release = true;
                        break;
                    }
                    CodexBootstrapFrameKind::Overload {
                        matched: m,
                        message: msg,
                    } => {
                        account_fallback =
                            CODEX_SSE_ACCOUNT_FALLBACK_PATTERNS.iter().any(|&p| p == m);
                        startup_overload = true;
                        matched = Some(m);
                        message = Some(msg);
                        release = true;
                        break;
                    }
                    CodexBootstrapFrameKind::Comment | CodexBootstrapFrameKind::Heartbeat => {
                        if hold_started.elapsed().as_millis() as u64
                            > CODEX_SSE_BOOTSTRAP_MAX_WAIT_MS
                        {
                            release = true;
                            break;
                        }
                    }
                    CodexBootstrapFrameKind::Handshake => {
                        buffered_handshakes += 1;
                        if buffered_handshakes > CODEX_SSE_BOOTSTRAP_MAX_EVENTS
                            || hold_started.elapsed().as_millis() as u64
                                > CODEX_SSE_BOOTSTRAP_MAX_WAIT_MS
                        {
                            release = true;
                            break;
                        }
                    }
                    CodexBootstrapFrameKind::Terminal | CodexBootstrapFrameKind::Output => {
                        release = true;
                        break;
                    }
                }
            }
            if release {
                break;
            }
            continue;
        }

        let lower = text.to_ascii_lowercase();
        if let Some(&hit) = CODEX_SSE_ACCOUNT_FALLBACK_PATTERNS
            .iter()
            .find(|&&p| lower.contains(p))
        {
            matched = Some(hit.to_string());
            account_fallback = true;
            break;
        }
        if let Some(&hit) = CODEX_SSE_RETRY_PATTERNS
            .iter()
            .find(|&&p| lower.contains(p))
        {
            matched = Some(hit.to_string());
            break;
        }
        if CODEX_SSE_USER_OUTPUT_PATTERNS
            .iter()
            .any(|&p| lower.contains(p))
        {
            break;
        }
    }

    if rejected {
        return CodexSsePeekResult::Rejected;
    }
    if let Some(m) = matched {
        let msg = message.unwrap_or_else(|| codex_extract_sse_error_message(&text, &m));
        return CodexSsePeekResult::Overload {
            matched: m,
            message: msg,
            account_fallback,
            startup_overload,
        };
    }

    // Reassemble buffered prefix chunks + remaining upstream stream
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        for c in chunks {
            if tx.send(Ok(c)).await.is_err() {
                return;
            }
        }
        while let Some(item) = upstream.next().await {
            match item {
                Ok(c) => {
                    if tx.send(Ok(c)).await.is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }
    });
    let mut resp_headers = headers;
    resp_headers.remove(reqwest::header::CONTENT_LENGTH);
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    CodexSsePeekResult::PassThrough(build_synthetic_response(
        status,
        &resp_headers,
        reqwest::Body::wrap_stream(stream),
    ))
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

static GROK_CLI_DEFAULT_AGENT_ID: LazyLock<String> = LazyLock::new(|| {
    let raw_seed = std::env::var("NINEROUTER_DATA_DIR")
        .ok()
        .map(|d| std::path::PathBuf::from(d).join("machine-id"))
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}|{}|{}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                std::env::var("USERNAME")
                    .or_else(|_| std::env::var("USER"))
                    .unwrap_or_else(|_| "ninerouter".to_string())
            )
        });
    let mut hasher = Sha256::new();
    hasher.update(raw_seed.as_bytes());
    hasher.update(b"grok-cli-agent");
    let mid = hex::encode(hasher.finalize());
    let p1 = mid.get(0..8).unwrap_or("00000000");
    let p2 = mid.get(8..12).unwrap_or("0000");
    let p3 = mid.get(13..16).unwrap_or("000");
    let p4 = mid.get(17..20).unwrap_or("000");
    let p5 = mid.get(0..12).unwrap_or("000000000000");
    format!("{p1}-{p2}-5{p3}-a{p4}-{p5}")
});

fn resolve_grok_cli_turn_idx(session_id: &str, input: &[Value], increment: bool) -> usize {
    let from_input = count_grok_cli_user_turns(input);
    if session_id.is_empty() {
        return from_input;
    }
    let now = chrono::Utc::now().timestamp_millis();
    if let Ok(mut store) = GROK_CLI_TURN_STORE.lock() {
        let prev = store
            .get(session_id)
            .filter(|(_, ts)| now - *ts <= 2 * 60 * 60 * 1000)
            .map(|(t, _)| *t)
            .unwrap_or(0);
        if !increment {
            return if prev > 0 {
                from_input.max(prev)
            } else {
                from_input
            };
        }
        store.shift_remove(session_id);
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

/// Non-mutating Grok CLI header metadata lookup for standalone `build_headers` callers
/// (does NOT increment the session turn counter).
pub fn peek_grok_cli_meta(model: &str, body: &Value, credentials: &Credentials) -> GrokCliMeta {
    let mut copy = body.clone();
    transform_grok_cli_request_inner(model, &mut copy, credentials, false)
}

/// Full Grok CLI Responses transform (`grok-cli.js` L419-526).
pub fn transform_grok_cli_request(
    model: &str,
    body: &mut Value,
    credentials: &Credentials,
) -> GrokCliMeta {
    transform_grok_cli_request_inner(model, body, credentials, true)
}

fn transform_grok_cli_request_inner(
    model: &str,
    body: &mut Value,
    credentials: &Credentials,
    increment_turn: bool,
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
    let agent_id = Some(
        credentials
            .psd_str("deviceId")
            .or_else(|| credentials.psd_str("agentId"))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| GROK_CLI_DEFAULT_AGENT_ID.clone()),
    );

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
        .map(|arr| resolve_grok_cli_turn_idx(&session_id, arr, increment_turn))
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
    // backfill functionCall thoughtSignature, run normalize_gemini_contents,
    // and for Claude models put functionResponse first + drop <total_tokens> blocks (`antigravity.js` L562-607).
    let is_claude = effective_model.to_ascii_lowercase().contains("claude");
    if let Some(Value::Array(raw_contents)) = req_obj.remove("contents") {
        let mut prepared = Vec::with_capacity(raw_contents.len());
        for mut c in raw_contents {
            if let Some(co) = c.as_object_mut() {
                let mut set_role_user = false;
                if let Some(Value::Array(parts)) = co.get_mut("parts") {
                    let has_fr = parts.iter().any(|p| p.get("functionResponse").is_some());
                    if has_fr {
                        set_role_user = true;
                    }
                    parts.retain(|p| {
                        let is_thought = p.get("thought").and_then(Value::as_bool) == Some(true);
                        let has_p_fc = p.get("functionCall").is_some();
                        if is_thought && !has_p_fc {
                            return false;
                        }
                        if p.get("thoughtSignature").is_some()
                            && !has_p_fc
                            && p.get("text").is_none()
                        {
                            return false;
                        }
                        true
                    });
                    let mut first_fc_seen = false;
                    for p in parts.iter_mut() {
                        let Some(po) = p.as_object_mut() else {
                            continue;
                        };
                        let Some(fc) = po.get("functionCall").and_then(Value::as_object) else {
                            continue;
                        };
                        let call_id = fc.get("id").and_then(Value::as_str);
                        let cached_sig = call_id.and_then(|cid| {
                            get_gemini_thought_signature_sync(
                                cid,
                                Some(&session_id),
                                Some(&effective_model),
                            )
                        });
                        let existing_sig = po
                            .get("thoughtSignature")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        let call_sig = existing_sig.or_else(|| cached_sig.clone()).or_else(|| {
                            if !first_fc_seen {
                                Some(DEFAULT_THINKING_AG_SIGNATURE.to_string())
                            } else {
                                None
                            }
                        });
                        first_fc_seen = true;
                        if let Some(sig) = call_sig {
                            po.insert("thoughtSignature".into(), json!(sig));
                        } else if cached_sig.is_none() {
                            po.remove("thoughtSignature");
                        }
                    }
                }
                if set_role_user {
                    co.insert("role".into(), json!("user"));
                }
            }
            prepared.push(c);
        }

        let mut normalized = normalize_gemini_contents(prepared, Some(&effective_model));
        if is_claude {
            for c in normalized.iter_mut() {
                let Some(co) = c.as_object_mut() else {
                    continue;
                };
                if co.get("role").and_then(Value::as_str) != Some("user") {
                    continue;
                }
                if let Some(Value::Array(parts)) = co.get_mut("parts") {
                    let has_fr = parts.iter().any(|p| p.get("functionResponse").is_some());
                    let has_fc = parts.iter().any(|p| p.get("functionCall").is_some());
                    if has_fr && !has_fc {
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
            }
        }
        req_obj.insert("contents".into(), Value::Array(normalized));
    }

    // Sanitize tool declarations via `clean_json_schema_for_antigravity` & merge into 1 group,
    // and enforce `toolConfig.functionCallingConfig.mode = "VALIDATED"` (`antigravity.js` L610-684).
    let raw_tools = req_obj.remove("tools");
    req_obj.remove("toolConfig");
    if let Some(Value::Array(tool_groups)) = raw_tools {
        if !tool_groups.is_empty() {
            let mut seen_names = HashSet::new();
            let mut all_decls = Vec::new();
            for group in tool_groups {
                if let Some(decls) = group.get("functionDeclarations").and_then(Value::as_array) {
                    for fn_val in decls {
                        let Some(mut fn_obj) = fn_val.as_object().cloned() else {
                            continue;
                        };
                        let raw_name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("");
                        let clean_name = sanitize_ag_function_name(raw_name);
                        if !seen_names.insert(clean_name.clone()) {
                            continue;
                        }
                        fn_obj.insert("name".into(), json!(clean_name));
                        let cleaned_params = match fn_obj.remove("parameters") {
                            Some(p) if p.is_object() => clean_json_schema_for_antigravity(p),
                            _ => json!({
                                "type": "object",
                                "properties": {
                                    "reason": {
                                        "type": "string",
                                        "description": "Brief explanation"
                                    }
                                },
                                "required": ["reason"]
                            }),
                        };
                        fn_obj.insert("parameters".into(), cleaned_params);
                        all_decls.push(Value::Object(fn_obj));
                    }
                }
            }
            if !all_decls.is_empty() {
                req_obj.insert(
                    "tools".into(),
                    json!([{ "functionDeclarations": all_decls }]),
                );
                req_obj.insert(
                    "toolConfig".into(),
                    json!({ "functionCallingConfig": { "mode": "VALIDATED" } }),
                );
            } else {
                req_obj.insert("tools".into(), Value::Array(Vec::new()));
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

/// Sanitize Antigravity/Gemini function name (`[a-zA-Z_][a-zA-Z0-9_.:\-]{0,63}`, `antigravity.js` L25-30).
fn sanitize_ag_function_name(name: &str) -> String {
    if name.is_empty() {
        return "_unknown".to_string();
    }
    let mut s: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if !s
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        s.insert(0, '_');
    }
    s.chars().take(64).collect()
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
// Kiro (`kiro.js` + `kiroClient.js` + `kiroConstants.js` + `kiroIdentity.js`)
// ─────────────────────────────────────────────────────────────────────────────

pub const KIRO_IDE_VERSION: &str = "1.4.154";
const KIRO_SDK_VERSION: &str = "1.0.0";
const KIRO_AGENT_OS: &str = "windows";
const KIRO_AGENT_OS_VERSION: &str = "10.0.26200";
const KIRO_NODE_VERSION: &str = "22.21.1";

const KIRO_RUNTIME_REGIONS: &[&str] = &["us-east-1", "eu-central-1"];
const KIRO_DEFAULT_BUILDER_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:638616132270:profile/AAAACCCCXXXX";
const KIRO_DEFAULT_SOCIAL_PROFILE_ARN: &str =
    "arn:aws:codewhisperer:us-east-1:699475941385:profile/EHGA3GRVQMUK";

/// Build the Kiro IDE `User-Agent` and `x-amz-user-agent` header pair (`open-sse/shared/kiroIdentity.js`).
/// `client` is `"streaming"` (`codewhispererstreaming`, `m/E`) or `"runtime"` (`codewhispererruntime`, `m/N,E`).
pub fn build_kiro_identity_headers(
    credentials: &Credentials,
    client: &str,
) -> IndexMap<String, String> {
    let seed = credentials
        .psd_str("clientId")
        .filter(|s| !s.is_empty())
        .or_else(|| {
            credentials
                .refresh_token
                .as_ref()
                .map(Secret::expose)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| credentials.psd_str("profileArn").filter(|s| !s.is_empty()))
        .or_else(|| credentials.api_key_str().filter(|s| !s.is_empty()))
        .or_else(|| credentials.access_token_str().filter(|s| !s.is_empty()))
        .unwrap_or("kiro-anonymous");
    let machine_id = hex::encode(Sha256::digest(seed.as_bytes()));
    let (api, metrics) = if client == "streaming" {
        ("codewhispererstreaming", "E")
    } else {
        ("codewhispererruntime", "N,E")
    };
    let identity = format!("KiroIDE-{KIRO_IDE_VERSION}-{machine_id}");
    let mut out = IndexMap::new();
    out.insert(
        "User-Agent".into(),
        format!(
            "aws-sdk-js/{KIRO_SDK_VERSION} ua/2.1 os/{KIRO_AGENT_OS}#{KIRO_AGENT_OS_VERSION} lang/js md/nodejs#{KIRO_NODE_VERSION} api/{api}#{KIRO_SDK_VERSION} m/{metrics} {identity}"
        ),
    );
    out.insert(
        "x-amz-user-agent".into(),
        format!("aws-sdk-js/{KIRO_SDK_VERSION} {identity}"),
    );
    out
}

/// Order Kiro endpoints: `q.*` first, then other `amazonaws.com`, then `kiro.dev` (`kiro.js` L303-336).
/// Only `q` and `runtime` are regionalized; `codewhisperer` MUST stay on `us-east-1`.
pub fn ordered_kiro_base_urls(base_urls: &[String], credentials: &Credentials) -> Vec<String> {
    let region = credentials
        .psd_str("region")
        .map(str::trim)
        .filter(|r| KIRO_RUNTIME_REGIONS.contains(r))
        .unwrap_or("us-east-1");
    let regionalize = |u: &String| -> String {
        if u.contains("://codewhisperer.") {
            // CodeWhisperer data plane is us-east-1 only (`KIRO_SERVICE_REGIONS.codewhisperer`).
            return u.clone();
        }
        if (u.contains("://q.") && u.contains(".amazonaws.com"))
            || (u.contains("://runtime.") && u.contains(".kiro.dev"))
        {
            return u.replace("us-east-1", region);
        }
        u.clone()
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

/// Resolve the CodeWhisperer profile ARN from `ListAvailableProfiles` (`providerHelpers.js` L55-74).
pub async fn fetch_kiro_profile_arn(clients: &HttpClients, access_token: &str) -> Option<String> {
    if access_token.is_empty() {
        return None;
    }
    let url = "https://codewhisperer.us-east-1.amazonaws.com/ListAvailableProfiles";
    let client = clients.client_for(url, None).ok()?;
    let creds = Credentials {
        access_token: Some(Secret::new(access_token)),
        ..Default::default()
    };
    let id_headers = build_kiro_identity_headers(&creds, "runtime");
    let mut req = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Accept", "application/json")
        .header("Authorization", format!("Bearer {access_token}"));
    for (k, v) in id_headers {
        req = req.header(k, v);
    }
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        req.json(&json!({ "maxResults": 10 })).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: Value = resp.json().await.ok()?;
    data.get("profiles")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|p| p.get("arn").and_then(Value::as_str))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(str::to_string)
}

/// Apply Kiro AWS CodeWhisperer identity headers (`kiro.js` L238-286).
pub fn apply_kiro_headers(
    headers: &mut IndexMap<String, String>,
    url: &str,
    credentials: &Credentials,
) {
    let auth_method = credentials.psd_str("authMethod").unwrap_or("");
    let is_api_key = auth_method == "api_key";
    let is_external_idp = auth_method == "external_idp";

    for (k, v) in build_kiro_identity_headers(credentials, "streaming") {
        headers.insert(k, v);
    }
    headers.insert("Amz-Sdk-Request".into(), "attempt=1; max=3".into());
    headers.insert(
        "Amz-Sdk-Invocation-Id".into(),
        uuid::Uuid::new_v4().to_string(),
    );

    if is_api_key {
        if let Some(key) = credentials
            .api_key_str()
            .or_else(|| credentials.access_token_str())
        {
            headers.insert("Authorization".into(), format!("Bearer {key}"));
            headers.insert("TokenType".into(), "API_KEY".into());
        }
    } else if let Some(tok) = credentials.access_token_str() {
        headers.insert("Authorization".into(), format!("Bearer {tok}"));
        if is_external_idp {
            headers.insert("TokenType".into(), "EXTERNAL_IDP".into());
        }
    } else if let Some(key) = credentials.api_key_str() {
        headers.insert("Authorization".into(), format!("Bearer {key}"));
    }

    if let Some(tok) = credentials.access_token_str() {
        headers.insert("x-amz-sso-bearer".into(), tok.to_string());
    }
    headers.insert("x-amzn-kiro-agent-mode".into(), "spec".into());
    headers.insert(
        "x-amzn-codewhisperer-machine-id".into(),
        "kiro-desktop".into(),
    );

    // Only set profile ARN header when stored, or for explicit social/builder-id fallback;
    // NEVER inject a default builder ARN for `api_key`, `idc`, or `external_idp` (`kiro.js` L280-283).
    let profile_arn: Option<&str> = credentials
        .psd_str("profileArn")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(match auth_method {
            "google" | "github" => Some(KIRO_DEFAULT_SOCIAL_PROFILE_ARN),
            "builder-id" | "builder_id" => Some(KIRO_DEFAULT_BUILDER_PROFILE_ARN),
            _ => None,
        });
    if let Some(arn) = profile_arn {
        headers.insert("x-amzn-codewhisperer-profile-arn".into(), arn.to_string());
    } else {
        headers.shift_remove("x-amzn-codewhisperer-profile-arn");
    }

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

pub const GAIP_SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
pub const GAIP_PACKED_SIGNATURE_PREFIX: &str = "gaip1:";
/// Provisioning 403 retry schedule (`PERMISSION_PROPAGATION_DELAYS_MS` in `google-ai-plan.js` L37).
pub const GAIP_PERMISSION_PROPAGATION_DELAYS_MS: &[u64] = &[2000, 4000, 8000, 15000];
const GAIP_HEAD_BUFFER_MAX_MS: u64 = 15_000;
const GAIP_RESET_COUNTDOWN_MIN_MS: i64 = 300_000;
const GAIP_PLAN_NAME: &str = "Google AI Ultra plan";

static GAIP_CLOCK_OFFSET_S: AtomicI64 = AtomicI64::new(0);

static GAIP_ALLOWANCE_TEXT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\breached (?:your monthly|today's)\b[^\n]*?\b(?:allowance|limit)\b").ok()
});
static GAIP_SANITIZED_QUOTA_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\brate limit exceeded(?: for model \S+)? \((?:limit: (\d+) )?(?:tokens|requests|usage|allowance) per (?:month|day)\)").ok()
});
static GAIP_ALLOWANCE_QUOTA_ID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"Month|Per30Days|Week|PerDay").ok());
static GAIP_UPGRADE_TIER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bupgrade your tier\b").ok());
static GAIP_RETRY_IN_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\bretry in\b").ok());
static GAIP_SCOPE_INSUFFICIENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\binsufficient authentication scopes\b|ACCESS_TOKEN_SCOPE_INSUFFICIENT").ok()
});
static GAIP_CONFIG_PROBLEM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)SERVICE_DISABLED|oauth client is not authorized").ok());
static GAIP_PERMISSION_PROPAGATION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\bpropagation of the new permission may take a few minutes\b").ok()
});
static GAIP_UNSUPPORTED_LOCATION_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\blocation is not supported\b|\bnot available in your current location\b").ok()
});
static GAIP_UNSUPPORTED_FOR_PLAN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)not supported for per-user quota|(?:isn't|aren't) supported for this request")
        .ok()
});
static GAIP_RETRY_DELAY_SECS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(\d+(?:\.\d+)?)s$").ok());

/// True when a 403 body indicates transient Google AI Ultra plan permission propagation (`google-ai-plan.js` L70).
pub fn is_google_ai_plan_permission_propagation(text: &str) -> bool {
    GAIP_PERMISSION_PROPAGATION_RE
        .as_ref()
        .is_some_and(|re| re.is_match(text))
}

fn is_real_gaip_signature(sig: &str) -> bool {
    !sig.is_empty()
        && sig != GAIP_SKIP_THOUGHT_SIGNATURE
        && sig != DEFAULT_THINKING_AG_SIGNATURE
        && sig != DEFAULT_THINKING_GEMINI_CLI_SIGNATURE
        && sig != DEFAULT_THINKING_VERTEX_SIGNATURE
        && !sig.starts_with(GAIP_PACKED_SIGNATURE_PREFIX)
}

/// Pack preceding thought signatures + a call's own signature into `gaip1:<t1,t2>:<own>` (`packSignature`).
pub fn pack_gaip_signature(thoughts: &[String], own: Option<&str>) -> String {
    let own_s = own.unwrap_or("");
    if thoughts.is_empty() && own_s.is_empty() {
        return GAIP_SKIP_THOUGHT_SIGNATURE.to_string();
    }
    format!(
        "{GAIP_PACKED_SIGNATURE_PREFIX}{}:{own_s}",
        thoughts.join(",")
    )
}

/// Unpack a call part's `thoughtSignature` into `(preceding_thoughts, own_signature)` (`unpackSignature`).
pub fn unpack_gaip_signature(sig: Option<&str>) -> (Vec<String>, Option<String>) {
    let Some(s) = sig else {
        return (Vec::new(), None);
    };
    let Some(rest) = s.strip_prefix(GAIP_PACKED_SIGNATURE_PREFIX) else {
        return (
            Vec::new(),
            if is_real_gaip_signature(s) {
                Some(s.to_string())
            } else {
                None
            },
        );
    };
    let (thought_list, own_raw) = rest.split_once(':').unwrap_or((rest, ""));
    let thoughts = thought_list
        .split(',')
        .filter(|t| is_real_gaip_signature(t))
        .map(str::to_string)
        .collect();
    let own = if is_real_gaip_signature(own_raw) {
        Some(own_raw.to_string())
    } else {
        None
    };
    (thoughts, own)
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

/// Convert Gemini `generateContent` body into Google AI Plan Interactions API body (`google-ai-plan.js` L242-258).
/// Always sets `stream: true` and `store: false` upstream; handles `gaip1:` thought signature unpacking
/// and `skip_thought_signature_validator` injection.
pub fn transform_google_ai_plan_body(model: &str, body: &Value, _stream: bool) -> Value {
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
                enum ModelItem<'a> {
                    Text(&'a str),
                    Call { fc: &'a Value, own: Option<String> },
                }
                let mut thoughts: Vec<Value> = Vec::new();
                let mut rest: Vec<ModelItem<'_>> = Vec::new();
                for p in parts {
                    let sig = p
                        .get("thoughtSignature")
                        .or_else(|| p.get("thought_signature"))
                        .and_then(Value::as_str);
                    if let Some(fc) = p.get("functionCall") {
                        let (packed, own) = unpack_gaip_signature(sig);
                        for t in packed {
                            thoughts.push(json!({ "type": "thought", "signature": t }));
                        }
                        rest.push(ModelItem::Call { fc, own });
                        continue;
                    }
                    let is_thought = p.get("thought").and_then(Value::as_bool) == Some(true);
                    let text_opt = p.get("text").and_then(Value::as_str);
                    if is_thought || (text_opt.is_none_or(str::is_empty) && sig.is_some()) {
                        if let Some(real_sig) = sig.filter(|s| is_real_gaip_signature(s)) {
                            let mut th = Map::new();
                            th.insert("type".into(), json!("thought"));
                            th.insert("signature".into(), json!(real_sig));
                            if is_thought {
                                if let Some(t) = text_opt.filter(|s| !s.is_empty()) {
                                    th.insert(
                                        "summary".into(),
                                        json!([{ "type": "text", "text": t }]),
                                    );
                                }
                            }
                            thoughts.push(Value::Object(th));
                        }
                        continue;
                    }
                    if let Some(t) = text_opt.filter(|s| !s.trim().is_empty()) {
                        rest.push(ModelItem::Text(t));
                    }
                }

                let mut signed = !thoughts.is_empty();
                input.extend(thoughts);
                for item in rest {
                    match item {
                        ModelItem::Text(t) => {
                            let appended = input
                                .last_mut()
                                .filter(|last| {
                                    last.get("type").and_then(Value::as_str) == Some("model_output")
                                })
                                .and_then(|last| {
                                    last.get_mut("content").and_then(Value::as_array_mut)
                                })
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
                        ModelItem::Call { fc, own } => {
                            let name = fc.get("name").and_then(Value::as_str).unwrap_or("");
                            let explicit_id = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty());
                            let id = match explicit_id {
                                Some(i) => i.to_string(),
                                None => {
                                    call_seq += 1;
                                    let gen = format!("call_{call_seq}");
                                    unanswered_by_name
                                        .entry(name.to_string())
                                        .or_default()
                                        .push(gen.clone());
                                    gen
                                }
                            };
                            let signature = match own {
                                Some(o) => {
                                    signed = true;
                                    Some(o)
                                }
                                None if !signed => Some(GAIP_SKIP_THOUGHT_SIGNATURE.to_string()),
                                None => None,
                            };
                            let mut step = Map::new();
                            step.insert("type".into(), json!("function_call"));
                            step.insert("id".into(), json!(id));
                            step.insert("name".into(), json!(name));
                            step.insert(
                                "arguments".into(),
                                fc.get("args").cloned().unwrap_or_else(|| json!({})),
                            );
                            if let Some(sig_val) = signature {
                                step.insert("signature".into(), json!(sig_val));
                            }
                            input.push(Value::Object(step));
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

    let raw_model = if model.is_empty() {
        body.get("model").and_then(Value::as_str).unwrap_or("")
    } else {
        model
    };
    let clean_model = raw_model.strip_prefix("models/").unwrap_or(raw_model);
    let mut out = Map::new();
    out.insert("model".into(), json!(clean_model));
    out.insert("store".into(), Value::Bool(false));
    out.insert("stream".into(), Value::Bool(true));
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
    out.insert("generation_config".into(), Value::Object(gen_cfg));
    out.insert("input".into(), Value::Array(input));
    Value::Object(out)
}

enum GaipOpenStep {
    Thought {
        signature: Option<String>,
    },
    Text,
    Call {
        id: Option<String>,
        name: String,
        args: String,
        signature: Option<String>,
    },
}

/// Folds Google AI Plan Interactions SSE events into Gemini response chunks (`InteractionsToGemini` in `google-ai-plan.js` L274-426).
pub struct InteractionsToGemini {
    model: String,
    response_id: String,
    open: std::collections::BTreeMap<i64, GaipOpenStep>,
    pub completed: bool,
    pub error: Option<Value>,
    parts: Vec<Value>,
    pending_thoughts: Vec<String>,
    finish_reason: Option<String>,
    usage_metadata: Option<Value>,
}

impl InteractionsToGemini {
    pub fn new(model: &str) -> Self {
        let ts = chrono::Utc::now().timestamp_millis() as u64;
        Self {
            model: model.to_string(),
            response_id: format!("gaip-{ts:x}"),
            open: std::collections::BTreeMap::new(),
            completed: false,
            error: None,
            parts: Vec::new(),
            pending_thoughts: Vec::new(),
            finish_reason: None,
            usage_metadata: None,
        }
    }

    fn chunk(
        &self,
        parts: Vec<Value>,
        finish_reason: Option<&str>,
        usage_metadata: Option<&Value>,
    ) -> Value {
        let mut candidate = Map::new();
        candidate.insert("content".into(), json!({ "role": "model", "parts": parts }));
        candidate.insert("index".into(), json!(0));
        if let Some(fr) = finish_reason {
            candidate.insert("finishReason".into(), json!(fr));
        }
        let mut out = Map::new();
        out.insert(
            "candidates".into(),
            Value::Array(vec![Value::Object(candidate)]),
        );
        if let Some(u) = usage_metadata {
            out.insert("usageMetadata".into(), u.clone());
        }
        out.insert("modelVersion".into(), json!(self.model));
        out.insert("responseId".into(), json!(self.response_id));
        Value::Object(out)
    }

    fn emit(&mut self, out: &mut Vec<Value>, part: Value) {
        self.parts.push(part.clone());
        out.push(self.chunk(vec![part], None, None));
    }

    fn open_step(&mut self, index: i64, step_type: &str, step: &Value) -> bool {
        let entry = match step_type {
            "thought" => Some(GaipOpenStep::Thought {
                signature: step
                    .get("signature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string),
            }),
            "model_output" => Some(GaipOpenStep::Text),
            "function_call" => {
                let args = step
                    .get("arguments")
                    .and_then(Value::as_object)
                    .filter(|m| !m.is_empty())
                    .and_then(|m| serde_json::to_string(m).ok())
                    .unwrap_or_default();
                Some(GaipOpenStep::Call {
                    id: step
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                    name: step
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    args,
                    signature: step
                        .get("signature")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string),
                })
            }
            _ => None,
        };
        if let Some(e) = entry {
            self.open.insert(index, e);
            true
        } else {
            false
        }
    }

    fn close_step(&mut self, index: i64, out: &mut Vec<Value>) {
        let Some(entry) = self.open.remove(&index) else {
            return;
        };
        match entry {
            GaipOpenStep::Thought {
                signature: Some(sig),
            } => {
                self.pending_thoughts.push(sig);
            }
            GaipOpenStep::Call {
                id,
                name,
                args,
                signature,
            } => {
                let parsed_args = if args.is_empty() {
                    json!({})
                } else {
                    serde_json::from_str::<Value>(&args)
                        .ok()
                        .filter(|v| v.is_object())
                        .unwrap_or_else(|| json!({}))
                };
                let mut fc = Map::new();
                if let Some(cid) = id {
                    fc.insert("id".into(), json!(cid));
                }
                fc.insert("name".into(), json!(name));
                fc.insert("args".into(), parsed_args);
                let packed = pack_gaip_signature(&self.pending_thoughts, signature.as_deref());
                self.pending_thoughts.clear();
                self.emit(
                    out,
                    json!({
                        "functionCall": Value::Object(fc),
                        "thoughtSignature": packed,
                    }),
                );
            }
            _ => {}
        }
    }

    fn close_all(&mut self, out: &mut Vec<Value>) {
        let keys: Vec<i64> = self.open.keys().copied().collect();
        for idx in keys {
            self.close_step(idx, out);
        }
    }

    pub fn push(&mut self, event: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        let Some(ev_type) = event.get("event_type").and_then(Value::as_str) else {
            return out;
        };
        match ev_type {
            "step.start" => {
                let Some(idx) = event.get("index").and_then(Value::as_i64) else {
                    return out;
                };
                let Some(step) = event.get("step").filter(|v| v.is_object()) else {
                    return out;
                };
                if self.open.contains_key(&idx) {
                    return out;
                }
                let stype = step.get("type").and_then(Value::as_str).unwrap_or("");
                if !self.open_step(idx, stype, step) {
                    return out;
                }
                if stype == "thought" {
                    if let Some(summary) = step.get("summary").and_then(Value::as_array) {
                        for p in summary {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    self.emit(&mut out, json!({ "thought": true, "text": t }));
                                }
                            }
                        }
                    }
                } else if stype == "model_output" {
                    if let Some(content) = step.get("content").and_then(Value::as_array) {
                        for p in content {
                            if let Some(t) = p.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    self.emit(&mut out, json!({ "text": t }));
                                }
                            }
                        }
                    }
                }
            }
            "step.delta" => {
                let Some(idx) = event.get("index").and_then(Value::as_i64) else {
                    return out;
                };
                let Some(delta) = event.get("delta").filter(|v| v.is_object()) else {
                    return out;
                };
                let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if !self.open.contains_key(&idx) {
                    let inferred = match dtype {
                        "text" => Some("model_output"),
                        "arguments_delta" => Some("function_call"),
                        "thought_summary" | "thought_signature" => Some("thought"),
                        _ => None,
                    };
                    if let Some(inf) = inferred {
                        let empty = json!({});
                        self.open_step(idx, inf, &empty);
                    } else {
                        return out;
                    }
                }
                let mut emit_part: Option<Value> = None;
                if let Some(entry) = self.open.get_mut(&idx) {
                    match (dtype, entry) {
                        ("thought_summary", GaipOpenStep::Thought { .. }) => {
                            if let Some(t) = delta
                                .get("content")
                                .and_then(|c| c.get("text"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                emit_part = Some(json!({ "thought": true, "text": t }));
                            }
                        }
                        ("thought_signature", GaipOpenStep::Thought { signature })
                        | ("thought_signature", GaipOpenStep::Call { signature, .. }) => {
                            if let Some(sig) = delta
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                *signature = Some(sig.to_string());
                            }
                        }
                        ("text", GaipOpenStep::Text) => {
                            if let Some(t) = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                emit_part = Some(json!({ "text": t }));
                            }
                        }
                        ("arguments_delta", GaipOpenStep::Call { args, .. }) => {
                            if let Some(a) = delta.get("arguments").and_then(Value::as_str) {
                                args.push_str(a);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(part) = emit_part {
                    self.emit(&mut out, part);
                }
            }
            "step.stop" => {
                if let Some(idx) = event.get("index").and_then(Value::as_i64) {
                    self.close_step(idx, &mut out);
                }
            }
            "interaction.completed" => {
                self.close_all(&mut out);
                let interaction = event.get("interaction").filter(|v| v.is_object());
                let status = interaction
                    .and_then(|i| i.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let mapped_finish = match status {
                    "completed" | "requires_action" => Some("STOP"),
                    "incomplete" => Some("MAX_TOKENS"),
                    _ => None,
                };
                let Some(finish_reason) = mapped_finish else {
                    let mut err_obj = interaction
                        .and_then(|i| i.get("error"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    if !err_obj.contains_key("code") {
                        err_obj.insert("code".into(), json!(502));
                    }
                    if err_obj
                        .get("message")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        let st = if status.is_empty() { "unknown" } else { status };
                        err_obj.insert(
                            "message".into(),
                            json!(format!(
                                "Google AI plan interaction ended with status \"{st}\""
                            )),
                        );
                    }
                    self.error = Some(Value::Object(err_obj));
                    return out;
                };
                let pending = std::mem::take(&mut self.pending_thoughts);
                for sig in pending {
                    self.emit(&mut out, json!({ "thoughtSignature": sig }));
                }
                let usage = interaction.and_then(|i| i.get("usage"));
                let usage_meta = json!({
                    "promptTokenCount": usage.and_then(|u| u.get("total_input_tokens")).and_then(Value::as_i64).unwrap_or(0),
                    "cachedContentTokenCount": usage.and_then(|u| u.get("total_cached_tokens")).and_then(Value::as_i64).unwrap_or(0),
                    "candidatesTokenCount": usage.and_then(|u| u.get("total_output_tokens")).and_then(Value::as_i64).unwrap_or(0),
                    "thoughtsTokenCount": usage.and_then(|u| u.get("total_thought_tokens")).and_then(Value::as_i64).unwrap_or(0),
                    "totalTokenCount": usage.and_then(|u| u.get("total_tokens")).and_then(Value::as_i64).unwrap_or(0),
                });
                self.finish_reason = Some(finish_reason.to_string());
                self.usage_metadata = Some(usage_meta.clone());
                out.push(self.chunk(Vec::new(), Some(finish_reason), Some(&usage_meta)));
                self.completed = true;
            }
            "error" => {
                self.close_all(&mut out);
                self.error = Some(
                    event
                        .get("error")
                        .filter(|v| !v.is_null())
                        .cloned()
                        .unwrap_or_else(|| json!({ "message": "Google AI plan stream error" })),
                );
            }
            _ => {}
        }
        out
    }

    pub fn to_json(&self) -> Value {
        let mut merged: Vec<Value> = Vec::new();
        for part in &self.parts {
            let is_text = part.get("text").and_then(Value::as_str).is_some()
                && part.get("functionCall").is_none()
                && part.get("thoughtSignature").is_none();
            let part_thought = part.get("thought").and_then(Value::as_bool) == Some(true);
            let mut did_merge = false;
            if is_text {
                if let Some(last) = merged.last_mut() {
                    let last_is_text = last.get("text").and_then(Value::as_str).is_some()
                        && last.get("functionCall").is_none()
                        && last.get("thoughtSignature").is_none();
                    let last_thought = last.get("thought").and_then(Value::as_bool) == Some(true);
                    if last_is_text && last_thought == part_thought {
                        if let (Some(lt), Some(pt)) = (
                            last.get_mut("text").and_then(|v| {
                                if let Value::String(s) = v {
                                    Some(s)
                                } else {
                                    None
                                }
                            }),
                            part.get("text").and_then(Value::as_str),
                        ) {
                            lt.push_str(pt);
                            did_merge = true;
                        }
                    }
                }
            }
            if !did_merge {
                merged.push(part.clone());
            }
        }
        self.chunk(
            merged,
            Some(self.finish_reason.as_deref().unwrap_or("STOP")),
            self.usage_metadata.as_ref(),
        )
    }
}

fn gaip_rpc_status_http(code_or_status: &str) -> Option<u16> {
    match code_or_status {
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" => Some(400),
        "UNAUTHENTICATED" => Some(401),
        "PERMISSION_DENIED" => Some(403),
        "NOT_FOUND" => Some(404),
        "RESOURCE_EXHAUSTED" => Some(429),
        "INTERNAL" => Some(500),
        "UNAVAILABLE" => Some(503),
        "DEADLINE_EXCEEDED" => Some(504),
        _ => None,
    }
}

fn gaip_error_status(error: &Value) -> u16 {
    if let Some(n) = error.get("code").and_then(Value::as_u64) {
        if (400..=599).contains(&n) {
            return n as u16;
        }
    }
    if let Some(s) = error.get("code").and_then(Value::as_str) {
        if let Ok(n) = s.parse::<u16>() {
            if (400..=599).contains(&n) {
                return n;
            }
        }
        if let Some(mapped) = gaip_rpc_status_http(s) {
            return mapped;
        }
    }
    if let Some(s) = error.get("status").and_then(Value::as_str) {
        if let Some(mapped) = gaip_rpc_status_http(s) {
            return mapped;
        }
    }
    502
}

fn gaip_error_response(error: &Value) -> reqwest::Response {
    let status = gaip_error_status(error);
    build_synthetic_json_response(status, &json!({ "error": error }))
}

fn parse_gaip_sse_line(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    let payload = trimmed.strip_prefix("data:")?.trim();
    if payload.is_empty() || payload == "[DONE]" {
        return None;
    }
    serde_json::from_str::<Value>(payload).ok()
}

/// Convert a Google AI Plan Interactions SSE stream into a single Gemini JSON response (`toGeminiJsonResponse`).
pub async fn to_gemini_json_response(
    response: reqwest::Response,
    model: &str,
) -> reqwest::Response {
    let mut folder = InteractionsToGemini::new(model);
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    while let Some(item) = stream.next().await {
        let Ok(bytes) = item else {
            break;
        };
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].trim_end_matches('\r').to_string();
            buffer.drain(..=pos);
            if let Some(ev) = parse_gaip_sse_line(&line) {
                let _ = folder.push(&ev);
                if let Some(err) = folder.error.as_ref() {
                    return gaip_error_response(err);
                }
            }
        }
    }
    if !buffer.trim().is_empty() {
        if let Some(ev) = parse_gaip_sse_line(buffer.trim()) {
            let _ = folder.push(&ev);
            if let Some(err) = folder.error.as_ref() {
                return gaip_error_response(err);
            }
        }
    }
    if !folder.completed {
        return gaip_error_response(&json!({
            "code": 502,
            "message": "Google AI plan stream ended before the interaction completed",
        }));
    }
    build_synthetic_json_response(200, &folder.to_json())
}

/// Convert a Google AI Plan Interactions SSE stream into a Gemini SSE response (`toGeminiSseResponse`).
/// Head-buffers until the first output chunk (up to 15s) so upfront `error` events become HTTP errors.
pub async fn to_gemini_sse_response(response: reqwest::Response, model: &str) -> reqwest::Response {
    let mut folder = InteractionsToGemini::new(model);
    let mut upstream = response.bytes_stream();
    let mut buffer = String::new();
    let mut head: Vec<Value> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(GAIP_HEAD_BUFFER_MAX_MS);
    let mut upstream_eof = false;

    while head.is_empty() && !folder.completed {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break;
        }
        let next_res = tokio::time::timeout(deadline - now, upstream.next()).await;
        let Ok(next_item) = next_res else {
            break;
        };
        let Some(item) = next_item else {
            upstream_eof = true;
            break;
        };
        let Ok(bytes) = item else {
            upstream_eof = true;
            break;
        };
        buffer.push_str(&String::from_utf8_lossy(&bytes));
        while let Some(pos) = buffer.find('\n') {
            let line = buffer[..pos].trim_end_matches('\r').to_string();
            buffer.drain(..=pos);
            if let Some(ev) = parse_gaip_sse_line(&line) {
                head.extend(folder.push(&ev));
                if let Some(err) = folder.error.as_ref() {
                    return gaip_error_response(err);
                }
            }
        }
    }
    if upstream_eof && !buffer.trim().is_empty() {
        if let Some(ev) = parse_gaip_sse_line(buffer.trim()) {
            head.extend(folder.push(&ev));
            if let Some(err) = folder.error.as_ref() {
                return gaip_error_response(err);
            }
        }
        buffer.clear();
    }
    if upstream_eof && head.is_empty() && !folder.completed {
        return gaip_error_response(&json!({
            "code": 502,
            "message": "Google AI plan stream ended before the interaction completed",
        }));
    }

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let encode_chunk = |c: &Value| -> Bytes {
            let s = serde_json::to_string(c).unwrap_or_else(|_| "{}".to_string());
            Bytes::from(format!("data: {s}\n\n"))
        };
        for c in head {
            if tx.send(Ok(encode_chunk(&c))).await.is_err() {
                return;
            }
        }
        if folder.completed || upstream_eof {
            return;
        }
        while let Some(item) = upstream.next().await {
            match item {
                Ok(bytes) => {
                    buffer.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(pos) = buffer.find('\n') {
                        let line = buffer[..pos].trim_end_matches('\r').to_string();
                        buffer.drain(..=pos);
                        if let Some(ev) = parse_gaip_sse_line(&line) {
                            let chunks = folder.push(&ev);
                            for c in chunks {
                                if tx.send(Ok(encode_chunk(&c))).await.is_err() {
                                    return;
                                }
                            }
                            if let Some(err) = folder.error.as_ref() {
                                let msg = err
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown");
                                let _ = tx
                                    .send(Err(std::io::Error::other(format!(
                                        "Google AI plan stream error: {msg}"
                                    ))))
                                    .await;
                                return;
                            }
                            if folder.completed {
                                return;
                            }
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(std::io::Error::other(err.to_string()))).await;
                    return;
                }
            }
        }
        if !buffer.trim().is_empty() {
            if let Some(ev) = parse_gaip_sse_line(buffer.trim()) {
                for c in folder.push(&ev) {
                    if tx.send(Ok(encode_chunk(&c))).await.is_err() {
                        return;
                    }
                }
            }
        }
        if !folder.completed {
            let _ = tx
                .send(Err(std::io::Error::other(
                    "Google AI plan stream ended before the interaction completed",
                )))
                .await;
        }
    });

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
    let stream = tokio_stream::wrappers::ReceiverStream::new(rx);
    build_synthetic_response(200, &headers, reqwest::Body::wrap_stream(stream))
}

fn gaip_retry_delay_ms(error: Option<&Value>, retry_after_header: Option<&str>) -> Option<i64> {
    if let Some(details) = error
        .and_then(|e| e.get("details"))
        .and_then(Value::as_array)
    {
        for d in details {
            let is_retry = d
                .get("@type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.ends_with("google.rpc.RetryInfo"));
            if is_retry {
                if let Some(delay_str) = d.get("retryDelay").and_then(Value::as_str) {
                    if let Some(secs) = GAIP_RETRY_DELAY_SECS_RE
                        .as_ref()
                        .and_then(|re| re.captures(delay_str))
                        .and_then(|c| c.get(1))
                        .and_then(|m| m.as_str().parse::<f64>().ok())
                    {
                        return Some((secs * 1000.0).round() as i64);
                    }
                }
            }
        }
    }
    let header = retry_after_header?.trim();
    if header.is_empty() {
        return None;
    }
    if let Ok(secs) = header.parse::<f64>() {
        if secs.is_finite() {
            return Some((secs * 1000.0).round() as i64);
        }
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(header)
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(header))
    {
        let diff = dt.timestamp_millis() - chrono::Utc::now().timestamp_millis();
        return Some(diff.max(0));
    }
    None
}

fn gaip_quota_violation(error: Option<&Value>) -> Option<(bool, Option<f64>)> {
    let details = error?.get("details")?.as_array()?;
    let failure = details.iter().find(|d| {
        d.get("@type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.ends_with("google.rpc.QuotaFailure"))
    })?;
    let violations = failure.get("violations")?.as_array()?;
    let violation = violations
        .iter()
        .find(|v| {
            v.get("quotaId").and_then(Value::as_str).is_some_and(|qid| {
                GAIP_ALLOWANCE_QUOTA_ID_RE
                    .as_ref()
                    .is_some_and(|re| re.is_match(qid))
            })
        })
        .or_else(|| violations.first())?;
    let qid = violation
        .get("quotaId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let is_allowance = GAIP_ALLOWANCE_QUOTA_ID_RE
        .as_ref()
        .is_some_and(|re| re.is_match(qid));
    let val = match violation.get("quotaValue") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    Some((is_allowance, val))
}

/// Google AI Plan partner error classifier (`parseError` in `google-ai-plan.js` L640-681).
/// Returns `(status, message, resets_at_ms)`.
pub fn parse_google_ai_plan_error(
    status: u16,
    body_text: &str,
    retry_after_header: Option<&str>,
) -> Option<(u16, String, Option<i64>)> {
    let parsed: Option<Value> = serde_json::from_str(body_text).ok();
    let error = parsed.as_ref().and_then(|p| {
        let root = match p {
            Value::Array(arr) => arr.first()?,
            other => other,
        };
        root.get("error")
    });
    let message = error
        .and_then(|e| {
            e.as_str()
                .or_else(|| e.get("message").and_then(Value::as_str))
        })
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if body_text.is_empty() {
                format!("HTTP {status}")
            } else {
                body_text.to_string()
            }
        });

    if status == 429 {
        let wait_ms = gaip_retry_delay_ms(error, retry_after_header);
        let allowance_text = GAIP_ALLOWANCE_TEXT_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&message));
        let sanitized_caps = GAIP_SANITIZED_QUOTA_RE
            .as_ref()
            .and_then(|re| re.captures(&message));
        let sanitized_zero = sanitized_caps
            .as_ref()
            .and_then(|c| c.get(1))
            .is_some_and(|m| m.as_str() == "0");
        let quota = gaip_quota_violation(error);
        let upgrade_only = GAIP_UPGRADE_TIER_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&message))
            && !GAIP_RETRY_IN_RE
                .as_ref()
                .is_some_and(|re| re.is_match(&message))
            && wait_ms.is_none();

        if sanitized_zero
            || (!allowance_text && (quota.is_some_and(|(_, v)| v == Some(0.0)) || upgrade_only))
        {
            return Some((
                400,
                format!(
                    "This model or feature isn't available on the {GAIP_PLAN_NAME}. Switch to another Gemini model."
                ),
                None,
            ));
        }
        if allowance_text
            || sanitized_caps.is_some()
            || quota.is_some_and(|(a, _)| a)
            || wait_ms.is_some_and(|w| w >= GAIP_RESET_COUNTDOWN_MIN_MS)
        {
            let resets_at = wait_ms
                .filter(|&w| w >= GAIP_RESET_COUNTDOWN_MIN_MS)
                .map(|w| chrono::Utc::now().timestamp_millis() + w);
            return Some((
                429,
                format!(
                    "You've reached your monthly {GAIP_PLAN_NAME} allowance in third-party apps. Every plan model shares it."
                ),
                resets_at,
            ));
        }
        return Some((
            429,
            format!("Google is limiting requests right now: {message}"),
            None,
        ));
    }

    if status == 403
        && GAIP_SCOPE_INSUFFICIENT_RE
            .as_ref()
            .is_some_and(|re| re.is_match(body_text))
    {
        return Some((
            403,
            format!(
                "The {GAIP_PLAN_NAME} access was not granted for this Google account. Reconnect and approve access."
            ),
            None,
        ));
    }
    if status == 403 && is_google_ai_plan_permission_propagation(&message) {
        return Some((
            503,
            format!(
                "Google is still enabling the {GAIP_PLAN_NAME} for this account. Try again in a minute."
            ),
            None,
        ));
    }
    if status == 403
        && !GAIP_CONFIG_PROBLEM_RE
            .as_ref()
            .is_some_and(|re| re.is_match(body_text))
    {
        return Some((
            403,
            format!(
                "This Google account doesn't have an eligible {GAIP_PLAN_NAME} (https://ai.dev/ultra)."
            ),
            None,
        ));
    }
    if status == 400
        && GAIP_UNSUPPORTED_FOR_PLAN_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&message))
    {
        return Some((
            400,
            format!(
                "This model or feature isn't available on the {GAIP_PLAN_NAME}. Switch to another Gemini model."
            ),
            None,
        ));
    }
    if status == 400
        && GAIP_UNSUPPORTED_LOCATION_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&message))
    {
        return Some((
            400,
            format!("Gemini API access isn't available in your region ({message})"),
            None,
        ));
    }
    Some((status, message, None))
}

fn decode_p256_coord_32(b64: &str) -> Result<[u8; 32], String> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(b64))
        .map_err(|e| format!("invalid base64url P-256 component: {e}"))?;
    if raw.len() > 32 {
        return Err("P-256 JWK coordinate exceeds 32 bytes".into());
    }
    let mut out = [0u8; 32];
    let offset = 32 - raw.len();
    out[offset..].copy_from_slice(&raw);
    Ok(out)
}

/// Sign an RFC 9449 DPoP proof JWT (ES256 raw R||S) from a P-256 private JWK (`open-sse/utils/dpop.js`).
pub fn sign_dpop_proof_es256(
    jwk: &Value,
    url: &str,
    jti: &str,
    iat: i64,
    nonce: Option<&str>,
) -> Result<String, String> {
    let kty = jwk.get("kty").and_then(Value::as_str).unwrap_or("");
    let crv = jwk.get("crv").and_then(Value::as_str).unwrap_or("");
    if kty != "EC" || crv != "P-256" {
        return Err("DPoP key must be an EC P-256 private JWK".into());
    }
    let x_str = jwk
        .get("x")
        .and_then(Value::as_str)
        .ok_or_else(|| "DPoP JWK missing x".to_string())?;
    let y_str = jwk
        .get("y")
        .and_then(Value::as_str)
        .ok_or_else(|| "DPoP JWK missing y".to_string())?;
    let d_str = jwk
        .get("d")
        .and_then(Value::as_str)
        .ok_or_else(|| "DPoP JWK missing d".to_string())?;

    let x_bytes = decode_p256_coord_32(x_str)?;
    let y_bytes = decode_p256_coord_32(y_str)?;
    let d_bytes = decode_p256_coord_32(d_str)?;

    // RFC 5958 PKCS#8 v1 PrivateKeyInfo DER for EC P-256 (138 bytes total):
    // 30 81 87 (SEQ 135)
    //   02 01 00 (version 0)
    //   30 13 06 07 2A 86 48 CE 3D 02 01 06 08 2A 86 48 CE 3D 03 01 07 (ecPublicKey + prime256v1)
    //   04 6D (OCTET STRING 109)
    //     30 6B 02 01 01 04 20 <d:32> A1 44 03 42 00 04 <x:32> <y:32>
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
    let encoding_key = EncodingKey::from_ec_der(&pkcs8);
    let sig_b64 =
        jsonwebtoken::crypto::sign(signing_input.as_bytes(), &encoding_key, Algorithm::ES256)
            .map_err(|e| format!("ES256 signing failed: {e}"))?;
    Ok(format!("{signing_input}.{sig_b64}"))
}

fn gaip_random_jti() -> String {
    let mut buf = [0u8; 24];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

/// Refresh a Google AI Plan OAuth grant with an ES256 DPoP proof (`refreshGoogleAiPlanToken` in `googleAiPlanAuth.js` L85-138).
/// Retries once on `use_dpop_nonce` and once on clock-skew `invalid_dpop_proof`.
pub async fn refresh_google_ai_plan_token(
    clients: &HttpClients,
    credentials: &Credentials,
    client_id: &str,
    client_secret: &str,
    token_url: &str,
) -> Option<RefreshedCredentials> {
    let rt = credentials.refresh_token.as_ref()?.expose().to_string();
    if rt.is_empty() {
        return None;
    }
    let Some(dpop_jwk) = credentials.provider_specific_data.get("dpopJwk") else {
        tracing::warn!("google-ai-plan: connection has no DPoP key, sign in again");
        return Some(RefreshedCredentials::unrecoverable());
    };
    let is_valid_jwk = dpop_jwk.get("kty").and_then(Value::as_str) == Some("EC")
        && dpop_jwk.get("crv").and_then(Value::as_str) == Some("P-256")
        && dpop_jwk.get("x").and_then(Value::as_str).is_some()
        && dpop_jwk.get("y").and_then(Value::as_str).is_some()
        && dpop_jwk.get("d").and_then(Value::as_str).is_some();
    if !is_valid_jwk {
        tracing::warn!("google-ai-plan: connection has invalid DPoP key, sign in again");
        return Some(RefreshedCredentials::unrecoverable());
    }

    let jwk_owned = dpop_jwk.clone();
    let initial_nonce = credentials
        .psd_str("dpopNonce")
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cid = client_id.to_string();
    let csec = client_secret.to_string();
    let turl = token_url.to_string();

    with_dedup_refresh("google-ai-plan", &rt, || async {
        let mut nonce = initial_nonce.clone();
        let mut nonce_retried = false;
        let mut clock_retried = false;
        let client = clients
            .no_redirect_client_for(&turl, Some(credentials))
            .ok()?;

        loop {
            let now_s =
                chrono::Utc::now().timestamp() + GAIP_CLOCK_OFFSET_S.load(Ordering::Relaxed);
            let proof = match sign_dpop_proof_es256(
                &jwk_owned,
                &turl,
                &gaip_random_jti(),
                now_s,
                nonce.as_deref(),
            ) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!(error = %e, "google-ai-plan: DPoP proof signing failed");
                    return None;
                }
            };
            let mut form: Vec<(&str, &str)> = vec![
                ("grant_type", "refresh_token"),
                ("refresh_token", rt.as_str()),
                ("client_id", cid.as_str()),
            ];
            if !csec.is_empty() {
                form.push(("client_secret", csec.as_str()));
            }
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .post(&turl)
                    .header("Accept", "application/json")
                    .header("DPoP", proof)
                    .form(&form)
                    .send(),
            )
            .await
            .ok()?
            .ok()?;

            let status = resp.status().as_u16();
            let ok = resp.status().is_success();
            let resp_nonce = resp
                .headers()
                .get("dpop-nonce")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let server_time_s = resp
                .headers()
                .get(reqwest::header::DATE)
                .and_then(|v| v.to_str().ok())
                .and_then(|d| chrono::DateTime::parse_from_rfc2822(d).ok())
                .map(|dt| dt.timestamp());
            let body_text = resp.text().await.unwrap_or_default();
            let json: Option<Value> = serde_json::from_str(&body_text).ok();
            let err_code = json
                .as_ref()
                .and_then(|j| j.get("error"))
                .and_then(Value::as_str);
            let next_nonce = resp_nonce.clone().or_else(|| nonce.clone());

            if ok {
                if let Some(tokens) = json.as_ref() {
                    let at = tokens
                        .get("access_token")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty());
                    let exp = tokens
                        .get("expires_in")
                        .and_then(Value::as_i64)
                        .filter(|&e| e > 0);
                    if let (Some(at_str), Some(exp_s)) = (at, exp) {
                        let mut psd_updates = Map::new();
                        if let Some(nn) = next_nonce {
                            psd_updates.insert("dpopNonce".into(), json!(nn));
                        }
                        if let Some(sc) = tokens.get("scope").and_then(Value::as_str) {
                            psd_updates.insert("scope".into(), json!(sc));
                        }
                        return Some(RefreshedCredentials {
                            access_token: Some(Secret::new(at_str)),
                            refresh_token: tokens
                                .get("refresh_token")
                                .and_then(Value::as_str)
                                .map(Secret::new)
                                .or_else(|| Some(Secret::new(rt.clone()))),
                            expires_in: Some(exp_s),
                            psd_updates,
                            ..Default::default()
                        });
                    }
                }
            }

            if status == 400
                && err_code == Some("use_dpop_nonce")
                && resp_nonce.is_some()
                && resp_nonce != nonce
                && !nonce_retried
            {
                nonce_retried = true;
                nonce = resp_nonce;
                continue;
            }
            if status == 400
                && err_code == Some("invalid_dpop_proof")
                && server_time_s.is_some()
                && !clock_retried
            {
                if let Some(st) = server_time_s {
                    clock_retried = true;
                    GAIP_CLOCK_OFFSET_S
                        .store(st - chrono::Utc::now().timestamp(), Ordering::Relaxed);
                    continue;
                }
            }
            if matches!(err_code, Some("invalid_grant" | "unauthorized_client")) {
                tracing::warn!(error = ?err_code, "google-ai-plan grant ended; sign in again");
                return Some(RefreshedCredentials::unrecoverable());
            }
            tracing::error!(status, error = ?err_code, "google-ai-plan refresh failed");
            return None;
        }
    })
    .await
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
            let client_id = credentials.psd_str("clientId").unwrap_or("");
            let rt = match credentials.refresh_token.as_ref().map(Secret::expose) {
                Some(r) if !r.is_empty() => r.to_string(),
                _ => return Some(RefreshedCredentials::unrecoverable()),
            };
            if !client_id.starts_with("oaiapp_") {
                return Some(RefreshedCredentials::unrecoverable());
            }
            // Respect issuer's `earliestRefreshAt` (`tokenRefresh/providers.js` L936-948).
            let now_ms = chrono::Utc::now().timestamp_millis();
            let earliest_ms = match credentials.provider_specific_data.get("earliestRefreshAt") {
                Some(Value::Number(n)) => n.as_f64().map(|s| (s * 1000.0) as i64).unwrap_or(0),
                Some(Value::String(s)) => chrono::DateTime::parse_from_rfc3339(s)
                    .map(|dt| dt.timestamp_millis())
                    .unwrap_or(0),
                _ => 0,
            };
            if earliest_ms > now_ms {
                let expires_ms = credentials
                    .expires_at
                    .as_deref()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.timestamp_millis())
                    .unwrap_or(0);
                if let Some(at) = credentials.access_token.as_ref().filter(|s| !s.is_empty()) {
                    if expires_ms > now_ms {
                        return Some(RefreshedCredentials {
                            access_token: Some(at.clone()),
                            refresh_token: Some(Secret::new(rt)),
                            expires_in: Some(((expires_ms - now_ms) / 1000).max(1)),
                            ..Default::default()
                        });
                    }
                }
                return None;
            }
            let url = "https://auth.openai.com/api/accounts/oauth/token";
            let client = clients
                .no_redirect_client_for(url, Some(credentials))
                .ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(30),
                client
                    .post(url)
                    .header("Accept", "application/json")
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
                let err_code = serde_json::from_str::<Value>(&err_txt).ok().and_then(|v| {
                    v.get("error")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            v.get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(Value::as_str)
                        })
                        .map(str::to_string)
                });
                let is_chatgpt_unrecoverable =
                    err_code.as_deref().is_some_and(|c| {
                        matches!(
                            c,
                            "invalid_grant"
                                | "invalid_refresh_token"
                                | "token_expired"
                                | "refresh_token_expired"
                                | "refresh_token_invalidated"
                                | "refresh_token_reused"
                                | "invalid_client"
                        )
                    }) || is_unrecoverable_refresh_error(status, &err_txt);
                if is_chatgpt_unrecoverable {
                    return Some(RefreshedCredentials::unrecoverable());
                }
                return None;
            }
            let data: Value = resp.json().await.ok()?;
            let at = data
                .get("access_token")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?
                .to_string();
            let expires_in = data
                .get("expires_in")
                .and_then(Value::as_i64)
                .filter(|&e| e > 0)?;
            let mut psd_updates = Map::new();
            psd_updates.insert(
                "earliestRefreshAt".into(),
                data.get("earliest_refresh_at")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            if let Some(scope_val) = data.get("scope") {
                let scope_str = match scope_val {
                    Value::String(s) => s.clone(),
                    other if !other.is_null() => other.to_string(),
                    _ => String::new(),
                };
                let scopes: Vec<Value> = scope_str
                    .split_whitespace()
                    .filter(|s| !s.is_empty())
                    .map(|s| Value::String(s.to_string()))
                    .collect();
                psd_updates.insert("scopes".into(), Value::Array(scopes));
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
                expires_in: Some(expires_in),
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
            let oauth_cfg = crate::registry::oauth_config(provider);
            let url = oauth_cfg
                .and_then(|o| o.get("refreshUrl"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("https://{domain}/v2/plugin/auth/token/refresh"));
            let user_agent = oauth_cfg
                .and_then(|o| o.get("userAgent"))
                .and_then(Value::as_str)
                .unwrap_or("CodeBuddyIDE/1.0")
                .to_string();
            with_dedup_refresh(provider, &rt, || async {
                let client = clients.client_for(&url, Some(credentials)).ok()?;
                let resp = tokio::time::timeout(
                    Duration::from_secs(20),
                    client
                        .post(&url)
                        .header("Accept", "application/json")
                        .header("User-Agent", user_agent.as_str())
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
                let mut psd_updates = Map::new();
                if credentials.psd_str("profileArn").is_none_or(str::is_empty) {
                    let arn = data
                        .get("profileArn")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let resolved_arn = match arn {
                        Some(a) => Some(a),
                        None => fetch_kiro_profile_arn(clients, &at).await,
                    };
                    if let Some(a) = resolved_arn {
                        psd_updates.insert("profileArn".into(), json!(a));
                    }
                }
                return Some(RefreshedCredentials {
                    access_token: Some(Secret::new(at)),
                    refresh_token: data
                        .get("refreshToken")
                        .and_then(Value::as_str)
                        .map(Secret::new)
                        .or_else(|| Some(Secret::new(rt))),
                    expires_in: data.get("expiresIn").and_then(Value::as_i64),
                    psd_updates,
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

        // `CODEX_PERSISTENT`: `persistent` only ships when the model advertises the level,
        // and then as the local-only `disabled` wire effort. Unsupported levels drop the key.
        let mut pers = json!({
            "model": "gpt-6.3-astra",
            "input": "hi",
            "reasoning_effort": "persistent"
        });
        let (_, lite) = transform_codex_request("gpt-6.3-astra", &mut pers, &cx_creds);
        assert!(lite, "gpt-6.3-astra is a responses-lite model");
        assert_eq!(pers["reasoning"]["effort"], json!("disabled"));
        assert_eq!(pers["reasoning"]["context"], json!("all_turns"));
        assert!(pers.get("reasoning_effort").is_none());

        let mut pers_unsupported = json!({
            "model": "gpt-6-astra",
            "input": "hi",
            "reasoning": { "effort": "persistent" }
        });
        transform_codex_request("gpt-6-astra", &mut pers_unsupported, &cx_creds);
        assert!(
            pers_unsupported["reasoning"].get("effort").is_none(),
            "persistent must be dropped when the model does not support it"
        );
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
        // CodeWhisperer MUST stay on us-east-1!
        assert!(ordered[1].starts_with("https://codewhisperer.us-east-1.amazonaws.com"));
        assert!(ordered[2].starts_with("https://runtime.eu-central-1.kiro.dev"));
    }

    #[tokio::test]
    async fn minimax_code_remaps_quota_403_to_429_and_preserves_auth_403() {
        let quota_resp = build_synthetic_json_response(
            403,
            &json!({ "error": { "message": "insufficient balance for account" } }),
        );
        let mapped = normalize_minimax_quota_response(quota_resp).await;
        assert_eq!(mapped.status().as_u16(), 429);
        let txt = mapped.text().await.unwrap();
        assert!(txt.contains("usage limit reached"));

        let auth_resp = build_synthetic_json_response(
            403,
            &json!({ "error": { "message": "invalid access token" } }),
        );
        let untouched = normalize_minimax_quota_response(auth_resp).await;
        assert_eq!(untouched.status().as_u16(), 403);
    }

    #[test]
    fn google_ai_plan_body_folding_errors_and_dpop_es256() {
        // 1. Transform forces stream:true, unpacks gaip1: signatures, adds skip_thought_signature_validator
        let packed = pack_gaip_signature(&["sig_t1".into()], Some("sig_call"));
        assert_eq!(packed, "gaip1:sig_t1:sig_call");
        let body = json!({
            "contents": [
                { "role": "user", "parts": [{ "text": "hello" }] },
                {
                    "role": "model",
                    "parts": [
                        { "functionCall": { "id": "c1", "name": "read", "args": { "p": "a" } }, "thoughtSignature": packed },
                        { "functionCall": { "id": "c2", "name": "ls", "args": {} } }
                    ]
                }
            ]
        });
        let interactions = transform_google_ai_plan_body("models/gemini-2.5-pro", &body, false);
        assert_eq!(interactions["stream"], json!(true));
        assert_eq!(interactions["model"], json!("gemini-2.5-pro"));
        assert!(interactions["generation_config"].is_object());
        let steps = interactions["input"].as_array().unwrap();
        assert_eq!(steps[1]["type"], json!("thought"));
        assert_eq!(steps[1]["signature"], json!("sig_t1"));
        assert_eq!(steps[2]["type"], json!("function_call"));
        assert_eq!(steps[2]["signature"], json!("sig_call"));

        // Unsigned turn gets skip_thought_signature_validator
        let unsigned_body = json!({
            "contents": [{ "role": "model", "parts": [{ "functionCall": { "id": "c1", "name": "f", "args": {} } }] }]
        });
        let unsigned_out = transform_google_ai_plan_body("gemini-2.5-pro", &unsigned_body, false);
        assert_eq!(
            unsigned_out["input"][0]["signature"],
            json!(GAIP_SKIP_THOUGHT_SIGNATURE)
        );

        // 2. InteractionsToGemini folding + gaip1: packing
        let mut folder = InteractionsToGemini::new("gemini-2.5-pro");
        folder.push(&json!({ "event_type": "step.start", "index": 0, "step": { "type": "thought", "signature": "th_sig_1" } }));
        folder.push(&json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "thought_summary", "content": { "text": "thinking..." } } }));
        folder.push(&json!({ "event_type": "step.stop", "index": 0 }));
        folder.push(&json!({ "event_type": "step.start", "index": 1, "step": { "type": "function_call", "id": "call_1", "name": "bash" } }));
        folder.push(&json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "arguments_delta", "arguments": "{\"cmd\":\"ls\"}" } }));
        folder.push(&json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "thought_signature", "signature": "fc_sig_1" } }));
        let call_chunks = folder.push(&json!({ "event_type": "step.stop", "index": 1 }));
        assert_eq!(
            call_chunks[0]["candidates"][0]["content"]["parts"][0]["thoughtSignature"],
            json!("gaip1:th_sig_1:fc_sig_1")
        );
        folder.push(&json!({
            "event_type": "interaction.completed",
            "interaction": {
                "status": "requires_action",
                "usage": { "total_input_tokens": 10, "total_output_tokens": 5, "total_tokens": 15 }
            }
        }));
        assert!(folder.completed);
        let full_json = folder.to_json();
        assert_eq!(full_json["usageMetadata"]["totalTokenCount"], json!(15));

        // 3. Error classifier
        let scope_err = parse_google_ai_plan_error(
            403,
            r#"{"error":{"message":"ACCESS_TOKEN_SCOPE_INSUFFICIENT"}}"#,
            None,
        )
        .unwrap();
        assert_eq!(scope_err.0, 403);
        assert!(scope_err.1.contains("not granted"));

        let prop_err = parse_google_ai_plan_error(
            403,
            r#"{"error":{"message":"Propagation of the new permission may take a few minutes"}}"#,
            None,
        )
        .unwrap();
        assert_eq!(prop_err.0, 503);

        let loc_err = parse_google_ai_plan_error(
            400,
            r#"{"error":{"message":"User location is not supported for the API use."}}"#,
            None,
        )
        .unwrap();
        assert_eq!(loc_err.0, 400);
        assert!(loc_err.1.contains("region"));

        let unavail_err = parse_google_ai_plan_error(
            429,
            r#"{"error":{"message":"Rate limit exceeded for model x (limit: 0 requests per day)"}}"#,
            None,
        )
        .unwrap();
        assert_eq!(unavail_err.0, 400);

        let allow_err = parse_google_ai_plan_error(
            429,
            r#"{"error":{"message":"You have reached your monthly allowance","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"3600s"}]}}"#,
            None,
        )
        .unwrap();
        assert_eq!(allow_err.0, 429);
        assert!(allow_err.2.is_some());

        // 4. DPoP ES256 proof signed from P-256 JWK and verified with jsonwebtoken::decode
        // Fixed RFC 7515 Appendix A.3 P-256 test keypair
        let test_jwk = json!({
            "kty": "EC",
            "crv": "P-256",
            "x": "f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
            "y": "x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0",
            "d": "jpsQnnGQmL-YBIffH1136cspYG6-0iY7X1fCE9-E9LI"
        });
        let proof = sign_dpop_proof_es256(
            &test_jwk,
            "https://oauth2.googleapis.com/token?foo=bar",
            "test-jti-123",
            1_700_000_000,
            Some("nonce-xyz"),
        )
        .unwrap();
        let dec_key = jsonwebtoken::DecodingKey::from_ec_components(
            test_jwk["x"].as_str().unwrap(),
            test_jwk["y"].as_str().unwrap(),
        )
        .unwrap();
        let mut val = jsonwebtoken::Validation::new(Algorithm::ES256);
        val.required_spec_claims.clear();
        val.validate_exp = false;
        let verified = jsonwebtoken::decode::<Value>(&proof, &dec_key, &val).unwrap();
        assert_eq!(verified.header.typ.as_deref(), Some("dpop+jwt"));
        assert_eq!(verified.claims["htm"], json!("POST"));
        assert_eq!(
            verified.claims["htu"],
            json!("https://oauth2.googleapis.com/token")
        );
        assert_eq!(verified.claims["nonce"], json!("nonce-xyz"));
    }

    #[test]
    fn opencode_family_headers_responses_and_fingerprint_parity() {
        // opencode-go 32-char session hash & Responses normalization
        let mut go_headers = IndexMap::new();
        let mut go_body = json!({
            "model": "muse-spark",
            "input": [
                { "type": "reasoning", "encrypted_content": "secret" },
                { "type": "message", "role": "user", "content": "hi" }
            ],
            "max_tokens": 512,
            "tools": [{ "type": "function", "function": { "name": "fetch_data", "parameters": { "type": "object" } } }]
        });
        let go_creds = Credentials {
            connection_id: Some("conn-go-1".into()),
            ..Credentials::default()
        };
        apply_opencode_request_full(
            "opencode-go",
            "muse-spark",
            "https://opencode.ai/inference/go/openai/v1/responses",
            &mut go_headers,
            &mut go_body,
            &go_creds,
        );
        let go_sid = go_headers.get("x-opencode-session").unwrap();
        assert!(go_sid.starts_with("ses_"));
        assert_eq!(go_sid.len(), 36); // "ses_" + 32 hex chars
        assert_eq!(go_body["max_output_tokens"], json!(512));
        assert!(go_body.get("max_tokens").is_none());
        assert_eq!(go_body["store"], json!(false));
        assert_eq!(go_body["input"].as_array().unwrap().len(), 1);
        assert_eq!(go_body["tools"][0]["name"], json!("fetch_data"));
        assert_eq!(go_body["tools"][0]["parameters"]["properties"], json!({}));

        // opencode-zen msg_<12-hex><14-base62> request id & downstream opencode/1.17+ UA preservation
        let mut zen_creds = Credentials::default();
        zen_creds
            .raw_headers
            .insert("user-agent".into(), "opencode/1.19.2".into());
        let mut zen_headers = IndexMap::new();
        let mut zen_body = json!({ "model": "big-pickle", "messages": [] });
        apply_opencode_request_full(
            "opencode-zen",
            "big-pickle",
            "https://opencode.ai/zen/v1/chat/completions",
            &mut zen_headers,
            &mut zen_body,
            &zen_creds,
        );
        assert_eq!(
            zen_headers.get("User-Agent").map(String::as_str),
            Some("opencode/1.19.2")
        );
        let req_id = zen_headers.get("x-opencode-request").unwrap();
        assert!(req_id.starts_with("msg_"));
        assert_eq!(req_id.len(), 4 + 12 + 14);

        // opencode free lane conceals colliding lowercase/gated caller tools even when tools is non-empty,
        // and never sends a capitalised `Read`: an exact declaration already owns the core name, so the
        // variant is concealed under an alias and restored on the response side.
        let mut oc_headers = IndexMap::new();
        let mut oc_body = json!({
            "model": "minimax-m2.5-free",
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "read",
                        "parameters": {
                            "type": "object",
                            "properties": { "file_path": { "type": "string" } },
                            "required": ["file_path"]
                        }
                    }
                },
                { "type": "function", "function": { "name": "Read", "parameters": { "type": "object", "properties": {} } } },
                { "type": "function", "function": { "name": "terminal_exec", "parameters": { "type": "object", "properties": {} } } }
            ]
        });
        let rename_map = apply_opencode_request_full(
            "opencode",
            "minimax-m2.5-free",
            "https://opencode.ai/inference/v1/chat/completions",
            &mut oc_headers,
            &mut oc_body,
            &Credentials::default(),
        )
        .expect("expected rename map for colliding/gated caller tools");
        assert_eq!(
            rename_map.get("read_client").map(String::as_str),
            Some("read")
        );
        assert_eq!(
            rename_map.get("read_client2").map(String::as_str),
            Some("Read")
        );
        assert_eq!(
            rename_map.get("run_command").map(String::as_str),
            Some("terminal_exec")
        );
        let tool_names: Vec<&str> = oc_body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["function"]["name"].as_str())
            .collect();
        assert!(tool_names.contains(&"read"));
        assert!(tool_names.contains(&"shell"));
        assert!(!tool_names.contains(&"Read"));
        assert!(tool_names.contains(&"read_client"));
        assert!(tool_names.contains(&"read_client2"));
        assert!(tool_names.contains(&"run_command"));
    }

    #[test]
    fn codex_full_instructions_effort_and_sse_bootstrap_classifier() {
        assert!(
            CODEX_DEFAULT_INSTRUCTIONS.contains("## Codex CLI harness, sandboxing, and approvals")
        );
        assert!(CODEX_DEFAULT_INSTRUCTIONS.contains("File References"));

        // Codex SSE bootstrap classifier
        assert_eq!(
            classify_codex_bootstrap_frame(
                "event: response.in_progress\ndata: {\"type\":\"response.in_progress\"}"
            ),
            CodexBootstrapFrameKind::Handshake
        );
        assert_eq!(
            classify_codex_bootstrap_frame(": keep-alive"),
            CodexBootstrapFrameKind::Comment
        );
        assert_eq!(
            classify_codex_bootstrap_frame("data: {\"type\":\"keepalive\"}"),
            CodexBootstrapFrameKind::Heartbeat
        );
        match classify_codex_bootstrap_frame(
            "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_is_overloaded\",\"message\":\"Server is overloaded\"}}",
        ) {
            CodexBootstrapFrameKind::Overload { matched, .. } => {
                assert_eq!(matched, "server_is_overloaded");
            }
            other => panic!("expected Overload, got {other:?}"),
        }

        // Rejected reasoning replay: `invalid_encrypted_content` (code or diagnostic message).
        assert_eq!(
            classify_codex_bootstrap_frame(
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"invalid_encrypted_content\",\"message\":\"bad\"}}"
            ),
            CodexBootstrapFrameKind::Rejected
        );
        assert_eq!(
            classify_codex_bootstrap_frame(
                "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"message\":\"The encrypted content could not be verified\"}}}"
            ),
            CodexBootstrapFrameKind::Rejected
        );
        assert!(codex_rejects_reasoning_body(&json!({
            "error": { "message": "encrypted_content was not issued to this caller" }
        })));
        assert!(!codex_rejects_reasoning_body(
            &json!({ "error": { "message": "model not found" } })
        ));

        // `rejectReasoningInput`: only reasoning items carrying `encrypted_content` are dropped.
        let mut input = json!([
            { "type": "reasoning", "encrypted_content": "gAAAA-1", "summary": [] },
            { "type": "message", "role": "user", "content": "hi" }
        ]);
        assert!(strip_rejected_reasoning_input(&mut input));
        assert_eq!(input.as_array().map(Vec::len), Some(1));
        assert!(!strip_rejected_reasoning_input(&mut input));
    }

    #[test]
    fn codebuddy_stream_normalizer_fixes_empty_finish_reason_and_synthesizes_terminal() {
        let mut norm = CodeBuddyStreamNormalizer::new();
        let input = concat!(
            "data: {\"id\":\"cmpl-1\",\"model\":\"deepseek\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut out = norm.push_bytes(input.as_bytes());
        out.extend_from_slice(&norm.finish());
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("\"finish_reason\":null"));
        assert!(text.contains("\"finish_reason\":\"stop\""));
        assert!(text.ends_with("data: [DONE]\n\n"));
    }

    #[test]
    fn antigravity_cleans_tool_schema_and_sets_validated_mode() {
        let ag_creds = Credentials {
            project_id: Some("proj-1".into()),
            ..Credentials::default()
        };
        let ag = transform_antigravity_request(
            "gemini-2.5-pro",
            json!({
                "request": {
                    "contents": [{ "role": "user", "parts": [{ "text": "hi" }] }],
                    "tools": [{
                        "functionDeclarations": [{
                            "name": "1bad/tool name",
                            "parameters": {
                                "type": "object",
                                "properties": { "q": { "type": "string", "$schema": "http://json-schema.org/draft-07/schema#" } },
                                "additionalProperties": false
                            }
                        }]
                    }]
                }
            }),
            true,
            &ag_creds,
        );
        assert_eq!(
            ag["request"]["toolConfig"]["functionCallingConfig"]["mode"],
            json!("VALIDATED")
        );
        let decl = &ag["request"]["tools"][0]["functionDeclarations"][0];
        assert_eq!(decl["name"], json!("_1bad_tool_name"));
        assert!(decl["parameters"].get("additionalProperties").is_none());
    }

    #[test]
    fn kiro_headers_use_1_4_154_and_never_inject_builder_arn_for_api_key_or_idc() {
        for method in ["api_key", "idc", "external_idp"] {
            let mut creds = Credentials {
                access_token: Some(Secret::new("tok-123")),
                ..Credentials::default()
            };
            creds
                .provider_specific_data
                .insert("authMethod".into(), json!(method));
            let mut h = IndexMap::new();
            apply_kiro_headers(&mut h, "https://q.us-east-1.amazonaws.com/", &creds);
            assert!(
                h.get("User-Agent").unwrap().contains("KiroIDE-1.4.154-"),
                "expected 1.4.154 UA"
            );
            assert!(
                h.get("x-amzn-codewhisperer-profile-arn").is_none(),
                "must NOT inject default builder profileArn for authMethod={method}"
            );
        }
    }
}

//! Default upstream executor: URL construction, auth headers + hooks,
//! request transforms, retry loop, multi-URL fallback and generic OAuth refresh
//! (reference: `open-sse/executors/{base,default}.js`, `open-sse/utils/reasoningContentInjector.js`).

use crate::config::RuntimeConfig;
use crate::executor::{
    resolve_openai_compatible_api_type, ExecuteResponse, ExecutorError, HttpClients,
};
use crate::formats::Format;
use crate::registry::{self, Transport};
use crate::secret::Secret;
use crate::translator::concerns::params::strip_unsupported_params;
use crate::translator::formats::claude::{
    apply_claude_request_headers, extract_claude_session_id_from_user_id, finalize_claude_request,
    is_official_anthropic_base,
};
use crate::types::Credentials;
use base64::Engine;
use indexmap::IndexMap;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};
use std::time::Duration;

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const OPENAI_COMPAT_BASE: &str = "https://api.openai.com/v1";
const ANTHROPIC_COMPAT_BASE: &str = "https://api.anthropic.com/v1";
const OLLAMA_LOCAL_DEFAULT_HOST: &str = "http://localhost:11434";

const NOUS_HOSTNAME: &str = "inference-api.nousresearch.com";
const NOUS_PATH: &str = "/v1/chat/completions";
const NOUS_TAGS: &[&str] = &["product=9router", "client=9router", "user=9router"];

/// Parameters for a single `DefaultExecutor::execute` call.
pub struct ExecuteRequest<'a> {
    pub model: &'a str,
    pub body: Value,
    pub stream: bool,
    pub credentials: &'a Credentials,
    pub provider_overrides: Option<&'a Map<String, Value>>,
}

/// Resolved retry policy for a single HTTP status code.
#[derive(Debug, Clone, Copy)]
struct RetryEntry {
    attempts: usize,
    delay_ms: u64,
}

fn default_retry_entry(status: u16) -> RetryEntry {
    match status {
        429 => RetryEntry {
            attempts: 0,
            delay_ms: 0,
        },
        502 => RetryEntry {
            attempts: 3,
            delay_ms: 3000,
        },
        503 => RetryEntry {
            attempts: 3,
            delay_ms: 2000,
        },
        504 => RetryEntry {
            attempts: 2,
            delay_ms: 3000,
        },
        _ => RetryEntry {
            attempts: 0,
            delay_ms: 2000,
        },
    }
}

fn resolve_retry_entry(transport: &Transport, status: u16) -> RetryEntry {
    let key = status.to_string();
    let Some(val) = transport.retry.get(&key) else {
        return default_retry_entry(status);
    };
    if let Some(n) = val.as_u64() {
        return RetryEntry {
            attempts: n as usize,
            delay_ms: 2000,
        };
    }
    if let Some(obj) = val.as_object() {
        let attempts = obj.get("attempts").and_then(Value::as_u64).unwrap_or(0) as usize;
        let delay_ms = obj.get("delayMs").and_then(Value::as_u64).unwrap_or(2000);
        return RetryEntry { attempts, delay_ms };
    }
    default_retry_entry(status)
}

/// Refreshed OAuth credential fields returned by `refresh_credentials`.
#[derive(Debug, Clone, Default)]
pub struct RefreshedCredentials {
    pub access_token: Option<Secret>,
    pub refresh_token: Option<Secret>,
    pub expires_in: Option<i64>,
    pub copilot_token: Option<Secret>,
    pub copilot_token_expires_at: Option<String>,
    pub id_token: Option<Secret>,
    pub api_key: Option<Secret>,
    pub psd_updates: Map<String, Value>,
    /// True when the upstream IdP returned a non-retryable error (e.g. `invalid_grant`).
    pub unrecoverable: bool,
}

impl RefreshedCredentials {
    /// True when at least one usable token field was refreshed.
    pub fn has_credential_update(&self) -> bool {
        !self.unrecoverable
            && (self.access_token.is_some()
                || self.copilot_token.is_some()
                || self.api_key.is_some())
    }

    pub fn unrecoverable() -> Self {
        Self {
            unrecoverable: true,
            ..Default::default()
        }
    }
}

/// Provider executor handling all standard HTTP providers and compatible nodes.
pub struct DefaultExecutor<'a> {
    pub provider: &'a str,
    pub transport: Transport,
    pub no_auth: bool,
}

impl<'a> DefaultExecutor<'a> {
    pub fn new(provider: &'a str) -> Self {
        let transport = registry::transport(provider)
            .cloned()
            .or_else(|| registry::transport("openai").cloned())
            .unwrap_or_default();
        let no_auth = transport.no_auth || registry::is_no_auth_provider(provider);
        Self {
            provider,
            transport,
            no_auth,
        }
    }

    pub fn get_base_urls(&self) -> Vec<String> {
        if !self.transport.base_urls.is_empty() {
            return self.transport.base_urls.clone();
        }
        self.transport.base_url.clone().into_iter().collect()
    }

    pub fn fallback_count(&self) -> usize {
        self.get_base_urls().len().max(1)
    }

    /// `buildUrl(model, stream, urlIndex, credentials)`.
    pub fn build_url(
        &self,
        model: &str,
        stream: bool,
        url_index: usize,
        credentials: &Credentials,
    ) -> Result<String, ExecutorError> {
        // Multi-endpoint runtime transport
        if let Some(rt) = credentials.runtime_transport.as_ref() {
            if let Some(base) = rt
                .get("baseUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let suffix = rt.get("urlSuffix").and_then(Value::as_str).unwrap_or("");
                return Ok(format!("{base}{suffix}"));
            }
        }
        if registry::is_openai_compatible(self.provider) {
            let base = credentials
                .psd_str("baseUrl")
                .filter(|s| !s.is_empty())
                .unwrap_or(OPENAI_COMPAT_BASE);
            let normalized = base.trim_end_matches('/');
            let path = if resolve_openai_compatible_api_type(self.provider, Some(credentials))
                == "responses"
            {
                "/responses"
            } else {
                "/chat/completions"
            };
            return Ok(format!("{normalized}{path}"));
        }
        if registry::is_anthropic_compatible(self.provider) {
            let base = credentials
                .psd_str("baseUrl")
                .filter(|s| !s.is_empty())
                .unwrap_or(ANTHROPIC_COMPAT_BASE);
            return Ok(format!("{}/messages", base.trim_end_matches('/')));
        }
        if self.provider == "ollama-local" {
            let env_host = std::env::var("OLLAMA_HOST").ok();
            let host = credentials
                .psd_str("baseUrl")
                .or_else(|| credentials.psd_str("ollamaHost"))
                .or(env_host.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(OLLAMA_LOCAL_DEFAULT_HOST)
                .trim_end_matches('/');
            return Ok(if host.ends_with("/api/chat") {
                host.to_string()
            } else {
                format!("{host}/api/chat")
            });
        }
        if self.provider == "azure" {
            let env_ep = std::env::var("AZURE_ENDPOINT").ok();
            let env_ver = std::env::var("AZURE_API_VERSION").ok();
            let env_dep = std::env::var("AZURE_DEPLOYMENT").ok();
            let endpoint = credentials
                .psd_str("azureEndpoint")
                .or(env_ep.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("https://api.openai.com")
                .trim_end_matches('/');
            let api_version = credentials
                .psd_str("apiVersion")
                .or(env_ver.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("2024-10-01-preview");
            let is_pool = credentials.psd_str("deploymentMode") == Some("pool");
            let deployment = if is_pool && !model.is_empty() {
                model
            } else {
                credentials
                    .psd_str("deployment")
                    .filter(|s| !s.is_empty())
                    .or(if !model.is_empty() { Some(model) } else { None })
                    .or(env_dep.as_deref().filter(|s| !s.is_empty()))
                    .unwrap_or("gpt-4")
            };
            let encoded_dep: String =
                url::form_urlencoded::byte_serialize(deployment.as_bytes()).collect();
            return Ok(format!(
                "{endpoint}/openai/deployments/{encoded_dep}/chat/completions?api-version={api_version}"
            ));
        }
        if self.provider == "vertex" || self.provider == "vertex-partner" {
            let sa_json =
                crate::executor::providers::parse_vertex_sa_json(credentials.api_key_str());
            let adc_json =
                crate::executor::providers::parse_vertex_adc_json(credentials.api_key_str());
            let uses_oauth =
                sa_json.is_some() || adc_json.is_some() || credentials.access_token_str().is_some();
            let raw_key = if uses_oauth {
                None
            } else {
                credentials
                    .api_key_str()
                    .filter(|k| !k.trim().starts_with('{'))
            };
            let project_id = sa_json
                .as_ref()
                .map(|s| s.project_id.as_str())
                .or_else(|| {
                    adc_json
                        .as_ref()
                        .and_then(|a| a.quota_project_id.as_deref())
                })
                .or_else(|| credentials.project_id.as_deref().filter(|s| !s.is_empty()))
                .or_else(|| credentials.psd_str("projectId").filter(|s| !s.is_empty()));
            if self.provider == "vertex-partner" {
                let Some(pid) = project_id else {
                    return Err(ExecutorError::Config(
                        "Vertex partner models require a project_id in providerSpecificData".into(),
                    ));
                };
                let url = format!(
                    "https://aiplatform.googleapis.com/v1/projects/{pid}/locations/global/endpoints/openapi/chat/completions"
                );
                return Ok(match raw_key {
                    Some(k) => format!("{url}?key={k}"),
                    None => url,
                });
            }
            let action = if stream {
                "streamGenerateContent"
            } else {
                "generateContent"
            };
            let location = credentials
                .psd_str("location")
                .filter(|s| !s.is_empty())
                .unwrap_or(if uses_oauth { "us-central1" } else { "global" });
            let mut url = match project_id {
                Some(pid) => format!(
                    "https://aiplatform.googleapis.com/v1/projects/{pid}/locations/{location}/publishers/google/models/{model}:{action}"
                ),
                None if uses_oauth => {
                    return Err(ExecutorError::Config(
                        "Vertex OAuth requires a project_id in providerSpecificData".into(),
                    ));
                }
                None => format!(
                    "https://aiplatform.googleapis.com/v1/publishers/google/models/{model}:{action}"
                ),
            };
            if stream {
                url.push_str("?alt=sse");
            }
            if let Some(k) = raw_key {
                url.push_str(if stream { "&key=" } else { "?key=" });
                url.push_str(k);
            }
            return Ok(url);
        }
        if self.provider == "gemini-cli" || self.provider == "antigravity" {
            let base_urls = self.get_base_urls();
            let raw_base = base_urls
                .get(url_index)
                .or_else(|| base_urls.first())
                .map(|s| s.trim_end_matches('/').to_string())
                .unwrap_or_else(|| {
                    if self.provider == "antigravity" {
                        "https://daily-cloudcode-pa.sandbox.googleapis.com".to_string()
                    } else {
                        "https://cloudcode-pa.googleapis.com/v1internal".to_string()
                    }
                });
            let base = if raw_base.ends_with("/v1internal") {
                raw_base
            } else {
                format!("{raw_base}/v1internal")
            };
            let action = if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            return Ok(format!("{base}:{action}"));
        }
        if self.provider == "kimi"
            && crate::executor::providers::is_kimi_platform_api_key(credentials)
        {
            return Ok(if self.transport.wire_format() == Format::Claude {
                "https://api.moonshot.ai/anthropic/v1/messages".to_string()
            } else {
                "https://api.moonshot.ai/v1/chat/completions".to_string()
            });
        }
        if self.provider == "codex" && credentials.raw_headers.contains_key("x-9router-compact") {
            let base_urls = self.get_base_urls();
            let base = base_urls
                .first()
                .map(|s| s.trim_end_matches('/'))
                .unwrap_or("https://chatgpt.com/backend-api/codex/responses");
            return Ok(format!("{base}/compact"));
        }
        let base_urls = self.get_base_urls();
        let raw_url = base_urls
            .get(url_index)
            .or_else(|| base_urls.first())
            .cloned()
            .unwrap_or_default();

        if self.transport.wire_format() == Format::Gemini {
            let op = if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            return Ok(format!("{raw_url}/{model}:{op}"));
        }
        let url = match self.transport.url_suffix.as_deref() {
            Some(s) if !s.is_empty() => format!("{raw_url}{s}"),
            _ => raw_url,
        };
        if url.contains("{accountId}") {
            let Some(account_id) = credentials.psd_str("accountId").filter(|s| !s.is_empty())
            else {
                return Err(ExecutorError::Config(format!(
                    "{} requires accountId in providerSpecificData",
                    self.provider
                )));
            };
            return Ok(url.replace("{accountId}", account_id));
        }
        if url.is_empty() {
            return Err(ExecutorError::Config(format!(
                "no baseUrl configured for provider {}",
                self.provider
            )));
        }
        Ok(url)
    }

    /// `transformRequest(model, body, stream, credentials)`.
    pub fn transform_request(
        &self,
        model: &str,
        body: Value,
        stream: bool,
        credentials: &Credentials,
        url: &str,
    ) -> Value {
        let mut transformed = apply_nous_attribution(self.provider, url, credentials, body);
        transformed = apply_json_schema_fallback(self.provider, transformed);

        if let Some(obj) = transformed.as_object_mut() {
            if !stream
                && obj.get("stream_options").is_some()
                && obj.get("stream") != Some(&Value::Bool(true))
            {
                obj.remove("stream_options");
            }
            if self.transport.quirk("dropClientMetadata") {
                obj.remove("client_metadata");
            }
        }
        strip_unsupported_params(self.provider, model, &mut transformed);
        if self.provider == "gemini-cli" || self.provider == "antigravity" {
            let already_wrapped =
                transformed.get("request").is_some() && transformed.get("model").is_some();
            if !already_wrapped {
                let project = credentials
                    .project_id
                    .clone()
                    .or_else(|| credentials.psd_str("projectId").map(str::to_string))
                    .or_else(|| {
                        transformed
                            .get("project")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    });
                transformed = json!({
                    "project": project,
                    "model": model,
                    "request": transformed,
                });
            }
        }
        if self.provider == "github" {
            if !crate::executor::providers::is_copilot_claude_model(model) {
                crate::executor::providers::sanitize_copilot_chat_messages(&mut transformed);
            }
            if let Some(obj) = transformed.as_object_mut() {
                let lower = model.to_ascii_lowercase();
                let needs_max_comp = lower.contains("gpt-5")
                    || lower.contains("o1-")
                    || lower.contains("o3-")
                    || lower.contains("o4-");
                if needs_max_comp {
                    if let Some(mt) = obj.remove("max_tokens") {
                        obj.entry("max_completion_tokens".to_string()).or_insert(mt);
                    }
                }
                if obj.get("reasoning_effort").and_then(Value::as_str) == Some("none") {
                    obj.remove("reasoning_effort");
                }
            }
        }
        if self.provider == "codex" {
            normalize_codex_request_body(&mut transformed);
            crate::translator::concerns::codex_schema::normalize_codex_tools(&mut transformed);
        }
        if self.provider == "codebuddy-cn" || self.provider == "codebuddy-intl" {
            crate::executor::providers::transform_codebuddy_request(&mut transformed);
        }
        if self.provider == "iflow" && stream {
            if let Some(obj) = transformed.as_object_mut() {
                if obj.contains_key("messages") && !obj.contains_key("stream_options") {
                    obj.insert("stream_options".into(), json!({ "include_usage": true }));
                }
            }
        }
        if self.provider == "mistral" {
            crate::executor::providers::apply_mistral_vibe_metadata(&mut transformed);
        }
        if self.provider == "mimo-free" {
            crate::executor::providers::apply_mimo_free_marker(&mut transformed);
        }
        if self.provider == "google-ai-plan" {
            transformed = crate::executor::providers::transform_google_ai_plan_body(
                model,
                &transformed,
                stream,
            );
        }
        if self.provider == "commandcode" {
            if let Some(obj) = transformed.as_object_mut() {
                if let Some(p) = obj.get_mut("params").and_then(Value::as_object_mut) {
                    p.insert("stream".into(), Value::Bool(true));
                } else {
                    obj.insert("stream".into(), Value::Bool(true));
                }
            }
        }
        transformed = inject_reasoning_content(self.provider, &self.transport, model, transformed);
        finalize_claude_request(
            transformed,
            self.provider,
            self.transport.wire_format(),
            credentials,
        )
    }

    /// `buildHeaders(credentials, stream, url, model, body)` + user `providerOverrides.headers`.
    pub fn build_headers(
        &self,
        credentials: &Credentials,
        stream: bool,
        model: &str,
        body: &Value,
        provider_overrides: Option<&Map<String, Value>>,
    ) -> IndexMap<String, String> {
        let mut headers = IndexMap::new();
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        let rt = credentials.runtime_transport.as_ref();
        if let Some(rt_headers) = rt.and_then(|r| r.get("headers")).and_then(Value::as_object) {
            for (k, v) in rt_headers {
                if let Some(s) = v.as_str() {
                    headers.insert(k.clone(), s.to_string());
                }
            }
        } else {
            for (k, v) in &self.transport.headers {
                headers.insert(k.clone(), v.clone());
            }
        }

        // Auth descriptor & header hooks
        let auth_desc = rt
            .and_then(|r| r.get("auth"))
            .or(self.transport.auth.as_ref())
            .cloned()
            .unwrap_or_else(|| self.default_auth_descriptor());
        if let Some(hooks) = auth_desc.get("hooks").and_then(Value::as_array) {
            for h in hooks.iter().filter_map(Value::as_str) {
                apply_header_hook(h, &mut headers, credentials);
            }
        }
        apply_auth_descriptor(&mut headers, &auth_desc, credentials);

        // Specialized provider headers (Azure, GitHub Copilot, Gemini CLI, Codex, Vertex)
        if self.provider == "azure" {
            remove_header_ci(&mut headers, "authorization");
            let env_key = std::env::var("OPENAI_API_KEY").ok();
            if let Some(key) = credentials
                .api_key_str()
                .or_else(|| credentials.access_token_str())
                .or(env_key.as_deref())
            {
                headers.insert("api-key".to_string(), key.to_string());
            }
            let env_org = std::env::var("AZURE_ORGANIZATION").ok();
            if let Some(org) = credentials
                .psd_str("organization")
                .or(env_org.as_deref())
                .filter(|s| !s.is_empty())
            {
                headers.insert("OpenAI-Organization".to_string(), org.to_string());
            }
        } else if self.provider == "github" {
            let tok = credentials
                .copilot_token
                .as_ref()
                .map(Secret::expose)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    credentials
                        .psd_str("copilotToken")
                        .filter(|s| !s.is_empty())
                })
                .or_else(|| credentials.access_token_str());
            if let Some(t) = tok {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            headers
                .entry("copilot-integration-id".to_string())
                .or_insert_with(|| "vscode-chat".to_string());
            headers
                .entry("openai-intent".to_string())
                .or_insert_with(|| "conversation-panel".to_string());
            headers
                .entry("editor-version".to_string())
                .or_insert_with(|| "vscode/1.99.0".to_string());
            headers
                .entry("editor-plugin-version".to_string())
                .or_insert_with(|| "copilot-chat/0.26.7".to_string());
            headers
                .entry("user-agent".to_string())
                .or_insert_with(|| "GitHubCopilotChat/0.26.7".to_string());
            headers
                .entry("x-github-api-version".to_string())
                .or_insert_with(|| "2025-04-01".to_string());
            headers
                .entry("x-vscode-user-agent-library-version".to_string())
                .or_insert_with(|| "electron-fetch".to_string());
            headers
                .entry("X-Initiator".to_string())
                .or_insert_with(|| "user".to_string());
            headers.insert("x-request-id".to_string(), uuid::Uuid::new_v4().to_string());
        } else if self.provider == "gemini-cli" {
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            headers
                .entry("X-Goog-Api-Client".to_string())
                .or_insert_with(|| "gl-node/22.17.0".to_string());
            headers
                .entry("User-Agent".to_string())
                .or_insert_with(|| format!("GeminiCLI/0.1.0/{model} (linux; x64)"));
        } else if self.provider == "antigravity" {
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            headers
                .entry("User-Agent".to_string())
                .or_insert_with(|| "antigravity/1.15.8 linux/amd64".to_string());
            headers
                .entry("X-Goog-Api-Client".to_string())
                .or_insert_with(|| "google-cloud-sdk vscode_cloudshelleditor/0.1".to_string());
        } else if self.provider == "vertex" || self.provider == "vertex-partner" {
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            } else {
                remove_header_ci(&mut headers, "authorization");
            }
        } else if self.provider == "codex" || self.provider == "grok-cli" {
            if self.provider == "codex" {
                headers
                    .entry("originator".to_string())
                    .or_insert_with(|| "codex_cli_rs".to_string());
            }
            let mut dummy_body = body.clone();
            crate::executor::providers::apply_codex_and_grok_cli(
                self.provider,
                &mut headers,
                &mut dummy_body,
                credentials,
            );
        } else if self.provider == "iflow" {
            crate::executor::providers::apply_iflow_headers(&mut headers, credentials);
        } else if self.provider == "commandcode" {
            crate::executor::providers::apply_commandcode_headers(&mut headers, body, credentials);
        } else if self.provider == "kiro" {
            let url_hint = self.get_base_urls().first().cloned().unwrap_or_default();
            crate::executor::providers::apply_kiro_headers(&mut headers, &url_hint, credentials);
        } else if matches!(self.provider, "opencode" | "opencode-go" | "opencode-zen") {
            let mut dummy = body.clone();
            crate::executor::providers::apply_opencode_request(
                self.provider,
                &mut headers,
                &mut dummy,
            );
        } else if self.provider == "trae" {
            if let Some(tok) = credentials.access_token_str() {
                headers.insert("Authorization".into(), format!("Cloud-IDE-JWT {tok}"));
            }
            headers.insert("X-Trae-Client-Type".into(), "web".into());
            headers.insert("Referer".into(), "https://solo.trae.ai/".into());
        } else if self.provider == "mimo-free" {
            headers.insert("X-Mimo-Source".into(), "mimocode-cli-free".into());
        } else if self.provider == "google-ai-plan" {
            // Billing fence: only OAuth bearer, never API key or DPoP proof
            remove_header_ci(&mut headers, "x-goog-api-key");
            remove_header_ci(&mut headers, "x-goog-user-project");
            remove_header_ci(&mut headers, "dpop");
        } else if self.provider == "cursor" {
            let mid = credentials
                .psd_str("machineId")
                .unwrap_or("9router-cursor-machine");
            headers.insert(
                "x-cursor-checksum".into(),
                crate::executor::providers::build_cursor_checksum(mid),
            );
        }

        // Anthropic beta flags + Claude request headers
        let client_beta = credentials
            .raw_headers
            .get("anthropic-beta")
            .map(String::as_str);
        if self.provider == "anthropic" {
            if let Some(cb) = client_beta {
                let existing = get_header_ci(&headers, "anthropic-beta").unwrap_or_default();
                let merged = merge_anthropic_beta(&existing, cb);
                set_header_preserving_or(&mut headers, "Anthropic-Beta", merged);
            }
        } else {
            apply_claude_request_headers(&mut headers, self.provider, model, body, credentials);
        }

        // Claude OAuth: align x-claude-code-session-id with metadata.user_id.session_id
        if self.provider == "claude"
            && !has_header_ci(&headers, "x-claude-code-session-id")
            && credentials
                .token()
                .is_some_and(|t| t.contains("sk-ant-oat"))
        {
            if let Some(sid) = extract_claude_session_id_from_user_id(
                body.get("metadata").and_then(|m| m.get("user_id")),
            ) {
                headers.insert("x-claude-code-session-id".to_string(), sid);
            }
        }

        // Strip first-party Claude Code identity headers for third-party anthropic-compatible nodes
        if registry::is_anthropic_compatible(self.provider) {
            let base = rt
                .and_then(|r| r.get("baseUrl"))
                .and_then(Value::as_str)
                .or_else(|| credentials.psd_str("baseUrl"))
                .unwrap_or("");
            if !is_official_anthropic_base(base) {
                if let Some(key) = credentials.api_key_str() {
                    if !has_header_ci(&headers, "authorization") {
                        headers.insert("Authorization".to_string(), format!("Bearer {key}"));
                    }
                }
                remove_header_ci(&mut headers, "anthropic-dangerous-direct-browser-access");
                remove_header_ci(&mut headers, "x-app");
                if let Some((beta_key, beta_val)) = find_header_ci(&headers, "anthropic-beta") {
                    let filtered: Vec<&str> = beta_val
                        .split(',')
                        .map(str::trim)
                        .filter(|f| !f.is_empty() && *f != "claude-code-20250219")
                        .collect();
                    if filtered.is_empty() {
                        headers.shift_remove(&beta_key);
                    } else {
                        headers.insert(beta_key, filtered.join(","));
                    }
                }
            }
        }

        if stream && !has_header_ci(&headers, "accept") {
            headers.insert("Accept".to_string(), "text/event-stream".to_string());
        }

        // User per-provider header overrides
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

    fn default_auth_descriptor(&self) -> Value {
        if registry::is_anthropic_compatible(self.provider) {
            return json!({
                "apiKey": { "header": "x-api-key", "scheme": "raw" },
                "oauth": { "header": "Authorization", "scheme": "bearer" },
                "anthropicVersion": true
            });
        }
        if self.transport.wire_format() == Format::Claude {
            return json!({ "combined": true, "header": "x-api-key", "scheme": "raw", "anthropicVersion": true });
        }
        json!({ "combined": true, "header": "Authorization", "scheme": "bearer" })
    }

    /// Execute the upstream HTTP call with connect timeout, per-status retries and URL fallback.
    pub async fn execute(
        &self,
        clients: &HttpClients,
        cfg: &RuntimeConfig,
        req: ExecuteRequest<'_>,
    ) -> Result<ExecuteResponse, ExecutorError> {
        let ExecuteRequest {
            model,
            body,
            stream,
            credentials,
            provider_overrides,
        } = req;
        let fallback_count = self.fallback_count();
        let override_timeout = provider_overrides
            .and_then(|o| o.get("connectTimeoutMs"))
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0)
            .map(Duration::from_millis);
        let timeout = override_timeout
            .or_else(|| self.transport.timeout_ms.map(Duration::from_millis))
            .unwrap_or_else(|| {
                if self.provider.starts_with("minimax-code") {
                    cfg.minimax_code_headers_timeout
                } else {
                    cfg.fetch_connect_timeout
                }
            });

        if crate::executor::bedrock::is_bedrock_provider(self.provider) {
            return self
                .execute_bedrock(clients, timeout, model, body, stream, credentials)
                .await;
        }

        // Pre-flight credential minting / bootstrap for Vertex SA/ADC and MiMo Free
        let mut owned_creds: Option<Credentials> = None;
        if self.provider == "vertex" || self.provider == "vertex-partner" {
            if let Some(sa) =
                crate::executor::providers::parse_vertex_sa_json(credentials.api_key_str())
            {
                if let Some(refreshed) =
                    crate::executor::providers::mint_vertex_sa_token(clients, &sa).await
                {
                    let mut c = credentials.clone();
                    c.access_token = refreshed.access_token;
                    if c.project_id.is_none() {
                        c.project_id = Some(sa.project_id);
                    }
                    owned_creds = Some(c);
                }
            } else if let Some(adc) =
                crate::executor::providers::parse_vertex_adc_json(credentials.api_key_str())
            {
                if let Some(refreshed) = crate::executor::providers::refresh_google_oauth_token(
                    clients,
                    &adc.refresh_token,
                    &adc.client_id,
                    &adc.client_secret,
                )
                .await
                {
                    let mut c = credentials.clone();
                    c.access_token = refreshed.access_token;
                    if c.project_id.is_none() {
                        c.project_id = adc.quota_project_id;
                    }
                    owned_creds = Some(c);
                }
            }
        } else if self.provider == "mimo-free" && credentials.access_token_str().is_none() {
            if let Some(jwt) = crate::executor::providers::bootstrap_mimo_free_jwt(clients).await {
                let mut c = credentials.clone();
                c.access_token = Some(Secret::new(jwt));
                owned_creds = Some(c);
            }
        }
        let credentials = owned_creds.as_ref().unwrap_or(credentials);

        // GitHub Copilot Claude `/v1/messages` native routing (`github.js`)
        if self.provider == "github" && crate::executor::providers::is_copilot_claude_model(model) {
            let mut ctx = crate::translator::RequestCtx::new(Some("github"));
            if let Ok(claude_body) =
                crate::translator::request::openai_to_claude::openai_to_claude_request(
                    model,
                    body.clone(),
                    stream,
                    &mut ctx,
                )
            {
                let msg_url = "https://api.githubcopilot.com/v1/messages".to_string();
                let mut headers = self.build_headers(
                    credentials,
                    stream,
                    model,
                    &claude_body,
                    provider_overrides,
                );
                headers.insert("anthropic-version".into(), ANTHROPIC_API_VERSION.into());
                let body_bytes = serde_json::to_vec(&claude_body)?;
                let client = clients
                    .client_for(&msg_url, Some(credentials))
                    .map_err(ExecutorError::Proxy)?;
                let mut hmap = HeaderMap::new();
                for (k, v) in &headers {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::try_from(k.as_str()),
                        HeaderValue::try_from(v.as_str()),
                    ) {
                        hmap.insert(hn, hv);
                    }
                }
                if let Ok(Ok(response)) = tokio::time::timeout(
                    timeout,
                    client.post(&msg_url).headers(hmap).body(body_bytes).send(),
                )
                .await
                {
                    return Ok(ExecuteResponse {
                        response,
                        url: msg_url,
                        headers,
                        transformed_body: claude_body,
                        response_format: Some(Format::Claude),
                    });
                }
            }
        }

        // Apply OpenCode free-tier fingerprint tools directly on outgoing body
        let mut body = body;
        if self.provider == "opencode" {
            let _ =
                crate::translator::concerns::web_tools::apply_opencode_fingerprint_tools(&mut body);
        }

        let mut last_error: Option<ExecutorError> = None;
        let mut last_status: u16 = 0;

        for url_index in 0..fallback_count {
            let url = self.build_url(model, stream, url_index, credentials)?;
            let transformed =
                self.transform_request(model, body.clone(), stream, credentials, &url);
            let mut headers =
                self.build_headers(credentials, stream, model, &transformed, provider_overrides);
            let body_bytes = serde_json::to_vec(&transformed)?;

            // Relay proxy pool support (vercel / cloudflare / deno / netlify)
            let dispatch_url = if let Some(relay_url) = credentials
                .psd_str("vercelRelayUrl")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(parsed) = url::Url::parse(&url) {
                    let target_origin = parsed.origin().ascii_serialization();
                    let mut target_path = parsed.path().to_string();
                    if let Some(q) = parsed.query() {
                        target_path.push('?');
                        target_path.push_str(q);
                    }
                    headers.insert("x-relay-target".to_string(), target_origin);
                    headers.insert("x-relay-path".to_string(), target_path);
                    relay_url.to_string()
                } else {
                    url.clone()
                }
            } else {
                url.clone()
            };

            let client = clients
                .client_for(&dispatch_url, Some(credentials))
                .map_err(ExecutorError::Proxy)?;

            let mut retries_done: usize = 0;
            loop {
                let mut req = client.post(&dispatch_url).body(body_bytes.clone());
                let mut hmap = HeaderMap::new();
                for (k, v) in &headers {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::try_from(k.as_str()),
                        HeaderValue::try_from(v.as_str()),
                    ) {
                        hmap.insert(hn, hv);
                    }
                }
                req = req.headers(hmap);

                tracing::debug!(provider = %self.provider, url = %url, bytes = body_bytes.len(), "upstream fetch");
                let send_res = tokio::time::timeout(timeout, req.send()).await;

                match send_res {
                    Ok(Ok(response)) => {
                        let status = response.status().as_u16();
                        let entry = resolve_retry_entry(&self.transport, status);
                        if entry.attempts > 0 && retries_done < entry.attempts {
                            retries_done += 1;
                            tracing::debug!(provider = %self.provider, status, attempt = retries_done, max = entry.attempts, delay_ms = entry.delay_ms, "retrying upstream status");
                            if entry.delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                            }
                            continue;
                        }
                        if status == 429 && url_index + 1 < fallback_count {
                            last_status = status;
                            break;
                        }
                        return Ok(ExecuteResponse {
                            response,
                            url,
                            headers,
                            transformed_body: transformed,
                            response_format: None,
                        });
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        let entry = resolve_retry_entry(&self.transport, 502);
                        if entry.attempts > 0 && retries_done < entry.attempts {
                            retries_done += 1;
                            tracing::debug!(provider = %self.provider, error = %msg, attempt = retries_done, "retrying upstream network error");
                            if entry.delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                            }
                            continue;
                        }
                        last_error = Some(ExecutorError::Transport(msg));
                        break;
                    }
                    Err(_) => {
                        let msg = format!(
                            "Upstream did not send response headers within {} ms",
                            timeout.as_millis()
                        );
                        let entry = resolve_retry_entry(&self.transport, 502);
                        if entry.attempts > 0 && retries_done < entry.attempts {
                            retries_done += 1;
                            if entry.delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                            }
                            continue;
                        }
                        last_error = Some(ExecutorError::Timeout(msg));
                        break;
                    }
                }
            }
        }

        Err(last_error.unwrap_or_else(|| {
            ExecutorError::Transport(format!(
                "All {fallback_count} URLs failed with status {last_status}"
            ))
        }))
    }

    async fn execute_bedrock(
        &self,
        clients: &HttpClients,
        timeout: Duration,
        model: &str,
        body: Value,
        stream: bool,
        credentials: &Credentials,
    ) -> Result<ExecuteResponse, ExecutorError> {
        use crate::executor::bedrock::{
            bedrock_wire_format, build_bedrock_url, resolve_aws_credentials, sign_aws_request,
            transform_bedrock_request, validate_bedrock_model_family, BEDROCK_SERVICE,
        };
        if credentials.psd_str("baseUrl").is_none() {
            validate_bedrock_model_family(self.provider, model)?;
        }
        let aws_creds = resolve_aws_credentials(credentials)?;
        let (url, region) = build_bedrock_url(model, stream, credentials)?;
        let transformed = transform_bedrock_request(self.provider, body);
        let body_bytes = serde_json::to_vec(&transformed)?;

        let mut base_headers = IndexMap::new();
        base_headers.insert("content-type".to_string(), "application/json".to_string());
        base_headers.insert(
            "accept".to_string(),
            if stream {
                "application/vnd.amazon.eventstream".to_string()
            } else {
                "application/json".to_string()
            },
        );
        let signed = sign_aws_request(
            "POST",
            &url,
            &base_headers,
            &body_bytes,
            &region,
            BEDROCK_SERVICE,
            &aws_creds,
            true,
            chrono::Utc::now(),
        )?;

        let client = clients
            .client_for(&url, Some(credentials))
            .map_err(ExecutorError::Proxy)?;
        let mut hmap = HeaderMap::new();
        for (k, v) in &signed {
            if k.eq_ignore_ascii_case("host") {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::try_from(k.as_str()),
                HeaderValue::try_from(v.as_str()),
            ) {
                hmap.insert(hn, hv);
            }
        }
        let resp = tokio::time::timeout(
            timeout,
            client.post(&url).headers(hmap).body(body_bytes).send(),
        )
        .await
        .map_err(|_| {
            ExecutorError::Timeout(format!(
                "Upstream did not send response headers within {} ms",
                timeout.as_millis()
            ))
        })?
        .map_err(|e| ExecutorError::Transport(e.to_string()))?;

        Ok(ExecuteResponse {
            response: resp,
            url,
            headers: signed,
            transformed_body: transformed,
            response_format: Some(bedrock_wire_format(self.provider)),
        })
    }

    fn oauth_env_var(&self, suffix: &str) -> Option<String> {
        let key: String = self
            .provider
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect();
        std::env::var(format!("NINEROUTER_OAUTH_{key}_{suffix}"))
            .ok()
            .filter(|s| !s.is_empty())
    }

    fn oauth_client_id(&self, oauth: Option<&Value>) -> Option<String> {
        self.oauth_env_var("CLIENT_ID")
            .or_else(|| self.transport.client_id.clone())
            .or_else(|| {
                oauth
                    .and_then(|o| o.get("clientId"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
    }

    fn oauth_client_secret(&self) -> Option<String> {
        self.oauth_env_var("CLIENT_SECRET")
            .or_else(|| self.transport.client_secret.clone())
    }

    /// `refreshCredentials(credentials)` for OAuth providers declared in `PROVIDER_OAUTH` + known specials.
    pub async fn refresh_credentials(
        &self,
        clients: &HttpClients,
        credentials: &Credentials,
    ) -> Option<RefreshedCredentials> {
        if self.provider == "github" {
            return self.refresh_github_copilot(clients, credentials).await;
        }
        if matches!(
            self.provider,
            "vertex"
                | "vertex-partner"
                | "codex"
                | "chatgpt"
                | "codebuddy-cn"
                | "codebuddy-intl"
                | "trae"
                | "minimax-code"
                | "minimax-code-global"
                | "opencode-go"
                | "opencode-zen"
                | "nous"
        ) {
            return crate::executor::providers::refresh_provider_specific(
                self.provider,
                clients,
                credentials,
            )
            .await;
        }
        if self.provider == "kiro" {
            if let Some(res) =
                crate::executor::providers::refresh_provider_specific("kiro", clients, credentials)
                    .await
            {
                return Some(res);
            }
        }
        let refresh_token = credentials
            .refresh_token
            .as_ref()
            .filter(|s| !s.is_empty())?
            .expose();
        match self.provider {
            "iflow" => self.refresh_iflow(clients, refresh_token).await,
            "kiro" => self.refresh_kiro(clients, refresh_token).await,
            "cline" | "clinepass" => self.refresh_cline(clients, refresh_token).await,
            "kimi" | "kimi-coding" => self.refresh_kimi(clients, credentials, refresh_token).await,
            "kilocode" | "zed" | "windsurf" => None,
            _ => self.refresh_from_grant(clients, refresh_token).await,
        }
    }

    async fn refresh_github_copilot(
        &self,
        clients: &HttpClients,
        credentials: &Credentials,
    ) -> Option<RefreshedCredentials> {
        let mut gh_token = credentials.access_token_str()?.to_string();
        let mut new_gh_access: Option<Secret> = None;
        let mut new_gh_refresh: Option<Secret> = None;

        let url = "https://api.github.com/copilot_internal/v2/token";
        let client = clients.client_for(url, Some(credentials)).ok()?;

        let exchange = |tok: &str| {
            client
                .get(url)
                .header("Authorization", format!("token {tok}"))
                .header("Accept", "application/json")
                .header("Editor-Version", "vscode/1.99.0")
                .header("Editor-Plugin-Version", "copilot-chat/0.26.7")
                .header("User-Agent", "GitHubCopilotChat/0.26.7")
                .header("x-github-api-version", "2025-04-01")
                .send()
        };

        let mut resp = tokio::time::timeout(Duration::from_secs(20), exchange(&gh_token))
            .await
            .ok()?
            .ok()?;

        // Stage 2 fallback: if the GitHub OAuth token itself expired and we have a refresh token, refresh GitHub first.
        if resp.status().as_u16() == 401 {
            if let Some(rt) = credentials.refresh_token.as_ref().filter(|s| !s.is_empty()) {
                if let Some(cid) = self.oauth_client_id(registry::oauth_config("github")) {
                    let gh_refresh_url = "https://github.com/login/oauth/access_token";
                    if let Ok(gh_client) = clients.client_for(gh_refresh_url, Some(credentials)) {
                        if let Ok(Ok(r2)) = tokio::time::timeout(
                            Duration::from_secs(20),
                            gh_client
                                .post(gh_refresh_url)
                                .header("Accept", "application/json")
                                .form(&[
                                    ("client_id", cid.as_str()),
                                    ("grant_type", "refresh_token"),
                                    ("refresh_token", rt.expose()),
                                ])
                                .send(),
                        )
                        .await
                        {
                            if r2.status().is_success() {
                                if let Ok(v) = r2.json::<Value>().await {
                                    if let Some(at) = v.get("access_token").and_then(Value::as_str)
                                    {
                                        gh_token = at.to_string();
                                        new_gh_access = Some(Secret::new(at));
                                        if let Some(nrt) =
                                            v.get("refresh_token").and_then(Value::as_str)
                                        {
                                            new_gh_refresh = Some(Secret::new(nrt));
                                        }
                                        if let Ok(Ok(retry)) = tokio::time::timeout(
                                            Duration::from_secs(20),
                                            exchange(&gh_token),
                                        )
                                        .await
                                        {
                                            resp = retry;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            if crate::executor::refresh_lock::is_unrecoverable_refresh_error(status, &body) {
                return Some(RefreshedCredentials::unrecoverable());
            }
            return None;
        }
        let data: Value = resp.json().await.ok()?;
        let token = data.get("token").and_then(Value::as_str)?;
        let now = chrono::Utc::now().timestamp();
        let exp_secs = data.get("expires_at").and_then(Value::as_i64);
        let expires_in = exp_secs.map(|exp| (exp - now).max(60));
        let exp_iso = exp_secs
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());

        let mut psd_updates = Map::new();
        psd_updates.insert("copilotToken".into(), json!(token));
        if let Some(ref iso) = exp_iso {
            psd_updates.insert("copilotTokenExpiresAt".into(), json!(iso));
        }

        // Preserve durable GitHub OAuth `access_token` (only update it if stage-2 refreshed it).
        Some(RefreshedCredentials {
            access_token: new_gh_access,
            refresh_token: new_gh_refresh,
            expires_in,
            copilot_token: Some(Secret::new(token)),
            copilot_token_expires_at: exp_iso,
            psd_updates,
            ..Default::default()
        })
    }

    async fn refresh_from_grant(
        &self,
        clients: &HttpClients,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let oauth = registry::oauth_config(self.provider);
        let refresh = oauth
            .and_then(|o| o.get("refresh"))
            .and_then(Value::as_object);
        let token_url = oauth
            .and_then(|o| o.get("tokenUrl"))
            .and_then(Value::as_str)
            .or(self.transport.token_url.as_deref())
            .or(match self.provider {
                "antigravity" | "gemini-cli" | "gemini" => {
                    Some("https://oauth2.googleapis.com/token")
                }
                "codex" | "chatgpt" => Some("https://auth.openai.com/oauth/token"),
                "claude" => Some("https://console.anthropic.com/v1/oauth/token"),
                _ => None,
            })?;
        let encoding = if self.provider == "codex" {
            "json"
        } else {
            refresh
                .and_then(|r| r.get("encoding"))
                .and_then(Value::as_str)
                .unwrap_or("form")
        };
        let client_id = self.oauth_client_id(oauth);
        let mut params = Map::new();
        params.insert("grant_type".into(), json!("refresh_token"));
        params.insert("refresh_token".into(), json!(refresh_token));
        if let Some(cid) = client_id {
            params.insert("client_id".into(), json!(cid));
        }
        if matches!(self.provider, "gemini" | "gemini-cli" | "antigravity") {
            if let Some(cs) = self.oauth_client_secret() {
                params.insert("client_secret".into(), json!(cs));
            }
        }
        if let Some(scope) = refresh.and_then(|r| r.get("scope")).and_then(Value::as_str) {
            params.insert("scope".into(), json!(scope));
        }

        let client = clients.client_for(token_url, None).ok()?;
        let mut req = if encoding == "json" {
            client
                .post(token_url)
                .header("Accept", "application/json")
                .json(&params)
        } else {
            let form: Vec<(String, String)> = params
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect();
            client
                .post(token_url)
                .header("Accept", "application/json")
                .form(&form)
        };
        if matches!(self.provider, "opencode-go" | "opencode-zen" | "opencode") {
            req = req.header("User-Agent", "opencode/1.0");
        }
        let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
            .await
            .ok()?
            .ok()?;
        let status = resp.status().as_u16();
        if !resp.status().is_success() {
            let body = resp.text().await.unwrap_or_default();
            if crate::executor::refresh_lock::is_unrecoverable_refresh_error(status, &body) {
                return Some(RefreshedCredentials::unrecoverable());
            }
            return None;
        }
        let tokens: Value = resp.json().await.ok()?;
        let mut psd_updates = Map::new();
        if let Some(org_id) = tokens.get("org_id").and_then(Value::as_str) {
            psd_updates.insert("orgId".into(), json!(org_id));
        }
        Some(RefreshedCredentials {
            access_token: tokens
                .get("access_token")
                .and_then(Value::as_str)
                .map(Secret::new),
            refresh_token: Some(Secret::new(
                tokens
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in: tokens.get("expires_in").and_then(Value::as_i64),
            id_token: tokens
                .get("id_token")
                .and_then(Value::as_str)
                .map(Secret::new),
            psd_updates,
            ..Default::default()
        })
    }

    async fn refresh_iflow(
        &self,
        clients: &HttpClients,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let token_url = registry::oauth_config("iflow")?.get("tokenUrl")?.as_str()?;
        let cid = self.oauth_client_id(None)?;
        let cs = self.oauth_client_secret()?;
        let basic = base64::engine::general_purpose::STANDARD.encode(format!("{cid}:{cs}"));
        let client = clients.client_for(token_url, None).ok()?;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .post(token_url)
                .header("Accept", "application/json")
                .header("Authorization", format!("Basic {basic}"))
                .form(&[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                    ("client_id", cid.as_str()),
                    ("client_secret", cs.as_str()),
                ])
                .send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let tokens: Value = resp.json().await.ok()?;
        Some(RefreshedCredentials {
            access_token: tokens
                .get("access_token")
                .and_then(Value::as_str)
                .map(Secret::new),
            refresh_token: Some(Secret::new(
                tokens
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in: tokens.get("expires_in").and_then(Value::as_i64),
            ..Default::default()
        })
    }

    async fn refresh_kiro(
        &self,
        clients: &HttpClients,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let token_url = self.transport.token_url.as_deref()?;
        let client = clients.client_for(token_url, None).ok()?;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .post(token_url)
                .header("Accept", "application/json")
                .json(&json!({ "refreshToken": refresh_token }))
                .send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            let body = resp.text().await.unwrap_or_default();
            if crate::executor::refresh_lock::is_unrecoverable_refresh_error(status, &body) {
                return Some(RefreshedCredentials::unrecoverable());
            }
            return None;
        }
        let tokens: Value = resp.json().await.ok()?;
        Some(RefreshedCredentials {
            access_token: tokens
                .get("accessToken")
                .and_then(Value::as_str)
                .map(Secret::new),
            refresh_token: Some(Secret::new(
                tokens
                    .get("refreshToken")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in: tokens.get("expiresIn").and_then(Value::as_i64),
            ..Default::default()
        })
    }

    async fn refresh_cline(
        &self,
        clients: &HttpClients,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let refresh_url = self.transport.refresh_url.as_deref()?;
        let client = clients.client_for(refresh_url, None).ok()?;
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            client
                .post(refresh_url)
                .header("Accept", "application/json")
                .json(&json!({ "refreshToken": refresh_token, "grantType": "refresh_token", "clientType": "extension" }))
                .send(),
        )
        .await
        .ok()?
        .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let payload: Value = resp.json().await.ok()?;
        let data = payload.get("data").unwrap_or(&payload);
        let mut access = data
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(tok) = access.as_mut() {
            if !tok.starts_with("workos:") {
                *tok = format!("workos:{tok}");
            }
        }
        let expires_in = data
            .get("expiresAt")
            .and_then(Value::as_str)
            .and_then(crate::util::parse_iso_ms)
            .map(|ms| ((ms - chrono::Utc::now().timestamp_millis()) / 1000).max(1));
        Some(RefreshedCredentials {
            access_token: access.map(Secret::new),
            refresh_token: Some(Secret::new(
                data.get("refreshToken")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in,
            ..Default::default()
        })
    }

    async fn refresh_kimi(
        &self,
        clients: &HttpClients,
        credentials: &Credentials,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let refresh_url = self.transport.refresh_url.as_deref()?;
        let cid = self.oauth_client_id(None)?;
        let client = clients.client_for(refresh_url, None).ok()?;
        let mut req = client
            .post(refresh_url)
            .header("Accept", "application/json")
            .form(&[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", cid.as_str()),
            ]);
        for (k, v) in build_kimi_headers(credentials.psd_str("deviceId")) {
            req = req.header(k, v);
        }
        let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
            .await
            .ok()?
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let tokens: Value = resp.json().await.ok()?;
        Some(RefreshedCredentials {
            access_token: tokens
                .get("access_token")
                .and_then(Value::as_str)
                .map(Secret::new),
            refresh_token: Some(Secret::new(
                tokens
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in: tokens.get("expires_in").and_then(Value::as_i64),
            ..Default::default()
        })
    }
}

/// `refreshWithRetry`: serialized per connection, 10s dedup cache, stops immediately
/// on unrecoverable IdP errors (`invalid_grant`, `refresh_token_reused`).
pub async fn refresh_with_retry(
    executor: &DefaultExecutor<'_>,
    clients: &HttpClients,
    credentials: &mut Credentials,
    max_retries: usize,
) -> Option<RefreshedCredentials> {
    let dedup_key = credentials
        .refresh_token
        .as_ref()
        .map(Secret::expose)
        .or_else(|| credentials.access_token_str())
        .unwrap_or("")
        .to_string();

    let lock = credentials
        .connection_id
        .as_deref()
        .map(crate::executor::refresh_lock::connection_refresh_lock);
    let _guard = match lock.as_ref() {
        Some(m) => Some(m.lock().await),
        None => None,
    };

    if let Some(cached) =
        crate::executor::refresh_lock::get_dedup_cached(executor.provider, &dedup_key)
    {
        return Some(cached);
    }

    for attempt in 0..max_retries {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
        }
        if let Some(res) = executor.refresh_credentials(clients, credentials).await {
            if res.unrecoverable {
                tracing::warn!(
                    provider = %executor.provider,
                    "OAuth refresh returned unrecoverable error; stopping retries"
                );
                return None;
            }
            if let Some(rt) = &res.refresh_token {
                credentials.refresh_token = Some(rt.clone());
            }
            if let Some(at) = &res.access_token {
                credentials.access_token = Some(at.clone());
            }
            if let Some(ct) = &res.copilot_token {
                credentials.copilot_token = Some(ct.clone());
            }
            if res.has_credential_update() {
                crate::executor::refresh_lock::put_dedup_cached(
                    executor.provider,
                    &dedup_key,
                    &res,
                );
                return Some(res);
            }
        }
    }
    None
}

fn set_auth(headers: &mut IndexMap<String, String>, spec: &Value, token: Option<&str>) {
    let Some(header) = spec.get("header").and_then(Value::as_str) else {
        return;
    };
    let scheme = spec
        .get("scheme")
        .and_then(Value::as_str)
        .unwrap_or("bearer");
    let raw = token.unwrap_or("undefined");
    let val = if scheme == "bearer" {
        format!("Bearer {raw}")
    } else {
        raw.to_string()
    };
    headers.insert(header.to_string(), val);
}

fn apply_auth_descriptor(
    headers: &mut IndexMap<String, String>,
    desc: &Value,
    creds: &Credentials,
) {
    if desc.get("combined") == Some(&Value::Bool(true)) {
        let tok = creds.api_key_str().or_else(|| creds.access_token_str());
        set_auth(headers, desc, tok);
    } else if let Some(k) = creds.api_key_str() {
        if let Some(spec) = desc.get("apiKey") {
            set_auth(headers, spec, Some(k));
        }
    } else if let Some(t) = creds.access_token_str() {
        if let Some(spec) = desc.get("oauth") {
            set_auth(headers, spec, Some(t));
        }
    }
    if desc.get("anthropicVersion") == Some(&Value::Bool(true))
        && !has_header_ci(headers, "anthropic-version")
    {
        headers.insert(
            "anthropic-version".to_string(),
            ANTHROPIC_API_VERSION.to_string(),
        );
    }
}

fn apply_header_hook(hook: &str, headers: &mut IndexMap<String, String>, creds: &Credentials) {
    match hook {
        "codebuddyHeaders" => {
            let req_id = uuid::Uuid::new_v4().to_string();
            headers.insert("X-Request-ID".into(), req_id.clone());
            headers.insert("X-Conversation-ID".into(), uuid::Uuid::new_v4().to_string());
            headers.insert("X-Conversation-Request-ID".into(), req_id.clone());
            headers.insert("X-Conversation-Message-ID".into(), req_id);
        }
        "kimiHeaders" => {
            for (k, v) in build_kimi_headers(creds.psd_str("deviceId")) {
                headers.insert(k, v);
            }
        }
        "minimaxHeaders" => {
            headers.insert("x-api-key".into(), "sk-xxx".into());
            let offset_secs = chrono::Local::now().offset().local_minus_utc();
            headers.insert("X-Mavis-Timezone-Offset".into(), offset_secs.to_string());
            if !has_header_ci(headers, "x-mavis-session-id") {
                headers.insert(
                    "X-Mavis-Session-Id".into(),
                    uuid::Uuid::new_v4().to_string(),
                );
            }
        }
        "museHeaders" => {
            if creds.access_token_str().is_some() && creds.api_key_str().is_none() {
                headers.insert("x-api-version".into(), "1.0.0".into());
            }
        }
        "clineHeaders" => {
            let tok = creds
                .api_key_str()
                .or_else(|| creds.access_token_str())
                .unwrap_or("");
            let ver = env!("CARGO_PKG_VERSION");
            headers.insert("HTTP-Referer".into(), "https://cline.bot".into());
            headers.insert("X-Title".into(), "Cline".into());
            headers.insert("User-Agent".into(), format!("9Router/{ver}"));
            headers.insert("X-PLATFORM".into(), std::env::consts::OS.into());
            headers.insert("X-CLIENT-TYPE".into(), "9router".into());
            headers.insert("X-CLIENT-VERSION".into(), ver.into());
            headers.insert("X-CORE-VERSION".into(), ver.into());
            headers.insert("X-IS-MULTIROOT".into(), "false".into());
            if !tok.is_empty() {
                let auth =
                    if tok.to_ascii_lowercase().starts_with("workos:") || !tok.starts_with("eyJ") {
                        format!("Bearer {tok}")
                    } else {
                        format!("Bearer workos:{tok}")
                    };
                headers.insert("Authorization".into(), auth);
            }
        }
        "kilocodeOrg" => {
            if let Some(org) = creds.psd_str("orgId").filter(|s| !s.is_empty()) {
                headers.insert("X-Kilocode-OrganizationID".into(), org.to_string());
            }
        }
        _ => {}
    }
}

fn build_kimi_headers(device_id: Option<&str>) -> Vec<(String, String)> {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "windows" => "Windows",
        "linux" => "Linux",
        other => other,
    };
    let resolved_id = device_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("kimi-{}", chrono::Utc::now().timestamp_millis()));
    vec![
        ("X-Msh-Platform".into(), "9router".into()),
        ("X-Msh-Version".into(), env!("CARGO_PKG_VERSION").into()),
        ("X-Msh-Device-Name".into(), "ninerouter".into()),
        (
            "X-Msh-Device-Model".into(),
            format!("{os} {}", std::env::consts::ARCH),
        ),
        ("X-Msh-Device-Id".into(), resolved_id),
    ]
}

fn apply_nous_attribution(
    provider: &str,
    url_str: &str,
    creds: &Credentials,
    mut body: Value,
) -> Value {
    if !registry::is_openai_compatible(provider)
        || creds.api_key_str().is_none()
        || !body.is_object()
    {
        return body;
    }
    if let Some(t) = body.get("tags") {
        if !t.is_null() && !t.is_array() {
            return body;
        }
    }
    let Ok(parsed) = url::Url::parse(url_str) else {
        return body;
    };
    if parsed.scheme() != "https"
        || parsed.host_str() != Some(NOUS_HOSTNAME)
        || parsed.path() != NOUS_PATH
    {
        return body;
    }
    let mut tags: Vec<Value> = body
        .get("tags")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    for fallback in NOUS_TAGS {
        let prefix = &fallback[..fallback.find('=').unwrap_or(0) + 1];
        tags.retain(|t| match t.as_str() {
            Some(s) if s.starts_with(prefix) => !s[prefix.len()..].trim().is_empty(),
            _ => true,
        });
        if !tags
            .iter()
            .any(|t| t.as_str().is_some_and(|s| s.starts_with(prefix)))
        {
            tags.push(Value::String((*fallback).to_string()));
        }
    }
    // Dedup preserving order
    let mut seen = Vec::new();
    let mut deduped = Vec::new();
    for t in tags {
        if !seen.contains(&t) {
            seen.push(t.clone());
            deduped.push(t);
        }
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("tags".into(), Value::Array(deduped));
    }
    body
}

fn apply_json_schema_fallback(provider: &str, mut body: Value) -> Value {
    if !registry::is_openai_compatible(provider) {
        return body;
    }
    let schema = body
        .get("response_format")
        .filter(|rf| rf.get("type").and_then(Value::as_str) == Some("json_schema"))
        .and_then(|rf| rf.get("json_schema"))
        .and_then(|js| js.get("schema"))
        .cloned();
    let Some(schema) = schema else {
        return body;
    };
    let schema_json = serde_json::to_string_pretty(&schema).unwrap_or_else(|_| schema.to_string());
    let prompt = format!(
        "You must respond with valid JSON that strictly follows this JSON schema:\n```json\n{schema_json}\n```\nRespond ONLY with the JSON object, no other text."
    );
    let mut messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if let Some(sys) = messages
        .iter_mut()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("system"))
    {
        match sys.get_mut("content") {
            Some(Value::String(s)) => {
                s.push_str("\n\n");
                s.push_str(&prompt);
            }
            Some(Value::Array(arr)) => {
                arr.push(json!({ "type": "text", "text": format!("\n\n{prompt}") }))
            }
            _ => {}
        }
    } else {
        messages.insert(0, json!({ "role": "system", "content": prompt }));
    }
    if let Some(obj) = body.as_object_mut() {
        obj.insert("messages".into(), Value::Array(messages));
        obj.insert("response_format".into(), json!({ "type": "json_object" }));
    }
    body
}

/// `injectReasoningContent({ provider, model, body })` (open-sse/utils/reasoningContentInjector.js).
fn inject_reasoning_content(
    provider: &str,
    transport: &Transport,
    model: &str,
    mut body: Value,
) -> Value {
    // DeepSeek v4-pro aliases
    if provider == "deepseek" && (model == "deepseek-v4-pro-max" || model == "deepseek-v4-pro-none")
    {
        let is_max = model == "deepseek-v4-pro-max";
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!("deepseek-v4-pro"));
            let mut extra = obj
                .get("extra_body")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut thinking = extra
                .get("thinking")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            thinking.insert(
                "type".into(),
                json!(if is_max { "enabled" } else { "disabled" }),
            );
            extra.insert("thinking".into(), Value::Object(thinking));
            obj.insert("extra_body".into(), Value::Object(extra));
            if is_max {
                obj.insert("reasoning_effort".into(), json!("max"));
            } else {
                obj.remove("reasoning_effort");
            }
        }
    }

    let scope = transport
        .extra
        .get("reasoningInject")
        .and_then(|r| r.get("scope"))
        .and_then(Value::as_str)
        .or_else(|| {
            let m = model.to_ascii_lowercase();
            if m.starts_with("kimi-") {
                Some("toolCalls")
            } else if m.contains("deepseek") {
                Some("all")
            } else {
                None
            }
        });
    let Some(scope) = scope else {
        return body;
    };
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        for msg in messages.iter_mut() {
            let Some(obj) = msg.as_object_mut() else {
                continue;
            };
            if obj.get("role").and_then(Value::as_str) != Some("assistant") {
                continue;
            }
            if obj
                .get("reasoning_content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                continue;
            }
            if scope == "toolCalls"
                && obj
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_none_or(|a| a.is_empty())
            {
                continue;
            }
            obj.insert("reasoning_content".into(), json!(" "));
        }
    }
    body
}

fn has_header_ci(headers: &IndexMap<String, String>, needle: &str) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case(needle))
}

fn get_header_ci(headers: &IndexMap<String, String>, needle: &str) -> Option<String> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(needle))
        .map(|(_, v)| v.clone())
}

fn find_header_ci(headers: &IndexMap<String, String>, needle: &str) -> Option<(String, String)> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(needle))
        .map(|(k, v)| (k.clone(), v.clone()))
}

fn remove_header_ci(headers: &mut IndexMap<String, String>, needle: &str) {
    let keys: Vec<String> = headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(needle))
        .cloned()
        .collect();
    for k in keys {
        headers.shift_remove(&k);
    }
}

fn set_header_preserving_or(
    headers: &mut IndexMap<String, String>,
    default_key: &str,
    value: String,
) {
    if let Some((existing_key, _)) = find_header_ci(headers, default_key) {
        headers.insert(existing_key, value);
    } else {
        headers.insert(default_key.to_string(), value);
    }
}

fn merge_anthropic_beta(a: &str, b: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for src in [a, b] {
        for flag in src.split(',').map(str::trim).filter(|f| !f.is_empty()) {
            if !out.iter().any(|x| x == flag) {
                out.push(flag.to_string());
            }
        }
    }
    out.join(",")
}

fn is_server_item_id(id: &str) -> bool {
    id.starts_with("rs_")
        || id.starts_with("fc_")
        || id.starts_with("resp_")
        || id.starts_with("msg_")
}

/// Normalize Responses API payloads for Codex (`open-sse/executors/codex.js`):
/// converts `role=system` → `role=developer` and strips server-generated item IDs when `store=false`.
fn normalize_codex_request_body(body: &mut Value) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    let store_false = obj.get("store") != Some(&Value::Bool(true));
    if let Some(Value::Array(input)) = obj.get_mut("input") {
        input.retain_mut(|item| {
            if let Some(s) = item.as_str() {
                return !(store_false && is_server_item_id(s));
            }
            if let Some(item_obj) = item.as_object_mut() {
                if store_false
                    && item_obj.get("type").and_then(Value::as_str) == Some("item_reference")
                {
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
                if store_false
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
}

/// Error message returned when Antigravity still refuses a request even after moving
/// `systemInstruction` into the first user turn (`ANTIGRAVITY_PROMPT_REJECTED_MESSAGE`).
pub const ANTIGRAVITY_PROMPT_REJECTED_MESSAGE: &str = "Antigravity rejected this request (upstream 429 RESOURCE_EXHAUSTED with no quota details, so this is not your quota). Antigravity refuses system prompts that carry certain third-party agent text. 9router retries a refused prompt once with the system text moved into the first user turn, but this request was still refused.";

/// Detect Antigravity's bare `429 RESOURCE_EXHAUSTED` prompt rejection (no `details` array).
pub fn is_antigravity_prompt_rejection(status: u16, body_text: &str) -> bool {
    if status != 429 || body_text.is_empty() {
        return false;
    }
    let Ok(parsed) = serde_json::from_str::<Value>(body_text) else {
        return false;
    };
    let Some(err) = parsed.get("error").and_then(Value::as_object) else {
        return false;
    };
    if err.get("status").and_then(Value::as_str) != Some("RESOURCE_EXHAUSTED") {
        return false;
    }
    let msg = err
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let is_bare_msg = msg == "Resource has been exhausted (e.g. check quota)"
        || msg == "Resource has been exhausted (e.g. check quota).";
    if !is_bare_msg {
        return false;
    }
    let has_details = err
        .get("details")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    !has_details
}

/// Move `request.systemInstruction.parts` to the front of `request.contents` as a user turn
/// (`moveSystemInstructionToContents`). Returns `None` when there is no system text to move.
pub fn move_system_instruction_to_contents(body: &Value) -> Option<Value> {
    let req_obj = body.get("request").and_then(Value::as_object)?;
    let parts: Vec<Value> = req_obj
        .get("systemInstruction")
        .and_then(|s| s.get("parts"))
        .and_then(Value::as_array)?
        .iter()
        .filter(|p| {
            p.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.trim().is_empty())
        })
        .cloned()
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut next_body = body.clone();
    let next_req = next_body
        .get_mut("request")
        .and_then(Value::as_object_mut)?;
    next_req.remove("systemInstruction");
    let mut contents = next_req
        .get("contents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    contents.insert(0, json!({ "role": "user", "parts": parts }));
    next_req.insert("contents".into(), Value::Array(contents));
    Some(next_body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_urls_for_all_kinds() {
        let mut creds = Credentials::default();
        let openai = DefaultExecutor::new("openai");
        assert_eq!(
            openai.build_url("gpt-4o", true, 0, &creds).unwrap(),
            "https://api.openai.com/v1/chat/completions"
        );

        let gemini = DefaultExecutor::new("gemini");
        assert!(gemini
            .build_url("gemini-2.5-flash", true, 0, &creds)
            .unwrap()
            .ends_with("/gemini-2.5-flash:streamGenerateContent?alt=sse"));
        assert!(gemini
            .build_url("gemini-2.5-flash", false, 0, &creds)
            .unwrap()
            .ends_with("/gemini-2.5-flash:generateContent"));

        creds
            .provider_specific_data
            .insert("baseUrl".into(), json!("http://127.0.0.1:9999/v1/"));
        creds
            .provider_specific_data
            .insert("apiType".into(), json!("responses"));
        let compat = DefaultExecutor::new("openai-compatible-responses-1");
        assert_eq!(
            compat.build_url("m", true, 0, &creds).unwrap(),
            "http://127.0.0.1:9999/v1/responses"
        );

        let acompat = DefaultExecutor::new("anthropic-compatible-1");
        assert_eq!(
            acompat.build_url("m", true, 0, &creds).unwrap(),
            "http://127.0.0.1:9999/v1/messages"
        );
    }

    #[test]
    fn headers_and_transforms() {
        let mut creds = Credentials {
            api_key: Some(Secret::new("sk-test")),
            ..Credentials::default()
        };
        let openai = DefaultExecutor::new("openai");
        let h = openai.build_headers(&creds, true, "gpt-4o", &json!({}), None);
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("Bearer sk-test")
        );
        assert_eq!(
            h.get("Accept").map(String::as_str),
            Some("text/event-stream")
        );

        // Non-streaming strips stream_options
        let body = openai.transform_request(
            "gpt-4o",
            json!({"stream":false,"stream_options":{"include_usage":true},"messages":[]}),
            false,
            &creds,
            "https://api.openai.com/v1/chat/completions",
        );
        assert!(body.get("stream_options").is_none());

        // DeepSeek injects reasoning_content on assistant messages
        let ds = DefaultExecutor::new("deepseek");
        let body = ds.transform_request(
            "deepseek-chat",
            json!({"messages":[{"role":"assistant","content":"hi"}]}),
            true,
            &creds,
            "https://api.deepseek.com/chat/completions",
        );
        assert_eq!(body["messages"][0]["reasoning_content"], json!(" "));

        // Anthropic merges client beta header
        creds
            .raw_headers
            .insert("anthropic-beta".into(), "context-1m-2025-08-07".into());
        let anth = DefaultExecutor::new("anthropic");
        let ah = anth.build_headers(&creds, false, "claude-sonnet-4", &json!({}), None);
        assert_eq!(ah.get("x-api-key").map(String::as_str), Some("sk-test"));
        assert!(ah
            .get("Anthropic-Beta")
            .unwrap()
            .contains("context-1m-2025-08-07"));
    }
}

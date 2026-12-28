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

    pub fn get_base_urls_for(&self, credentials: &Credentials) -> Vec<String> {
        let urls = self.get_base_urls();
        if self.provider == "kiro" {
            return crate::executor::providers::ordered_kiro_base_urls(&urls, credentials);
        }
        urls
    }

    pub fn fallback_count(&self) -> usize {
        self.get_base_urls().len().max(1)
    }

    pub fn fallback_count_for(&self, credentials: &Credentials) -> usize {
        self.get_base_urls_for(credentials).len().max(1)
    }

    /// `buildUrl(model, stream, urlIndex, credentials)`.
    pub fn build_url(
        &self,
        model: &str,
        stream: bool,
        url_index: usize,
        credentials: &Credentials,
    ) -> Result<String, ExecutorError> {
        // OpenCode / OpenCode-Go / OpenCode-Zen model-specific route overrides
        if matches!(self.provider, "opencode" | "opencode-go" | "opencode-zen") {
            if let Some(oc_url) = crate::executor::providers::opencode_route_url(
                self.provider,
                model,
                credentials.runtime_transport.as_ref(),
            ) {
                return Ok(oc_url);
            }
        }
        // Xiaomi TokenPlan regional routing MUST run before runtime_transport["baseUrl"] (`xiaomi-tokenplan.js`).
        if self.provider == "xiaomi-tokenplan" {
            if let Some(xmtp_url) = crate::executor::providers::resolve_xiaomi_tokenplan_url(
                credentials,
                &self.transport,
            ) {
                return Ok(xmtp_url);
            }
        }
        // Moonshot Platform API key routing MUST run before runtime_transport["baseUrl"] and inspect
        // `runtime_transport.format` first (`kimi.js` L10-19).
        if self.provider == "kimi"
            && crate::executor::providers::is_kimi_platform_api_key(credentials)
        {
            let rt_fmt = credentials
                .runtime_transport
                .as_ref()
                .and_then(|rt| rt.get("format"))
                .and_then(Value::as_str);
            let effective_fmt = rt_fmt.unwrap_or_else(|| self.transport.wire_format().as_str());
            return Ok(match effective_fmt {
                "claude" => "https://api.moonshot.ai/anthropic/v1/messages".to_string(),
                "openai-responses" => "https://api.moonshot.ai/v1/responses".to_string(),
                _ => "https://api.moonshot.ai/v1/chat/completions".to_string(),
            });
        }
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
        if self.provider == "google-ai-plan" {
            let base = self
                .transport
                .base_url
                .as_deref()
                .unwrap_or("https://generativelanguage.googleapis.com/v1beta")
                .trim_end_matches('/');
            let path = self
                .transport
                .extra
                .get("interactionsPath")
                .and_then(Value::as_str)
                .unwrap_or("/interactions:createPerUserQuota");
            return Ok(format!("{base}{path}"));
        }
        if self.provider == "chatgpt" {
            return Ok(self
                .transport
                .base_url
                .clone()
                .unwrap_or_else(|| "https://api.openai.com/v1/responses".to_string()));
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
            let model_default_loc = crate::registry::find_model("vertex", model)
                .and_then(|m| m.extra.get("defaultLocation"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let location = credentials
                .psd_str("location")
                .filter(|s| !s.is_empty())
                .or(model_default_loc)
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
                        "https://daily-cloudcode-pa.googleapis.com".to_string()
                    } else {
                        "https://cloudcode-pa.googleapis.com/v1internal".to_string()
                    }
                });
            let base = if raw_base.ends_with("/v1internal") {
                raw_base
            } else {
                format!("{raw_base}/v1internal")
            };
            let force_non_stream = self.provider == "antigravity"
                && crate::executor::providers::is_antigravity_image_model(model);
            let action = if stream && !force_non_stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            return Ok(format!("{base}:{action}"));
        }
        if self.provider == "codex" && credentials.raw_headers.contains_key("x-9router-compact") {
            let base_urls = self.get_base_urls();
            let base = base_urls
                .first()
                .map(|s| s.trim_end_matches('/'))
                .unwrap_or("https://chatgpt.com/backend-api/codex/responses");
            return Ok(format!("{base}/compact"));
        }
        let base_urls = self.get_base_urls_for(credentials);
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
        self.transform_request_inner(model, body, stream, credentials, url)
            .0
    }

    fn transform_request_inner(
        &self,
        model: &str,
        body: Value,
        stream: bool,
        credentials: &Credentials,
        url: &str,
    ) -> (Value, Option<crate::executor::providers::GrokCliMeta>) {
        let mut transformed = apply_nous_attribution(self.provider, url, credentials, body);
        transformed = apply_json_schema_fallback(self.provider, transformed);
        let mut grok_meta: Option<crate::executor::providers::GrokCliMeta> = None;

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
        if self.provider == "antigravity" {
            transformed = crate::executor::providers::transform_antigravity_request(
                model,
                transformed,
                stream,
                credentials,
            );
        } else if self.provider == "gemini-cli" {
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
            let _ = crate::executor::providers::transform_codex_request(
                model,
                &mut transformed,
                credentials,
            );
        }
        if self.provider == "chatgpt" {
            if let Ok(prepared) =
                crate::executor::providers::prepare_chatgpt_request(model, transformed.clone())
            {
                transformed = prepared;
            }
        }
        if self.provider == "grok-cli" {
            grok_meta = Some(crate::executor::providers::transform_grok_cli_request(
                model,
                &mut transformed,
                credentials,
            ));
        }
        if self.provider == "codebuddy-cn" {
            crate::executor::providers::transform_codebuddy_request(&mut transformed);
        } else if self.provider == "codebuddy-intl" {
            crate::executor::providers::transform_codebuddy_intl_request(&mut transformed);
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
                true,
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
        if self.provider == "kimchi" {
            crate::executor::providers::transform_kimchi_request(model, &mut transformed);
        }
        let finalized = finalize_claude_request(
            transformed,
            self.provider,
            self.transport.wire_format(),
            credentials,
        );
        (finalized, grok_meta)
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
        let url_hint = self
            .get_base_urls_for(credentials)
            .first()
            .cloned()
            .unwrap_or_default();
        self.build_headers_for_url(
            credentials,
            stream,
            model,
            body,
            &url_hint,
            provider_overrides,
        )
    }

    /// URL-aware variant of `build_headers` (used by `execute` so Kiro/OpenCode get the exact URL).
    pub fn build_headers_for_url(
        &self,
        credentials: &Credentials,
        stream: bool,
        model: &str,
        body: &Value,
        url: &str,
        provider_overrides: Option<&Map<String, Value>>,
    ) -> IndexMap<String, String> {
        self.build_headers_for_url_inner(
            credentials,
            stream,
            model,
            body,
            url,
            provider_overrides,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)] // internal helper sharing header construction between execute() and standalone callers
    fn build_headers_for_url_inner(
        &self,
        credentials: &Credentials,
        stream: bool,
        model: &str,
        body: &Value,
        url: &str,
        provider_overrides: Option<&Map<String, Value>>,
        grok_meta: Option<&crate::executor::providers::GrokCliMeta>,
        skip_opencode_apply: bool,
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
        let is_kimi_platform = self.provider == "kimi"
            && crate::executor::providers::is_kimi_platform_api_key(credentials);
        if let Some(hooks) = auth_desc.get("hooks").and_then(Value::as_array) {
            for h in hooks.iter().filter_map(Value::as_str) {
                // Moonshot Platform API keys must not send Kimi CLI `X-Msh-*` hooks (`kimi.js`)
                if is_kimi_platform && h == "kimiHeaders" {
                    continue;
                }
                apply_header_hook(h, &mut headers, credentials);
            }
        }
        apply_auth_descriptor(&mut headers, &auth_desc, credentials);

        // Specialized provider headers (Azure, GitHub Copilot, Gemini CLI, Antigravity, Codex, etc.)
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
            let copilot_cfg = self
                .transport
                .extra
                .get("copilot")
                .and_then(Value::as_object);
            let vscode_ver = copilot_cfg
                .and_then(|c| c.get("vscodeVersion"))
                .and_then(Value::as_str)
                .unwrap_or("1.110.0");
            let chat_ver = copilot_cfg
                .and_then(|c| c.get("chatVersion"))
                .and_then(Value::as_str)
                .unwrap_or("0.38.0");
            let ua = copilot_cfg
                .and_then(|c| c.get("userAgent"))
                .and_then(Value::as_str)
                .unwrap_or("GitHubCopilotChat/0.38.0");
            let api_ver = copilot_cfg
                .and_then(|c| c.get("apiVersion"))
                .and_then(Value::as_str)
                .unwrap_or("2025-04-01");
            headers
                .entry("copilot-integration-id".to_string())
                .or_insert_with(|| "vscode-chat".to_string());
            headers
                .entry("openai-intent".to_string())
                .or_insert_with(|| "conversation-panel".to_string());
            headers
                .entry("editor-version".to_string())
                .or_insert_with(|| format!("vscode/{vscode_ver}"));
            headers
                .entry("editor-plugin-version".to_string())
                .or_insert_with(|| format!("copilot-chat/{chat_ver}"));
            headers
                .entry("user-agent".to_string())
                .or_insert_with(|| ua.to_string());
            headers
                .entry("x-github-api-version".to_string())
                .or_insert_with(|| api_ver.to_string());
            headers
                .entry("x-vscode-user-agent-library-version".to_string())
                .or_insert_with(|| "electron-fetch".to_string());
            headers
                .entry("X-Initiator".to_string())
                .or_insert_with(|| "user".to_string());
            headers
                .entry("anthropic-version".to_string())
                .or_insert_with(|| ANTHROPIC_API_VERSION.to_string());
            headers.insert(
                "Accept".to_string(),
                if stream {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            );
            headers.insert("x-request-id".to_string(), uuid::Uuid::new_v4().to_string());
        } else if self.provider == "gemini-cli" {
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            let cli_ver = self
                .transport
                .extra
                .get("cliVersion")
                .and_then(Value::as_str)
                .unwrap_or("0.34.0");
            let api_client = self
                .transport
                .extra
                .get("apiClient")
                .and_then(Value::as_str)
                .unwrap_or("google-genai-sdk/1.41.0 gl-node/v22.19.0");
            let arch = match std::env::consts::ARCH {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            };
            let os = match std::env::consts::OS {
                "windows" => "win32",
                "macos" => "darwin",
                other => other,
            };
            headers.insert("X-Goog-Api-Client".to_string(), api_client.to_string());
            headers.insert(
                "User-Agent".to_string(),
                format!("GeminiCLI/{cli_ver}/{model} ({os}; {arch}; terminal)"),
            );
            headers.insert(
                "Accept".to_string(),
                if stream {
                    "text/event-stream".to_string()
                } else {
                    "application/json".to_string()
                },
            );
        } else if self.provider == "antigravity" {
            // Antigravity IDE only sends Content-Type, Authorization, User-Agent, and Accept (when streaming).
            // Never inject X-Goog-Api-Client (antigravity.js L480-490).
            remove_header_ci(&mut headers, "x-goog-api-client");
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            let ua = self
                .transport
                .headers
                .get("User-Agent")
                .cloned()
                .unwrap_or_else(|| "antigravity/hub/2.33.0 darwin/arm64".to_string());
            headers.insert("User-Agent".to_string(), ua);
        } else if self.provider == "chatgpt" {
            headers.insert("Accept".to_string(), "text/event-stream".to_string());
            headers.insert("User-Agent".to_string(), "9Router".to_string());
            if let Some(tok) = credentials
                .access_token_str()
                .or_else(|| credentials.api_key_str())
            {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
        } else if self.provider == "vertex" || self.provider == "vertex-partner" {
            if let Some(t) = credentials.access_token_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            } else {
                remove_header_ci(&mut headers, "authorization");
            }
        } else if self.provider == "codex" {
            let sid = body
                .get("prompt_cache_key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    crate::translator::formats::session::resolve_session_id(
                        crate::translator::formats::session::SessionOpts {
                            headers: Some(&credentials.raw_headers),
                            body: Some(body),
                            connection_id: credentials.connection_id.as_deref(),
                            workspace_id: credentials.psd_str("workspaceId"),
                            scope: "codex",
                        },
                    )
                });
            let is_lite = body
                .get("input")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter()
                        .any(|i| i.get("type").and_then(Value::as_str) == Some("additional_tools"))
                });
            crate::executor::providers::apply_codex_headers(
                &mut headers,
                credentials,
                &sid,
                is_lite,
            );
        } else if self.provider == "grok-cli" {
            if let Some(meta) = grok_meta {
                crate::executor::providers::apply_grok_cli_headers(&mut headers, credentials, meta);
            } else {
                let meta = crate::executor::providers::peek_grok_cli_meta(model, body, credentials);
                crate::executor::providers::apply_grok_cli_headers(
                    &mut headers,
                    credentials,
                    &meta,
                );
            }
        } else if self.provider == "iflow" {
            // iFlow only sends Authorization when apiKey is configured (`iflow.js` L67-69)
            if credentials.api_key_str().is_none() {
                remove_header_ci(&mut headers, "authorization");
            }
            crate::executor::providers::apply_iflow_headers(&mut headers, credentials);
        } else if self.provider == "commandcode" {
            crate::executor::providers::apply_commandcode_headers(&mut headers, body, credentials);
        } else if self.provider == "kiro" {
            crate::executor::providers::apply_kiro_headers(&mut headers, url, credentials);
        } else if matches!(self.provider, "opencode" | "opencode-go" | "opencode-zen") {
            if !skip_opencode_apply {
                let mut dummy = body.clone();
                let _ = crate::executor::providers::apply_opencode_request_full(
                    self.provider,
                    model,
                    url,
                    &mut headers,
                    &mut dummy,
                    credentials,
                );
            }
        } else if self.provider == "trae" {
            if let Some(tok) = credentials.access_token_str() {
                headers.insert("Authorization".into(), format!("Cloud-IDE-JWT {tok}"));
            }
            headers.insert("X-Trae-Client-Type".into(), "web".into());
            headers.insert("X-Preferenced-Language".into(), "en".into());
            headers.insert("Referer".into(), "https://solo.trae.ai/".into());
            headers.insert(
                "User-Agent".into(),
                "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
            );
        } else if self.provider == "mimo-free" {
            headers.insert("X-Mimo-Source".into(), "mimocode-cli-free".into());
            headers.insert(
                "x-session-affinity".into(),
                crate::executor::providers::mimo_session_affinity().to_string(),
            );
            headers.insert(
                "User-Agent".into(),
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
            );
        } else if self.provider == "google-ai-plan" {
            // Billing fence: plan OAuth bearer only, never API key, user project, or DPoP proof (`google-ai-plan.js` L594-603).
            remove_header_ci(&mut headers, "x-goog-api-key");
            remove_header_ci(&mut headers, "x-goog-user-project");
            remove_header_ci(&mut headers, "dpop");
            remove_header_ci(&mut headers, "authorization");
            if let Some(tok) = credentials.access_token_str() {
                headers.insert("Authorization".into(), format!("Bearer {tok}"));
            }
            headers.insert("Accept".into(), "text/event-stream".into());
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

        // User per-provider header overrides (billing fence for google-ai-plan)
        if let Some(ov_headers) = provider_overrides
            .and_then(|o| o.get("headers"))
            .and_then(Value::as_object)
        {
            for (k, v) in ov_headers {
                if self.provider == "google-ai-plan"
                    && crate::executor::providers::is_google_ai_plan_forbidden_header(k)
                {
                    continue;
                }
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
        if crate::executor::qoder_zed::handles_provider(self.provider) {
            return crate::executor::qoder_zed::execute_provider(self.provider, clients, cfg, &req)
                .await;
        }
        if crate::executor::web_http::handles_provider(self.provider) {
            return crate::executor::web_http::execute_provider(self.provider, clients, cfg, &req)
                .await;
        }
        if crate::executor::rpc_providers::handles_provider(self.provider) {
            return crate::executor::rpc_providers::execute_provider(
                self.provider,
                clients,
                cfg,
                &req,
            )
            .await;
        }
        let ExecuteRequest {
            model,
            body,
            stream,
            credentials,
            provider_overrides,
        } = req;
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

        // ChatGPT plan scope & tool validation (`chatgpt.js` L86-106)
        if self.provider == "chatgpt" {
            if !crate::executor::providers::has_chatgpt_plan_scope(credentials) {
                return Err(ExecutorError::UpstreamStatus {
                    status: 403,
                    message: "ChatGPT plan usage has not been authorized. Sign in again and allow plan usage.".into(),
                });
            }
            if crate::executor::providers::prepare_chatgpt_request(model, body.clone()).is_err() {
                return Err(ExecutorError::UpstreamStatus {
                    status: 400,
                    message: "This request contains unsupported ChatGPT input or tools. Check the ChatGPT preview limitations.".into(),
                });
            }
        }

        // Antigravity empty-project guard (`antigravity.js` L493-499)
        if self.provider == "antigravity" {
            let has_project = credentials
                .project_id
                .as_deref()
                .or_else(|| credentials.psd_str("projectId"))
                .or_else(|| body.get("project").and_then(Value::as_str))
                .is_some_and(|s| !s.trim().is_empty());
            if !has_project {
                return Err(ExecutorError::UpstreamStatus {
                    status: 422,
                    message: "Antigravity account has no Google Cloud projectId provisioned. Re-authenticate or configure projectId for this connection.".into(),
                });
            }
        }

        // Pre-flight credential minting / bootstrap for Vertex SA/ADC/partner-probe and MiMo Free
        let mut owned_creds: Option<Credentials> = None;
        if self.provider == "vertex" || self.provider == "vertex-partner" {
            let sa = crate::executor::providers::parse_vertex_sa_json(credentials.api_key_str());
            let adc = crate::executor::providers::parse_vertex_adc_json(credentials.api_key_str());
            if let Some(sa) = sa {
                let Some(refreshed) =
                    crate::executor::providers::mint_vertex_sa_token(clients, &sa).await
                else {
                    return Err(ExecutorError::UpstreamStatus {
                        status: 401,
                        message: "Vertex: failed to mint access token from Service Account JSON"
                            .into(),
                    });
                };
                if refreshed.access_token.is_none() {
                    return Err(ExecutorError::UpstreamStatus {
                        status: 401,
                        message: "Vertex: failed to mint access token from Service Account JSON"
                            .into(),
                    });
                }
                let mut c = credentials.clone();
                c.access_token = refreshed.access_token;
                if c.project_id.is_none() {
                    c.project_id = Some(sa.project_id);
                }
                owned_creds = Some(c);
            } else if let Some(adc) = adc {
                let Some(refreshed) = crate::executor::providers::refresh_google_oauth_token(
                    clients,
                    &adc.refresh_token,
                    &adc.client_id,
                    &adc.client_secret,
                )
                .await
                else {
                    return Err(ExecutorError::UpstreamStatus {
                        status: 401,
                        message:
                            "Vertex: failed to refresh access token from ADC JSON (authorized_user)"
                                .into(),
                    });
                };
                if refreshed.access_token.is_none() {
                    return Err(ExecutorError::UpstreamStatus {
                        status: 401,
                        message:
                            "Vertex: failed to refresh access token from ADC JSON (authorized_user)"
                                .into(),
                    });
                }
                let mut c = credentials.clone();
                c.access_token = refreshed.access_token;
                if c.project_id.is_none() {
                    c.project_id = adc.quota_project_id;
                }
                owned_creds = Some(c);
            } else if self.provider == "vertex-partner"
                && credentials
                    .project_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .is_none()
                && credentials
                    .psd_str("projectId")
                    .filter(|s| !s.is_empty())
                    .is_none()
            {
                let raw_key = credentials.api_key_str().unwrap_or("");
                let Some(pid) =
                    crate::executor::providers::resolve_vertex_project_id(clients, raw_key).await
                else {
                    return Err(ExecutorError::Config(
                        "Vertex: could not resolve project_id from API key. Please add it manually in provider settings."
                            .into(),
                    ));
                };
                let mut c = credentials.clone();
                c.project_id = Some(pid.clone());
                c.provider_specific_data
                    .insert("projectId".into(), json!(pid));
                owned_creds = Some(c);
            }
        } else if self.provider == "mimo-free" && credentials.access_token_str().is_none() {
            let Some(jwt) = crate::executor::providers::bootstrap_mimo_free_jwt(clients).await
            else {
                return Err(ExecutorError::Transport(
                    "MiMo bootstrap failed: could not obtain JWT".into(),
                ));
            };
            let mut c = credentials.clone();
            c.access_token = Some(Secret::new(jwt));
            owned_creds = Some(c);
        }
        let mut credentials = owned_creds.unwrap_or_else(|| credentials.clone());

        // GitHub Copilot Claude `/v1/messages` native routing (`github.js` L130-133, 252-341)
        if self.provider == "github" && crate::executor::providers::is_copilot_claude_model(model) {
            let mut ctx = crate::translator::RequestCtx::new(Some("github"));
            let mut claude_body =
                crate::translator::request::openai_to_claude::openai_to_claude_request(
                    model,
                    body.clone(),
                    true,
                    &mut ctx,
                )
                .map_err(|e| {
                    ExecutorError::Config(format!("GitHub /v1/messages translation failed: {e}"))
                })?;
            let mut tool_map_out: Option<IndexMap<String, String>> = None;
            if let Some(obj) = claude_body.as_object_mut() {
                obj.insert("stream".into(), Value::Bool(true));
                if let Some(Value::Object(tm)) = obj.remove("_toolNameMap") {
                    let m: IndexMap<String, String> = tm
                        .into_iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
                        .collect();
                    if !m.is_empty() {
                        tool_map_out = Some(m);
                    }
                }
            }
            let msg_url = self
                .transport
                .extra
                .get("messagesUrl")
                .and_then(Value::as_str)
                .unwrap_or("https://api.githubcopilot.com/v1/messages")
                .to_string();
            let mut headers = self.build_headers_for_url(
                &credentials,
                true,
                model,
                &claude_body,
                &msg_url,
                provider_overrides,
            );
            headers.insert("anthropic-version".into(), ANTHROPIC_API_VERSION.into());
            let body_bytes = serde_json::to_vec(&claude_body)?;
            let response = self
                .send_post_with_retry_and_relay(
                    clients,
                    timeout,
                    &msg_url,
                    &mut headers,
                    body_bytes,
                    &credentials,
                )
                .await?;
            return Ok(ExecuteResponse {
                response,
                url: msg_url,
                headers,
                transformed_body: claude_body,
                response_format: Some(Format::Claude),
                renamed_tool_names: tool_map_out,
            });
        }

        // GitHub Copilot Responses escalation for models already known to require `/responses`
        if self.provider == "github"
            && crate::executor::providers::copilot_supports_responses(model)
            && crate::executor::providers::is_known_copilot_codex_model(model)
        {
            if let Some(resp) = self
                .execute_github_responses(
                    clients,
                    timeout,
                    model,
                    &body,
                    stream,
                    &credentials,
                    provider_overrides,
                )
                .await?
            {
                return Ok(resp);
            }
        }

        let body_is_compact = body.get("_compact") == Some(&Value::Bool(true));
        let fallback_count = self.fallback_count_for(&credentials);
        let effective_stream = matches!(self.provider, "chatgpt" | "google-ai-plan") || stream;

        let mut last_error: Option<ExecutorError> = None;
        let mut last_status: u16 = 0;

        for url_index in 0..fallback_count {
            let mut url = self.build_url(model, effective_stream, url_index, &credentials)?;
            if self.provider == "codex" && body_is_compact && !url.ends_with("/compact") {
                url = format!("{}/compact", url.trim_end_matches('/'));
            }
            let (mut transformed, grok_meta) = self.transform_request_inner(
                model,
                body.clone(),
                effective_stream,
                &credentials,
                &url,
            );
            let mut headers = self.build_headers_for_url_inner(
                &credentials,
                effective_stream,
                model,
                &transformed,
                &url,
                provider_overrides,
                grok_meta.as_ref(),
                true,
            );
            let mut renamed_tool_names: Option<IndexMap<String, String>> = None;
            if matches!(self.provider, "opencode" | "opencode-go" | "opencode-zen") {
                renamed_tool_names = crate::executor::providers::apply_opencode_request_full(
                    self.provider,
                    model,
                    &url,
                    &mut headers,
                    &mut transformed,
                    &credentials,
                );
            }
            let mut body_bytes = serde_json::to_vec(&transformed)?;

            // Relay proxy pool support (vercel / cloudflare / deno / netlify)
            let dispatch_url = apply_relay_proxy_headers(&url, &mut headers, &credentials);

            let mut retries_done: usize = 0;
            let mut gaip_403_retries: usize = 0;
            let mut opencode_overload_attempts: usize = 0;
            let mut codex_sse_retries: usize = 0;
            let mut codex_reasoning_recovered = false;
            let mut force_fresh_socket = false;
            let mut mimo_rebootstrapped = false;
            loop {
                let client = if force_fresh_socket {
                    clients
                        .fresh_client_for(&dispatch_url, Some(&credentials))
                        .map_err(ExecutorError::Proxy)?
                } else {
                    clients
                        .client_for(&dispatch_url, Some(&credentials))
                        .map_err(ExecutorError::Proxy)?
                };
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
                    Ok(Ok(mut response)) => {
                        let status = response.status().as_u16();

                        // MiniMax Code quota 402/403 → HTTP 429 remap BEFORE returning to `chat_core`
                        // so `chat_core`'s 403 refresh branch never burns single-use OAuth refresh tokens (`minimax-code.js`).
                        if self.provider.starts_with("minimax-code")
                            && (status == 402 || status == 403)
                        {
                            let normalized =
                                crate::executor::providers::normalize_minimax_quota_response(
                                    response,
                                )
                                .await;
                            return Ok(ExecuteResponse {
                                response: normalized,
                                url,
                                headers,
                                transformed_body: transformed,
                                response_format: None,
                                renamed_tool_names,
                            });
                        }

                        // Google AI Plan: 403 PERMISSION_PROPAGATION retry backoff & Interactions → Gemini conversion (`google-ai-plan.js`).
                        if self.provider == "google-ai-plan" {
                            if status == 403 {
                                let mut resp_headers = response.headers().clone();
                                resp_headers.remove(reqwest::header::CONTENT_LENGTH);
                                resp_headers.remove(reqwest::header::CONTENT_ENCODING);
                                let err_text = response.text().await.unwrap_or_default();
                                if crate::executor::providers::is_google_ai_plan_permission_propagation(
                                    &err_text,
                                ) {
                                    if let Some(&delay_ms) =
                                        crate::executor::providers::GAIP_PERMISSION_PROPAGATION_DELAYS_MS
                                            .get(gaip_403_retries)
                                    {
                                        gaip_403_retries += 1;
                                        tracing::debug!(
                                            provider = "google-ai-plan",
                                            attempt = gaip_403_retries,
                                            delay_ms,
                                            "retrying Google AI Plan permission propagation 403"
                                        );
                                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                                        continue;
                                    }
                                }
                                let rebuilt = crate::executor::providers::build_synthetic_response(
                                    403,
                                    &resp_headers,
                                    reqwest::Body::from(err_text),
                                );
                                return Ok(ExecuteResponse {
                                    response: rebuilt,
                                    url,
                                    headers,
                                    transformed_body: transformed,
                                    response_format: None,
                                    renamed_tool_names,
                                });
                            }
                            if (200..300).contains(&status) {
                                let converted = if stream {
                                    crate::executor::providers::to_gemini_sse_response(
                                        response, model,
                                    )
                                    .await
                                } else {
                                    crate::executor::providers::to_gemini_json_response(
                                        response, model,
                                    )
                                    .await
                                };
                                return Ok(ExecuteResponse {
                                    response: converted,
                                    url,
                                    headers,
                                    transformed_body: transformed,
                                    response_format: None,
                                    renamed_tool_names,
                                });
                            }
                        }

                        // MiMo Free 401/403: clear cached JWT, re-bootstrap once, and retry (`mimo-free.js`)
                        if self.provider == "mimo-free"
                            && (status == 401 || status == 403)
                            && !mimo_rebootstrapped
                        {
                            mimo_rebootstrapped = true;
                            crate::executor::providers::clear_mimo_free_jwt_cache();
                            if let Some(new_jwt) =
                                crate::executor::providers::bootstrap_mimo_free_jwt(clients).await
                            {
                                credentials.access_token = Some(Secret::new(new_jwt.clone()));
                                headers.insert(
                                    "Authorization".to_string(),
                                    format!("Bearer {new_jwt}"),
                                );
                                force_fresh_socket = true;
                                continue;
                            }
                        }

                        // GitHub Copilot 400 escalation to `/responses` (`github.js`)
                        if self.provider == "github"
                            && status == 400
                            && crate::executor::providers::copilot_supports_responses(model)
                        {
                            let err_text = response.text().await.unwrap_or_default();
                            if err_text
                                .contains("not accessible via the /chat/completions endpoint")
                                || err_text.contains("The requested model is not supported")
                            {
                                crate::executor::providers::mark_known_copilot_codex_model(model);
                                if let Some(resp) = self
                                    .execute_github_responses(
                                        clients,
                                        timeout,
                                        model,
                                        &body,
                                        effective_stream,
                                        &credentials,
                                        provider_overrides,
                                    )
                                    .await?
                                {
                                    return Ok(resp);
                                }
                            }
                            return Err(ExecutorError::UpstreamStatus {
                                status: 400,
                                message: if err_text.is_empty() {
                                    "GitHub Copilot returned HTTP 400".to_string()
                                } else {
                                    err_text
                                },
                            });
                        }

                        // OpenCode free-lane 429 overload retry (8 attempts) + value-based session invalidation (`opencode.js` L483-507)
                        if self.provider == "opencode" && (status == 403 || status == 429) {
                            if status == 429 {
                                let mut resp_headers = response.headers().clone();
                                resp_headers.remove(reqwest::header::CONTENT_LENGTH);
                                resp_headers.remove(reqwest::header::CONTENT_ENCODING);
                                let err_text = response.text().await.unwrap_or_default();
                                if err_text.to_ascii_lowercase().contains("overloaded") {
                                    opencode_overload_attempts += 1;
                                    const OPENCODE_OVERLOAD_ATTEMPTS: usize = 8;
                                    if opencode_overload_attempts < OPENCODE_OVERLOAD_ATTEMPTS {
                                        let backoff =
                                            (800u64 * opencode_overload_attempts as u64).min(4000);
                                        let jitter =
                                            rand::Rng::random_range(&mut rand::rng(), 0u64..250);
                                        tracing::debug!(
                                            provider = "opencode",
                                            attempt = opencode_overload_attempts,
                                            delay_ms = backoff + jitter,
                                            "OpenCode free lane overloaded, retrying"
                                        );
                                        tokio::time::sleep(Duration::from_millis(backoff + jitter))
                                            .await;
                                        continue;
                                    }
                                    let rebuilt =
                                        crate::executor::providers::build_synthetic_response(
                                            429,
                                            &resp_headers,
                                            reqwest::Body::from(err_text),
                                        );
                                    return Ok(ExecuteResponse {
                                        response: rebuilt,
                                        url,
                                        headers,
                                        transformed_body: transformed,
                                        response_format: None,
                                        renamed_tool_names,
                                    });
                                }
                                if let Some(sid) = headers.get("x-opencode-session") {
                                    crate::executor::providers::forget_opencode_session_by_id(sid);
                                }
                                let rebuilt = crate::executor::providers::build_synthetic_response(
                                    429,
                                    &resp_headers,
                                    reqwest::Body::from(err_text),
                                );
                                return Ok(ExecuteResponse {
                                    response: rebuilt,
                                    url,
                                    headers,
                                    transformed_body: transformed,
                                    response_format: None,
                                    renamed_tool_names,
                                });
                            }
                            // 403 session rejection
                            if let Some(sid) = headers.get("x-opencode-session") {
                                crate::executor::providers::forget_opencode_session_by_id(sid);
                            }
                            return Ok(ExecuteResponse {
                                response,
                                url,
                                headers,
                                transformed_body: transformed,
                                response_format: None,
                                renamed_tool_names,
                            });
                        }

                        // Codex rejected `encrypted_content` recovery (`codex.js` L423-440): drop the
                        // refused reasoning envelopes and re-send once.
                        if self.provider == "codex" && status == 400 {
                            let mut resp_headers = response.headers().clone();
                            resp_headers.remove(reqwest::header::CONTENT_LENGTH);
                            resp_headers.remove(reqwest::header::CONTENT_ENCODING);
                            let err_text = response.text().await.unwrap_or_default();
                            let parsed = serde_json::from_str::<Value>(&err_text).ok();
                            if parsed.as_ref().is_some_and(
                                crate::executor::providers::codex_rejects_reasoning_body,
                            ) {
                                if recover_codex_rejected_reasoning(
                                    &mut codex_reasoning_recovered,
                                    &mut transformed,
                                    model,
                                    body_is_compact,
                                ) {
                                    body_bytes = serde_json::to_vec(&transformed)?;
                                    tracing::warn!(
                                        provider = "codex",
                                        "retrying once without rejected encrypted reasoning"
                                    );
                                    continue;
                                }
                                return Ok(ExecuteResponse {
                                    response: crate::executor::providers::codex_sse_error_response(
                                        400,
                                        crate::executor::providers::CODEX_INVALID_REASONING,
                                    ),
                                    url,
                                    headers,
                                    transformed_body: transformed,
                                    response_format: None,
                                    renamed_tool_names,
                                });
                            }
                            response = crate::executor::providers::build_synthetic_response(
                                400,
                                &resp_headers,
                                reqwest::Body::from(err_text),
                            );
                        }

                        // Codex 200-OK SSE bootstrap transient overload peeking (`codex.js` L367-416)
                        if self.provider == "codex"
                            && (200..300).contains(&status)
                            && !body_is_compact
                        {
                            match crate::executor::providers::peek_codex_sse_transient_error(
                                response,
                            )
                            .await
                            {
                                crate::executor::providers::CodexSsePeekResult::Rejected => {
                                    if recover_codex_rejected_reasoning(
                                        &mut codex_reasoning_recovered,
                                        &mut transformed,
                                        model,
                                        body_is_compact,
                                    ) {
                                        body_bytes = serde_json::to_vec(&transformed)?;
                                        tracing::warn!(
                                            provider = "codex",
                                            "retrying once without rejected encrypted reasoning"
                                        );
                                        continue;
                                    }
                                    return Ok(ExecuteResponse {
                                        response:
                                            crate::executor::providers::codex_sse_error_response(
                                                400,
                                                crate::executor::providers::CODEX_INVALID_REASONING,
                                            ),
                                        url,
                                        headers,
                                        transformed_body: transformed,
                                        response_format: None,
                                        renamed_tool_names,
                                    });
                                }
                                crate::executor::providers::CodexSsePeekResult::PassThrough(
                                    rebuilt,
                                ) => {
                                    return Ok(ExecuteResponse {
                                        response: rebuilt,
                                        url,
                                        headers,
                                        transformed_body: transformed,
                                        response_format: None,
                                        renamed_tool_names,
                                    });
                                }
                                crate::executor::providers::CodexSsePeekResult::Overload {
                                    matched,
                                    message,
                                    account_fallback,
                                    startup_overload,
                                } => {
                                    if account_fallback {
                                        tracing::warn!(
                                            provider = "codex",
                                            matched = %matched,
                                            "Codex SSE account fallback overload"
                                        );
                                        return Ok(ExecuteResponse {
                                            response:
                                                crate::executor::providers::codex_sse_error_response(
                                                    503, &message,
                                                ),
                                            url,
                                            headers,
                                            transformed_body: transformed,
                                            response_format: None,
                                            renamed_tool_names,
                                        });
                                    }
                                    let sse_entry = resolve_retry_entry(&self.transport, 503);
                                    if codex_sse_retries < sse_entry.attempts {
                                        codex_sse_retries += 1;
                                        tracing::debug!(
                                            provider = "codex",
                                            matched = %matched,
                                            startup_overload,
                                            attempt = codex_sse_retries,
                                            delay_ms = sse_entry.delay_ms,
                                            "retrying Codex SSE transient overload"
                                        );
                                        if sse_entry.delay_ms > 0 {
                                            tokio::time::sleep(Duration::from_millis(
                                                sse_entry.delay_ms,
                                            ))
                                            .await;
                                        }
                                        continue;
                                    }
                                    return Ok(ExecuteResponse {
                                        response:
                                            crate::executor::providers::codex_sse_error_response(
                                                503, &message,
                                            ),
                                        url,
                                        headers,
                                        transformed_body: transformed,
                                        response_format: None,
                                        renamed_tool_names,
                                    });
                                }
                            }
                        }

                        // CodeBuddy SSE stream normalization (`codebuddyStream.js`)
                        if matches!(self.provider, "codebuddy-cn" | "codebuddy-intl")
                            && (200..300).contains(&status)
                        {
                            let is_sse = response
                                .headers()
                                .get(reqwest::header::CONTENT_TYPE)
                                .and_then(|v| v.to_str().ok())
                                .is_some_and(|ct| {
                                    ct.to_ascii_lowercase().contains("text/event-stream")
                                });
                            if is_sse {
                                response =
                                    crate::executor::providers::normalize_codebuddy_sse_stream(
                                        response,
                                    );
                            }
                        }

                        // Antigravity bare 429 prompt rejection: do NOT retry or rotate all `baseUrls`
                        // before `chat_core` can detect it and retry once with moved systemInstruction (`antigravity.js` L61-68).
                        if self.provider == "antigravity" && status == 429 {
                            let mut resp_headers = response.headers().clone();
                            resp_headers.remove(reqwest::header::CONTENT_LENGTH);
                            resp_headers.remove(reqwest::header::CONTENT_ENCODING);
                            let err_text = response.text().await.unwrap_or_default();
                            let rebuilt = crate::executor::providers::build_synthetic_response(
                                429,
                                &resp_headers,
                                reqwest::Body::from(err_text.clone()),
                            );
                            if is_antigravity_prompt_rejection(429, &err_text) {
                                return Ok(ExecuteResponse {
                                    response: rebuilt,
                                    url,
                                    headers,
                                    transformed_body: transformed,
                                    response_format: None,
                                    renamed_tool_names,
                                });
                            }
                            if url_index + 1 < fallback_count {
                                last_status = 429;
                                break;
                            }
                            return Ok(ExecuteResponse {
                                response: rebuilt,
                                url,
                                headers,
                                transformed_body: transformed,
                                response_format: None,
                                renamed_tool_names,
                            });
                        }

                        let entry = resolve_retry_entry(&self.transport, status);
                        if entry.attempts > 0 && retries_done < entry.attempts {
                            retries_done += 1;
                            if status == 502 {
                                force_fresh_socket = true;
                            }
                            tracing::debug!(provider = %self.provider, status, attempt = retries_done, max = entry.attempts, delay_ms = entry.delay_ms, "retrying upstream status");
                            if entry.delay_ms > 0 {
                                tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                            }
                            continue;
                        }
                        let should_fallback_url = url_index + 1 < fallback_count
                            && (status == 429
                                || (self.provider == "kiro"
                                    && crate::executor::providers::is_kiro_fallback_status(
                                        status,
                                    )));
                        if should_fallback_url {
                            last_status = status;
                            break;
                        }
                        return Ok(ExecuteResponse {
                            response,
                            url,
                            headers,
                            transformed_body: transformed,
                            response_format: None,
                            renamed_tool_names,
                        });
                    }
                    Ok(Err(err)) => {
                        let msg = err.to_string();
                        let entry = resolve_retry_entry(&self.transport, 502);
                        if entry.attempts > 0 && retries_done < entry.attempts {
                            retries_done += 1;
                            force_fresh_socket = true;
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
                            force_fresh_socket = true;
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

    async fn send_post_with_retry_and_relay(
        &self,
        clients: &HttpClients,
        timeout: Duration,
        url: &str,
        headers: &mut IndexMap<String, String>,
        body_bytes: Vec<u8>,
        credentials: &Credentials,
    ) -> Result<reqwest::Response, ExecutorError> {
        let dispatch_url = apply_relay_proxy_headers(url, headers, credentials);
        let mut retries_done: usize = 0;
        let mut force_fresh_socket = false;
        loop {
            let client = if force_fresh_socket {
                clients
                    .fresh_client_for(&dispatch_url, Some(credentials))
                    .map_err(ExecutorError::Proxy)?
            } else {
                clients
                    .client_for(&dispatch_url, Some(credentials))
                    .map_err(ExecutorError::Proxy)?
            };
            let mut hmap = HeaderMap::new();
            for (k, v) in headers.iter() {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::try_from(k.as_str()),
                    HeaderValue::try_from(v.as_str()),
                ) {
                    hmap.insert(hn, hv);
                }
            }
            let send_res = tokio::time::timeout(
                timeout,
                client
                    .post(&dispatch_url)
                    .headers(hmap)
                    .body(body_bytes.clone())
                    .send(),
            )
            .await;
            match send_res {
                Ok(Ok(response)) => {
                    let status = response.status().as_u16();
                    let entry = resolve_retry_entry(&self.transport, status);
                    if entry.attempts > 0 && retries_done < entry.attempts {
                        retries_done += 1;
                        if status == 502 {
                            force_fresh_socket = true;
                        }
                        if entry.delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                        }
                        continue;
                    }
                    return Ok(response);
                }
                Ok(Err(err)) => {
                    let entry = resolve_retry_entry(&self.transport, 502);
                    if entry.attempts > 0 && retries_done < entry.attempts {
                        retries_done += 1;
                        force_fresh_socket = true;
                        if entry.delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                        }
                        continue;
                    }
                    return Err(ExecutorError::Transport(err.to_string()));
                }
                Err(_) => {
                    let entry = resolve_retry_entry(&self.transport, 502);
                    if entry.attempts > 0 && retries_done < entry.attempts {
                        retries_done += 1;
                        force_fresh_socket = true;
                        if entry.delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(entry.delay_ms)).await;
                        }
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

    #[allow(clippy::too_many_arguments)]
    async fn execute_github_responses(
        &self,
        clients: &HttpClients,
        timeout: Duration,
        model: &str,
        body: &Value,
        stream: bool,
        credentials: &Credentials,
        provider_overrides: Option<&Map<String, Value>>,
    ) -> Result<Option<ExecuteResponse>, ExecutorError> {
        let mut ctx = crate::translator::RequestCtx::new(Some("github"));
        let Ok(resp_body) =
            crate::translator::request::openai_responses::openai_to_openai_responses_request(
                model,
                body.clone(),
                stream,
                &mut ctx,
            )
        else {
            return Ok(None);
        };
        let responses_url = self
            .transport
            .extra
            .get("responsesUrl")
            .and_then(Value::as_str)
            .unwrap_or("https://api.githubcopilot.com/responses")
            .to_string();
        let mut headers = self.build_headers_for_url(
            credentials,
            stream,
            model,
            &resp_body,
            &responses_url,
            provider_overrides,
        );
        let body_bytes = serde_json::to_vec(&resp_body)?;
        let response = self
            .send_post_with_retry_and_relay(
                clients,
                timeout,
                &responses_url,
                &mut headers,
                body_bytes,
                credentials,
            )
            .await?;
        Ok(Some(ExecuteResponse {
            response,
            url: responses_url,
            headers,
            transformed_body: resp_body,
            response_format: Some(Format::OpenAiResponses),
            renamed_tool_names: None,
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
            bedrock_wire_format, build_bedrock_url, redact_signed_headers, resolve_aws_credentials,
            sign_aws_request, transform_bedrock_request, validate_bedrock_model_family,
            BEDROCK_SERVICE,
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

        // Bedrock never redirects; refusing redirects prevents SigV4 token replay (`bedrock.js` L143)
        let client = clients
            .no_redirect_client_for(&url, Some(credentials))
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
            headers: redact_signed_headers(&signed),
            transformed_body: transformed,
            response_format: Some(bedrock_wire_format(self.provider)),
            renamed_tool_names: None,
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
            .or_else(|| {
                crate::server::api::oauth_engine::fallback_oauth_client(self.provider)
                    .map(|(cid, _)| cid.to_string())
            })
    }

    fn oauth_client_secret(&self) -> Option<String> {
        self.oauth_env_var("CLIENT_SECRET")
            .or_else(|| self.transport.client_secret.clone())
            .or_else(|| {
                crate::server::api::oauth_engine::fallback_oauth_client(self.provider)
                    .map(|(_, csec)| csec.to_string())
            })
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
        if self.provider == "google-ai-plan" {
            let oauth = registry::oauth_config("google-ai-plan");
            let cid = self.oauth_client_id(oauth).unwrap_or_default();
            let csec = self
                .oauth_client_secret()
                .or_else(|| {
                    oauth
                        .and_then(|o| o.get("clientSecret"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let turl = self
                .transport
                .token_url
                .clone()
                .or_else(|| {
                    oauth
                        .and_then(|o| o.get("tokenUrl"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_else(|| "https://oauth2.googleapis.com/token".to_string());
            return crate::executor::providers::refresh_google_ai_plan_token(
                clients,
                credentials,
                &cid,
                &csec,
                &turl,
            )
            .await;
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
        if self.provider == "cursor" {
            return crate::executor::rpc_providers::refresh_cursor_dpop(clients, credentials).await;
        }
        if crate::executor::qoder_zed::handles_provider(self.provider) {
            return crate::executor::qoder_zed::refresh_provider_token(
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
            "kiro" => self.refresh_kiro(clients, credentials, refresh_token).await,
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
        let copilot_cfg = self
            .transport
            .extra
            .get("copilot")
            .and_then(Value::as_object);
        let vscode_ver = copilot_cfg
            .and_then(|c| c.get("vscodeVersion"))
            .and_then(Value::as_str)
            .unwrap_or("1.110.0");
        let chat_ver = copilot_cfg
            .and_then(|c| c.get("chatVersion"))
            .and_then(Value::as_str)
            .unwrap_or("0.38.0");
        let ua = copilot_cfg
            .and_then(|c| c.get("userAgent"))
            .and_then(Value::as_str)
            .unwrap_or("GitHubCopilotChat/0.38.0");
        let api_ver = copilot_cfg
            .and_then(|c| c.get("apiVersion"))
            .and_then(Value::as_str)
            .unwrap_or("2025-04-01");
        let editor_ver = format!("vscode/{vscode_ver}");
        let plugin_ver = format!("copilot-chat/{chat_ver}");

        let exchange = |tok: &str| {
            client
                .get(url)
                .header("Authorization", format!("token {tok}"))
                .header("Accept", "application/json")
                .header("Editor-Version", editor_ver.as_str())
                .header("Editor-Plugin-Version", plugin_ver.as_str())
                .header("User-Agent", ua)
                .header("x-github-api-version", api_ver)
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
        credentials: &Credentials,
        refresh_token: &str,
    ) -> Option<RefreshedCredentials> {
        let token_url = self.transport.token_url.as_deref()?;
        let client = clients.client_for(token_url, Some(credentials)).ok()?;
        let id_headers =
            crate::executor::providers::build_kiro_identity_headers(credentials, "runtime");
        let mut req = client.post(token_url).header("Accept", "application/json");
        for (k, v) in id_headers {
            req = req.header(k, v);
        }
        let resp = tokio::time::timeout(
            Duration::from_secs(20),
            req.json(&json!({ "refreshToken": refresh_token })).send(),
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
        let at = tokens
            .get("accessToken")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut psd_updates = Map::new();
        if credentials.psd_str("profileArn").is_none_or(str::is_empty) {
            let from_resp = tokens
                .get("profileArn")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let resolved_arn = match from_resp {
                Some(a) => Some(a),
                None => match at.as_deref() {
                    Some(tok) => {
                        crate::executor::providers::fetch_kiro_profile_arn(clients, tok).await
                    }
                    None => None,
                },
            };
            if let Some(a) = resolved_arn {
                psd_updates.insert("profileArn".into(), json!(a));
            }
        }
        Some(RefreshedCredentials {
            access_token: at.map(Secret::new),
            refresh_token: Some(Secret::new(
                tokens
                    .get("refreshToken")
                    .and_then(Value::as_str)
                    .unwrap_or(refresh_token),
            )),
            expires_in: tokens.get("expiresIn").and_then(Value::as_i64),
            psd_updates,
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

fn has_header_ci(headers: &IndexMap<String, String>, needle: &str) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case(needle))
}

/// `invalid_encrypted_content` recovery (`codex.js` L423-440): drop the reasoning envelopes the
/// upstream refused so the retried request carries no rejected `encrypted_content`.
/// Returns `true` when the request should be re-sent.
fn recover_codex_rejected_reasoning(
    recovered: &mut bool,
    transformed: &mut Value,
    model: &str,
    compact: bool,
) -> bool {
    if *recovered || compact {
        return false;
    }
    let policy = crate::registry::replay::resolve_thinking_replay(
        "codex",
        crate::formats::Format::OpenAiResponses,
        model,
    );
    if policy.recovery != "retry" {
        return false;
    }
    let Some(input) = transformed.get_mut("input") else {
        return false;
    };
    if !crate::executor::providers::strip_rejected_reasoning_input(input) {
        return false;
    }
    *recovered = true;
    true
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

/// Persist refreshed OAuth/Copilot/API-key credentials into SQLite (`providerConnections`),
/// including `copilotToken` / `copilotTokenExpiresAt` inside `providerSpecificData`, `expiresIn`,
/// and `lastRefreshAt`.
pub async fn persist_refreshed_credentials_to_db(
    db: &crate::db::Db,
    conn_id: &str,
    refreshed: &RefreshedCredentials,
) -> Result<(), crate::db::DbError> {
    let mut patch = Map::new();
    if let Some(at) = &refreshed.access_token {
        patch.insert("accessToken".into(), json!(at.expose()));
    }
    if let Some(rt) = &refreshed.refresh_token {
        patch.insert("refreshToken".into(), json!(rt.expose()));
    }
    if let Some(id) = &refreshed.id_token {
        patch.insert("idToken".into(), json!(id.expose()));
    }
    if let Some(ak) = &refreshed.api_key {
        patch.insert("apiKey".into(), json!(ak.expose()));
    }
    let has_psd_patch = !refreshed.psd_updates.is_empty()
        || refreshed.copilot_token.is_some()
        || refreshed.copilot_token_expires_at.is_some();
    if has_psd_patch {
        let mut merged_psd = db
            .get_provider_connection_by_id(conn_id)
            .await
            .ok()
            .flatten()
            .map(|c| c.provider_specific_data())
            .unwrap_or_default();
        for (k, v) in &refreshed.psd_updates {
            merged_psd.insert(k.clone(), v.clone());
        }
        if let Some(ct) = &refreshed.copilot_token {
            merged_psd.insert("copilotToken".into(), json!(ct.expose()));
        }
        if let Some(exp) = &refreshed.copilot_token_expires_at {
            merged_psd.insert("copilotTokenExpiresAt".into(), json!(exp));
        }
        patch.insert("providerSpecificData".into(), Value::Object(merged_psd));
    }
    if let Some(exp_in) = refreshed.expires_in {
        let exp = chrono::Utc::now() + chrono::Duration::seconds(exp_in);
        patch.insert(
            "expiresAt".into(),
            json!(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
        );
        patch.insert("expiresIn".into(), json!(exp_in));
    }
    patch.insert("lastRefreshAt".into(), json!(crate::db::now_iso()));
    patch.insert("testStatus".into(), json!("active"));
    db.update_provider_connection(conn_id, patch).await?;
    Ok(())
}

fn parse_expiry_ms(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    if let Some(n) = v.as_i64() {
        return Some(if n < 10_000_000_000 { n * 1000 } else { n });
    }
    if let Some(s) = v.as_str() {
        if let Ok(n) = s.trim().parse::<i64>() {
            return Some(if n < 10_000_000_000 { n * 1000 } else { n });
        }
        return crate::util::parse_iso_ms(s);
    }
    None
}

fn provider_refresh_lead_ms(provider: &str) -> i64 {
    registry::oauth_config(provider)
        .and_then(|o| o.get("refreshLeadMs"))
        .and_then(Value::as_i64)
        .filter(|&ms| ms > 0)
        .unwrap_or(5 * 60 * 1000)
}

fn credentials_need_proactive_refresh(provider: &str, credentials: &Credentials) -> bool {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let lead_ms = provider_refresh_lead_ms(provider);

    if provider == "github" {
        if credentials.access_token_str().is_none() {
            return false;
        }
        let has_copilot = credentials
            .copilot_token
            .as_ref()
            .is_some_and(|s| !s.is_empty())
            || credentials
                .psd_str("copilotToken")
                .is_some_and(|s| !s.is_empty());
        if !has_copilot {
            return true;
        }
        let exp_ms = parse_expiry_ms(
            credentials
                .provider_specific_data
                .get("copilotTokenExpiresAt"),
        );
        return exp_ms.is_some_and(|ms| ms - now_ms <= lead_ms);
    }

    if credentials
        .refresh_token
        .as_ref()
        .is_none_or(Secret::is_empty)
    {
        return false;
    }
    if credentials.access_token_str().is_none() {
        return true;
    }
    let exp_ms = credentials
        .expires_at
        .as_deref()
        .and_then(crate::util::parse_iso_ms);
    exp_ms.is_some_and(|ms| ms - now_ms <= lead_ms)
}

/// Proactive OAuth & GitHub Copilot token refresh (`checkAndRefreshToken` in `tokenRefresh.js`).
/// Adopts fresher DB credentials under the per-connection lock before calling the IdP so
/// rotating refresh tokens (Codex, xAI, Claude, etc.) are never double-spent.
pub async fn check_and_refresh_token(
    db: &crate::db::Db,
    clients: &HttpClients,
    provider: &str,
    credentials: &mut Credentials,
) -> bool {
    if !credentials_need_proactive_refresh(provider, credentials) {
        return false;
    }

    let lock = credentials
        .connection_id
        .as_deref()
        .map(crate::executor::refresh_lock::connection_refresh_lock);
    let _guard = match lock.as_ref() {
        Some(m) => Some(m.lock().await),
        None => None,
    };

    // Re-read fresh connection from DB inside the lock: adopt any token rotated by another task.
    if let Some(cid) = credentials.connection_id.as_deref() {
        if let Ok(Some(fresh)) = db.get_provider_connection_by_id(cid).await {
            let fresh_creds = Credentials::from_connection(&fresh);
            if fresh_creds.access_token.is_some() {
                credentials.access_token = fresh_creds.access_token;
            }
            if fresh_creds.refresh_token.is_some() {
                credentials.refresh_token = fresh_creds.refresh_token;
            }
            if fresh_creds.copilot_token.is_some() {
                credentials.copilot_token = fresh_creds.copilot_token;
            }
            if fresh_creds.expires_at.is_some() {
                credentials.expires_at = fresh_creds.expires_at;
            }
            if let Some(ct) = fresh_creds.provider_specific_data.get("copilotToken") {
                credentials
                    .provider_specific_data
                    .insert("copilotToken".into(), ct.clone());
            }
            if let Some(ce) = fresh_creds
                .provider_specific_data
                .get("copilotTokenExpiresAt")
            {
                credentials
                    .provider_specific_data
                    .insert("copilotTokenExpiresAt".into(), ce.clone());
            }
            if !credentials_need_proactive_refresh(provider, credentials) {
                return true;
            }
        }
    }

    let executor = DefaultExecutor::new(provider);
    let Some(refreshed) = executor.refresh_credentials(clients, credentials).await else {
        return false;
    };
    if !refreshed.has_credential_update() {
        return false;
    }
    if let Some(at) = &refreshed.access_token {
        credentials.access_token = Some(at.clone());
    }
    if let Some(rt) = &refreshed.refresh_token {
        credentials.refresh_token = Some(rt.clone());
    }
    if let Some(ct) = &refreshed.copilot_token {
        credentials.copilot_token = Some(ct.clone());
        credentials
            .provider_specific_data
            .insert("copilotToken".into(), json!(ct.expose()));
    }
    if let Some(exp) = &refreshed.copilot_token_expires_at {
        credentials
            .provider_specific_data
            .insert("copilotTokenExpiresAt".into(), json!(exp));
    }
    if let Some(ak) = &refreshed.api_key {
        credentials.api_key = Some(ak.clone());
    }
    for (k, v) in &refreshed.psd_updates {
        credentials
            .provider_specific_data
            .insert(k.clone(), v.clone());
    }
    if let Some(secs) = refreshed.expires_in {
        let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
        credentials.expires_at = Some(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    }
    if let Some(cid) = credentials.connection_id.as_deref() {
        let _ = persist_refreshed_credentials_to_db(db, cid, &refreshed).await;
    }
    true
}

static PROJECT_ID_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (String, i64)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

static PROJECT_ID_BACKOFF: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, i64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn extract_google_project_id(data: &Value) -> Option<String> {
    let field = data.get("cloudaicompanionProject").or_else(|| {
        data.get("response")
            .and_then(|r| r.get("cloudaicompanionProject"))
    })?;
    if let Some(s) = field.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(s.to_string());
    }
    field
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Cold-miss `projectId` discovery for `antigravity` and `gemini-cli` via Google Cloud Code
/// `loadCodeAssist` / `onboardUser` (`open-sse/services/projectId.js`).
pub async fn ensure_google_project_id(
    db: &crate::db::Db,
    clients: &HttpClients,
    provider: &str,
    credentials: &mut Credentials,
) {
    if provider != "antigravity" && provider != "gemini-cli" {
        return;
    }
    let already_has = credentials
        .project_id
        .as_deref()
        .or_else(|| credentials.psd_str("projectId"))
        .is_some_and(|s| !s.trim().is_empty());
    if already_has {
        return;
    }
    let Some(token) = credentials.access_token_str().map(str::to_string) else {
        return;
    };
    let cache_key = credentials
        .connection_id
        .clone()
        .unwrap_or_else(|| format!("{provider}:anon"));
    let now_ms = chrono::Utc::now().timestamp_millis();

    if let Ok(cache) = PROJECT_ID_CACHE.lock() {
        if let Some((pid, fetched_at)) = cache.get(&cache_key) {
            if now_ms - *fetched_at < 60 * 60 * 1000 {
                credentials.project_id = Some(pid.clone());
                return;
            }
        }
    }
    if let Ok(backoff) = PROJECT_ID_BACKOFF.lock() {
        if backoff.get(&cache_key).is_some_and(|&until| until > now_ms) {
            return;
        }
    }

    let load_url = "https://cloudcode-pa.googleapis.com/v1internal:loadCodeAssist";
    let onboard_url = "https://cloudcode-pa.googleapis.com/v1internal:onboardUser";
    let Ok(client) = clients.client_for(load_url, Some(credentials)) else {
        return;
    };

    let metadata = json!({
        "ideType": 9,
        "platform": match (std::env::consts::OS, std::env::consts::ARCH) {
            ("macos", "aarch64") => 2,
            ("macos", _) => 1,
            ("linux", "aarch64") => 4,
            ("linux", _) => 3,
            ("windows", _) => 5,
            _ => 0,
        },
        "pluginType": 2,
    });
    let apply_headers = |mut req: reqwest::RequestBuilder| -> reqwest::RequestBuilder {
        req = req
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json");
        if provider == "antigravity" {
            let ua = registry::transport("antigravity")
                .and_then(|t| t.headers.get("User-Agent"))
                .map(String::as_str)
                .unwrap_or("antigravity/hub/2.33.0 darwin/arm64");
            req.header("User-Agent", ua)
        } else {
            req.header("User-Agent", "google-api-nodejs-client/9.15.1")
                .header(
                    "X-Goog-Api-Client",
                    "google-cloud-sdk vscode_cloudshelleditor/0.1",
                )
                .header("Client-Metadata", metadata.to_string())
        }
    };

    let mut discovered: Option<String> = None;
    if let Ok(Ok(resp)) = tokio::time::timeout(
        Duration::from_secs(15),
        apply_headers(client.post(load_url))
            .json(&json!({ "metadata": metadata }))
            .send(),
    )
    .await
    {
        if resp.status().is_success() {
            if let Ok(data) = resp.json::<Value>().await {
                discovered = extract_google_project_id(&data);
                if discovered.is_none() {
                    // Pick default tier and poll onboardUser up to 5 attempts
                    let tier_id = data
                        .get("allowedTiers")
                        .and_then(Value::as_array)
                        .and_then(|tiers| {
                            tiers
                                .iter()
                                .find(|t| t.get("isDefault") == Some(&Value::Bool(true)))
                                .or_else(|| tiers.first())
                        })
                        .and_then(|t| t.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("legacy-tier")
                        .to_string();
                    for attempt in 0..5 {
                        if attempt > 0 {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                        if let Ok(Ok(ob_resp)) = tokio::time::timeout(
                            Duration::from_secs(15),
                            apply_headers(client.post(onboard_url))
                                .json(&json!({ "tier_id": tier_id, "metadata": metadata }))
                                .send(),
                        )
                        .await
                        {
                            if ob_resp.status().is_success() {
                                if let Ok(ob_data) = ob_resp.json::<Value>().await {
                                    if ob_data.get("done") == Some(&Value::Bool(true)) {
                                        discovered = extract_google_project_id(&ob_data);
                                        break;
                                    }
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(pid) = discovered {
        if let Ok(mut cache) = PROJECT_ID_CACHE.lock() {
            cache.insert(cache_key.clone(), (pid.clone(), now_ms));
        }
        if let Ok(mut backoff) = PROJECT_ID_BACKOFF.lock() {
            backoff.remove(&cache_key);
        }
        credentials.project_id = Some(pid.clone());
        credentials
            .provider_specific_data
            .insert("projectId".into(), json!(pid));
        if let Some(cid) = credentials.connection_id.as_deref() {
            let mut patch = Map::new();
            patch.insert("projectId".into(), json!(pid));
            let _ = db.update_provider_connection(cid, patch).await;
        }
    } else if let Ok(mut backoff) = PROJECT_ID_BACKOFF.lock() {
        backoff.insert(cache_key, now_ms + 5 * 60 * 1000);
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

    #[test]
    fn xiaomi_tokenplan_and_kimi_platform_beat_runtime_transport_early_return() {
        // Xiaomi TokenPlan regional routing works even when runtime_transport carries a baseUrl
        let mut xmtp_creds = Credentials::default();
        xmtp_creds
            .provider_specific_data
            .insert("region".into(), json!("ams"));
        xmtp_creds.runtime_transport = Some(json!({
            "format": "claude",
            "baseUrl": "https://wrong.example.com/v1"
        }));
        let xmtp = DefaultExecutor::new("xiaomi-tokenplan");
        let xmtp_url = xmtp.build_url("mimo-v2", true, 0, &xmtp_creds).unwrap();
        assert!(
            xmtp_url.contains("ams") && xmtp_url.ends_with("/anthropic/v1/messages"),
            "unexpected xiaomi-tokenplan url: {xmtp_url}"
        );

        // Kimi Platform API key checks runtime_transport.format BEFORE runtime_transport.baseUrl
        let mut kimi_creds = Credentials {
            auth_type: Some("apikey".into()),
            api_key: Some(Secret::new("sk-moonshot-platform-key")),
            runtime_transport: Some(json!({
                "format": "openai-responses",
                "baseUrl": "https://api.kimi.com/coding/v1/messages"
            })),
            ..Credentials::default()
        };
        let kimi = DefaultExecutor::new("kimi");
        assert_eq!(
            kimi.build_url("kimi-k2", true, 0, &kimi_creds).unwrap(),
            "https://api.moonshot.ai/v1/responses"
        );
        kimi_creds.runtime_transport = Some(json!({
            "format": "claude",
            "baseUrl": "https://api.kimi.com/coding/v1/messages"
        }));
        assert_eq!(
            kimi.build_url("kimi-k2", true, 0, &kimi_creds).unwrap(),
            "https://api.moonshot.ai/anthropic/v1/messages"
        );
        kimi_creds.runtime_transport = Some(json!({
            "format": "openai",
            "baseUrl": "https://api.kimi.com/coding/v1/chat/completions"
        }));
        assert_eq!(
            kimi.build_url("kimi-k2", true, 0, &kimi_creds).unwrap(),
            "https://api.moonshot.ai/v1/chat/completions"
        );
    }

    #[test]
    fn grok_cli_transforms_once_and_headers_match_req_id_and_turn_idx() {
        let mut creds = Credentials {
            connection_id: Some("grok-single-turn-test".into()),
            ..Credentials::default()
        };
        creds
            .provider_specific_data
            .insert("email".into(), json!("u@example.com"));
        let exec = DefaultExecutor::new("grok-cli");
        let body = json!({
            "model": "grok-4.5",
            "prompt_cache_key": "grok-unique-session-12345",
            "input": [{ "type": "message", "role": "user", "content": "hi" }]
        });
        let (transformed, meta) = exec.transform_request_inner(
            "grok-4.5",
            body,
            true,
            &creds,
            "https://api.x.ai/v1/responses",
        );
        let meta = meta.expect("grok meta");
        assert_eq!(meta.turn_idx, 1);
        let headers = exec.build_headers_for_url_inner(
            &creds,
            true,
            "grok-4.5",
            &transformed,
            "https://api.x.ai/v1/responses",
            None,
            Some(&meta),
            true,
        );
        assert_eq!(
            headers.get("x-grok-req-id").map(String::as_str),
            Some(meta.req_id.as_str())
        );
        assert_eq!(
            headers.get("x-grok-turn-idx").map(String::as_str),
            Some("1")
        );
        assert!(
            headers
                .get("x-grok-agent-id")
                .is_some_and(|id| !id.is_empty()),
            "lazy machine-id fallback should populate x-grok-agent-id"
        );
        // Standalone build_headers must NOT increment the turn counter
        let h2 = exec.build_headers_for_url(
            &creds,
            true,
            "grok-4.5",
            &transformed,
            "https://api.x.ai/v1/responses",
            None,
        );
        assert_eq!(h2.get("x-grok-turn-idx").map(String::as_str), Some("1"));
    }

    #[test]
    fn google_ai_plan_headers_enforce_billing_fence() {
        let creds = Credentials {
            api_key: Some(Secret::new("AIza-should-never-be-sent")),
            access_token: Some(Secret::new("ya29.plan-bearer")),
            ..Credentials::default()
        };
        let mut overrides = Map::new();
        overrides.insert(
            "headers".into(),
            json!({
                "x-goog-api-key": "bad",
                "x-goog-user-project": "bad-proj",
                "DPoP": "bad-proof",
                "Authorization": "Bearer evil",
                "X-Custom-Ok": "yes"
            }),
        );
        let exec = DefaultExecutor::new("google-ai-plan");
        let h = exec.build_headers(
            &creds,
            false,
            "gemini-2.5-pro",
            &json!({}),
            Some(&overrides),
        );
        assert_eq!(
            h.get("Authorization").map(String::as_str),
            Some("Bearer ya29.plan-bearer")
        );
        assert_eq!(
            h.get("Accept").map(String::as_str),
            Some("text/event-stream")
        );
        assert!(!has_header_ci(&h, "x-goog-api-key"));
        assert!(!has_header_ci(&h, "x-goog-user-project"));
        assert!(!has_header_ci(&h, "dpop"));
        assert_eq!(h.get("X-Custom-Ok").map(String::as_str), Some("yes"));
    }
}

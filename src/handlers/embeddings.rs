//! Embeddings endpoint (`POST /v1/embeddings`)
//! (reference: `src/sse/handlers/embeddings.js`, `open-sse/handlers/embeddingsCore.js`,
//! `open-sse/handlers/embeddingProviders/*`).

use crate::auth::api_key::extract_client_api_key;
use crate::db::usage::UsageEntry;
use crate::error::{error_response, format_provider_error, json_response, unavailable_response};
use crate::executor::{
    check_and_refresh_token, parse_upstream_error_for_provider,
    persist_refreshed_credentials_to_db, refresh_with_retry, DefaultExecutor,
};
use crate::registry;
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::HeaderMap;
use axum::response::Response;
use indexmap::IndexMap;
use reqwest::header::{HeaderMap as ReqHeaderMap, HeaderName, HeaderValue};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

const GEMINI_EMBED_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const OPENAI_COMPAT_EMBED_PROVIDERS: &[&str] = &[
    "openai",
    "openrouter",
    "mistral",
    "voyage-ai",
    "fireworks",
    "together",
    "nebius",
    "nvidia",
    "jina-ai",
    "vercel-ai-gateway",
];

enum EmbeddingKind {
    OpenAiCompat(String),
    Gemini,
    Github,
    OpenAiCompatNode,
    SelfHosted,
    OllamaLocal,
}

fn select_adapter(provider: &str) -> Option<EmbeddingKind> {
    if OPENAI_COMPAT_EMBED_PROVIDERS.contains(&provider) {
        return Some(EmbeddingKind::OpenAiCompat(provider.to_string()));
    }
    match provider {
        "gemini" | "google_ai_studio" => Some(EmbeddingKind::Gemini),
        "github" => Some(EmbeddingKind::Github),
        "selfhosted-embedding" => Some(EmbeddingKind::SelfHosted),
        "ollama-local" => Some(EmbeddingKind::OllamaLocal),
        p if registry::is_openai_compatible(p) || registry::is_custom_embedding(p) => {
            Some(EmbeddingKind::OpenAiCompatNode)
        }
        _ => None,
    }
}

fn openai_embed_url(provider: &str) -> Option<String> {
    if provider == "jina-ai" {
        return Some("https://api.jina.ai/v1/embeddings".to_string());
    }
    if let Some(p) = registry::entry(provider) {
        if let Some(url) = p
            .extra
            .get("media")
            .and_then(|m| m.get("embeddingConfig"))
            .or_else(|| p.extra.get("embeddingConfig"))
            .and_then(|c| c.get("baseUrl"))
            .and_then(Value::as_str)
        {
            return Some(url.to_string());
        }
    }
    if let Some(t) = registry::transport(provider) {
        if let Some(base) = t.base_url.as_deref() {
            let trimmed = base
                .trim_end_matches('/')
                .trim_end_matches("/chat/completions")
                .trim_end_matches("/responses");
            return Some(format!("{trimmed}/embeddings"));
        }
    }
    match provider {
        "openai" => Some("https://api.openai.com/v1/embeddings".to_string()),
        "openrouter" => Some("https://openrouter.ai/api/v1/embeddings".to_string()),
        "mistral" => Some("https://api.mistral.ai/v1/embeddings".to_string()),
        "voyage-ai" => Some("https://api.voyageai.com/v1/embeddings".to_string()),
        "fireworks" => Some("https://api.fireworks.ai/inference/v1/embeddings".to_string()),
        "together" => Some("https://api.together.xyz/v1/embeddings".to_string()),
        "nvidia" => Some("https://integrate.api.nvidia.com/v1/embeddings".to_string()),
        _ => None,
    }
}

/// Resolve `input_type` for embedding models that declare `"input_type"` in registry `models[].params`
/// (reference: `open-sse/config/embeddingParams.js`, `open-sse/handlers/embeddingsCore.js:15-18`).
/// Returns `None` when the model does not declare `"input_type"` (e.g. symmetric `nvidia/nvclip`).
/// When declared, validates against `["query", "passage"]`, defaulting to `"query"`.
pub fn resolve_embedding_input_type(
    provider: &str,
    model: &str,
    client_value: Option<&str>,
) -> Option<&'static str> {
    let alias = registry::provider_alias(provider);
    let entry = registry::models::find_model(&alias, model)
        .or_else(|| registry::models::find_model(provider, model))?;
    let declared = entry
        .params
        .as_ref()
        .is_some_and(|params| params.iter().any(|p| p == "input_type"));
    if !declared {
        return None;
    }
    let normalized = client_value.map(|v| v.trim().to_ascii_lowercase());
    match normalized.as_deref() {
        Some("passage") => Some("passage"),
        Some("query") => Some("query"),
        _ => Some("query"),
    }
}

fn build_request(
    kind: &EmbeddingKind,
    provider_id: &str,
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<(String, IndexMap<String, String>, Value), String> {
    let input = body
        .get("input")
        .cloned()
        .ok_or("Missing required field: input")?;
    let encoding_format = body
        .get("encoding_format")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let dimensions = body
        .get("dimensions")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
        .filter(|&d| d.is_finite() && d > 0.0);
    let input_type = resolve_embedding_input_type(
        provider_id,
        model,
        body.get("input_type").and_then(Value::as_str),
    );

    let mut headers = IndexMap::new();
    headers.insert("Content-Type".to_string(), "application/json".to_string());

    match kind {
        EmbeddingKind::OpenAiCompat(provider) => {
            let url = openai_embed_url(provider)
                .ok_or_else(|| format!("No embeddings URL configured for provider '{provider}'"))?;
            if let Some(tok) = creds.token() {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
            if let Some(cfg_hdrs) = registry::entry(provider)
                .and_then(|e| {
                    e.extra
                        .get("media")
                        .and_then(|m| m.get("embeddingConfig"))
                        .or_else(|| e.extra.get("embeddingConfig"))
                })
                .and_then(|c| c.get("headers"))
                .and_then(Value::as_object)
            {
                for (k, v) in cfg_hdrs {
                    if let Some(s) = v.as_str() {
                        headers.insert(k.clone(), s.to_string());
                    }
                }
            }
            let payload =
                build_openai_embed_body(model, input, encoding_format, dimensions, input_type);
            Ok((url, headers, payload))
        }
        EmbeddingKind::Github => {
            let url = "https://api.githubcopilot.com/embeddings".to_string();
            let tok = creds
                .copilot_token
                .as_ref()
                .map(|s| s.expose())
                .or_else(|| creds.psd_str("copilotToken"))
                .or_else(|| creds.token());
            if let Some(t) = tok {
                headers.insert("Authorization".to_string(), format!("Bearer {t}"));
            }
            let copilot_cfg = registry::transport("github")
                .and_then(|t| t.extra.get("copilot"))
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
            headers.insert("copilot-integration-id".into(), "vscode-chat".into());
            headers.insert("editor-version".into(), format!("vscode/{vscode_ver}"));
            headers.insert(
                "editor-plugin-version".into(),
                format!("copilot-chat/{chat_ver}"),
            );
            headers.insert("user-agent".into(), ua.into());
            headers.insert("x-github-api-version".into(), api_ver.into());
            let payload =
                build_openai_embed_body(model, input, encoding_format, dimensions, input_type);
            Ok((url, headers, payload))
        }
        EmbeddingKind::OpenAiCompatNode => {
            let raw = creds
                .psd_str("baseUrl")
                .unwrap_or("https://api.openai.com/v1");
            let base = raw
                .trim()
                .trim_end_matches('/')
                .trim_end_matches("/embeddings");
            let url = format!("{base}/embeddings");
            if let Some(tok) = creds.token() {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
            let payload =
                build_openai_embed_body(model, input, encoding_format, dimensions, input_type);
            Ok((url, headers, payload))
        }
        EmbeddingKind::SelfHosted => {
            let raw = creds.psd_str("baseUrl").map(str::trim).unwrap_or("");
            if raw.is_empty() {
                return Err(
                    "Self-hosted Embedding needs an endpoint: set this connection's baseUrl to the OpenAI base URL of your server, e.g. http://host:8080/v1 (note the /v1 — \"/embeddings\" is appended to it). Refusing to fall back to api.openai.com, which would send your input and API key to OpenAI.".to_string(),
                );
            }
            let base = raw.trim_end_matches('/').trim_end_matches("/embeddings");
            let url = format!("{base}/embeddings");
            if let Some(tok) = creds.token() {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
            let payload =
                build_openai_embed_body(model, input, encoding_format, dimensions, input_type);
            Ok((url, headers, payload))
        }
        EmbeddingKind::OllamaLocal => {
            let env_host = std::env::var("OLLAMA_HOST").ok();
            let raw = creds
                .psd_str("baseUrl")
                .or_else(|| creds.psd_str("host"))
                .or(env_host.as_deref())
                .unwrap_or("http://localhost:11434");
            let base = raw
                .trim()
                .trim_end_matches('/')
                .trim_end_matches("/v1/embeddings")
                .trim_end_matches("/v1");
            let url = format!("{base}/v1/embeddings");
            if let Some(key) = creds.api_key_str() {
                headers.insert("Authorization".to_string(), format!("Bearer {key}"));
            }
            let payload =
                build_openai_embed_body(model, input, encoding_format, dimensions, input_type);
            Ok((url, headers, payload))
        }
        EmbeddingKind::Gemini => {
            let key = creds
                .api_key_str()
                .or_else(|| creds.access_token_str())
                .unwrap_or("");
            let path = if model.starts_with("models/") {
                model.to_string()
            } else {
                format!("models/{model}")
            };
            let op = if input.is_array() {
                "batchEmbedContents"
            } else {
                "embedContent"
            };
            let encoded_key: String =
                url::form_urlencoded::byte_serialize(key.as_bytes()).collect();
            let url = format!("{GEMINI_EMBED_BASE}/{path}:{op}?key={encoded_key}");
            let payload = match input {
                Value::Array(items) => {
                    let reqs: Vec<Value> = items
                        .into_iter()
                        .map(|item| {
                            let text = match item {
                                Value::String(s) => s,
                                other => other.to_string(),
                            };
                            let mut obj = Map::new();
                            obj.insert("model".into(), json!(path));
                            obj.insert("content".into(), json!({ "parts": [{ "text": text }] }));
                            if let Some(dim) = dimensions {
                                obj.insert("outputDimensionality".into(), json!(dim as u64));
                            }
                            Value::Object(obj)
                        })
                        .collect();
                    json!({ "requests": reqs })
                }
                other => {
                    let text = match other {
                        Value::String(s) => s,
                        v => v.to_string(),
                    };
                    let mut obj = Map::new();
                    obj.insert("model".into(), json!(path));
                    obj.insert("content".into(), json!({ "parts": [{ "text": text }] }));
                    if let Some(dim) = dimensions {
                        obj.insert("outputDimensionality".into(), json!(dim as u64));
                    }
                    Value::Object(obj)
                }
            };
            Ok((url, headers, payload))
        }
    }
}

fn build_openai_embed_body(
    model: &str,
    input: Value,
    encoding_format: Option<&str>,
    dimensions: Option<f64>,
    input_type: Option<&str>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("model".into(), json!(model));
    obj.insert("input".into(), input);
    if let Some(fmt) = encoding_format {
        obj.insert("encoding_format".into(), json!(fmt));
    }
    if let Some(dim) = dimensions {
        obj.insert("dimensions".into(), json!(dim as u64));
    }
    if let Some(it) = input_type {
        obj.insert("input_type".into(), json!(it));
    }
    Value::Object(obj)
}

fn normalize_response(kind: &EmbeddingKind, body: Value, model: &str) -> Value {
    if !matches!(kind, EmbeddingKind::Gemini) {
        return body;
    }
    if body.get("object").and_then(Value::as_str) == Some("list")
        && body.get("data").is_some_and(Value::is_array)
    {
        return body;
    }
    let items: Vec<Value> = if let Some(arr) = body.get("embeddings").and_then(Value::as_array) {
        arr.iter()
            .enumerate()
            .map(|(idx, emb)| {
                json!({
                    "object": "embedding",
                    "index": idx,
                    "embedding": emb.get("values").cloned().unwrap_or_else(|| json!([])),
                })
            })
            .collect()
    } else if let Some(values) = body.get("embedding").and_then(|e| e.get("values")) {
        vec![json!({
            "object": "embedding",
            "index": 0,
            "embedding": values,
        })]
    } else {
        Vec::new()
    };
    json!({
        "object": "list",
        "data": items,
        "model": model,
        "usage": { "prompt_tokens": 0, "total_tokens": 0 },
    })
}

fn exact_embedding_usage(raw: Option<&Value>) -> Option<(i64, i64)> {
    let obj = raw?.as_object()?;
    if obj.get("estimated") == Some(&Value::Bool(true)) {
        return None;
    }
    let prompt = obj
        .get("prompt_tokens")
        .or_else(|| obj.get("input_tokens"))
        .and_then(Value::as_i64)?;
    let completion = obj
        .get("completion_tokens")
        .or_else(|| obj.get("output_tokens"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let total = obj.get("total_tokens").and_then(Value::as_i64)?;
    if prompt <= 0 || completion != 0 || total != prompt {
        return None;
    }
    Some((prompt, total))
}

/// `POST /v1/embeddings` (and `/api/v1/embeddings`).
pub async fn handle_embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let api_key = extract_client_api_key(&headers, uri.query());
    let settings = state.db.get_settings().await.unwrap_or_default();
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

    let Some(model_str) = body
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error_response(400, "Missing model", &[]);
    };

    let Some(input) = body.get("input") else {
        return error_response(400, "Missing required field: input", &[]);
    };
    if !input.is_string() && !input.is_array() {
        return error_response(400, "input must be a string or array of strings", &[]);
    }

    let info = match get_model_info(&state.db, model_str).await {
        Ok(i) => i,
        Err(_) => return error_response(400, "Invalid model format", &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;

    let mut key_ctx = match get_key_access_context(&state.db, &headers, uri.query()).await {
        Ok(c) => c,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    if let Some(ctx) = key_ctx.as_mut() {
        match ctx
            .enforce_resolved(&state.db, model_str, &provider, &model)
            .await
        {
            Ok(Some(denied)) => return denied,
            Ok(None) => {}
            Err(e) => return error_response(500, &e.to_string(), &[]),
        }
    }

    let Some(adapter) = select_adapter(&provider) else {
        return error_response(
            400,
            &format!("Provider '{provider}' does not support embeddings."),
            &[],
        );
    };

    let mut excluded: HashSet<String> = HashSet::new();
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;

    loop {
        let lookup = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
            .await
        {
            Ok(l) => l,
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let mut creds = match lookup {
            CredentialLookup::Found(c) => *c,
            CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                last_error: db_err,
                last_error_code,
            } => {
                let msg = last_error
                    .or(db_err)
                    .unwrap_or_else(|| "Unavailable".to_string());
                let status = last_status.or(last_error_code).unwrap_or(503);
                return unavailable_response(
                    status,
                    &format!("[{provider}/{model}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            CredentialLookup::None => {
                if excluded.is_empty() {
                    return error_response(
                        400,
                        &format!("No credentials for provider: {provider}"),
                        &[],
                    );
                }
                return error_response(
                    last_status.unwrap_or(503),
                    last_error.as_deref().unwrap_or("All accounts unavailable"),
                    &[],
                );
            }
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        // Proactively refresh expiring OAuth / GitHub Copilot tokens before building request
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;
        let (url, req_headers, payload) =
            match build_request(&adapter, &provider, &model, &body, &creds) {
                Ok(v) => v,
                Err(e) => return error_response(400, &format!("[{provider}/{model}] {e}"), &[]),
            };

        let mut resp = match send_embed(&state, &url, &req_headers, &payload, &creds).await {
            Ok(r) => r,
            Err(e) => {
                let msg = format_provider_error(&e, "502", None);
                let fb = mark_account_unavailable(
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
                if fb {
                    excluded.insert(conn_id);
                    last_error = Some(msg);
                    last_status = Some(502);
                    continue;
                }
                return error_response(502, &msg, &[]);
            }
        };

        // 401/403 refresh once (supports OAuth access_token, GitHub copilot_token, and api_key)
        let executor = DefaultExecutor::new(&provider);
        if !executor.no_auth && (resp.status().as_u16() == 401 || resp.status().as_u16() == 403) {
            if let Some(refreshed) = refresh_with_retry(&executor, &state.http, &mut creds, 3).await
            {
                if refreshed.has_credential_update() {
                    apply_refreshed(&mut creds, &refreshed);
                    if !conn_id.is_empty() {
                        let _ =
                            persist_refreshed_credentials_to_db(&state.db, &conn_id, &refreshed)
                                .await;
                    }
                    if let Ok((rurl, rheaders, _)) =
                        build_request(&adapter, &provider, &model, &body, &creds)
                    {
                        if let Ok(r2) = send_embed(&state, &rurl, &rheaders, &payload, &creds).await
                        {
                            resp = r2;
                        }
                    }
                }
            }
        }

        if !resp.status().is_success() {
            let parsed = parse_upstream_error_for_provider(Some(&provider), resp).await;
            let msg = format_provider_error(&parsed.message, &parsed.status_code.to_string(), None);
            let fb = mark_account_unavailable(
                &state.db,
                &conn_id,
                parsed.status_code,
                &msg,
                Some(&provider),
                Some(&model),
                parsed.resets_at_ms,
            )
            .await
            .map(|(fb, _)| fb)
            .unwrap_or(false);
            if fb {
                excluded.insert(conn_id);
                last_error = Some(msg);
                last_status = Some(parsed.status_code);
                continue;
            }
            return error_response(parsed.status_code, &msg, &[]);
        }

        let Ok(raw_body) = resp.json::<Value>().await else {
            return error_response(502, &format!("Invalid JSON response from {provider}"), &[]);
        };

        if !conn_id.is_empty() {
            let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
        }
        let normalized = normalize_response(&adapter, raw_body, &model);
        if let Some((prompt_tokens, total_tokens)) = exact_embedding_usage(normalized.get("usage"))
        {
            let db = state.db.clone();
            let mut tokens = Map::new();
            tokens.insert("prompt_tokens".into(), json!(prompt_tokens));
            tokens.insert("completion_tokens".into(), json!(0));
            tokens.insert("total_tokens".into(), json!(total_tokens));
            let rec = UsageEntry {
                timestamp: None,
                provider: Some(provider.clone()),
                model: Some(model.clone()),
                connection_id: Some(conn_id),
                api_key: api_key.clone(),
                endpoint: Some(uri.path().to_string()),
                tokens,
                cost: 0.0,
                status: Some("success".to_string()),
            };
            tokio::spawn(async move {
                let _ = db.save_request_usage(rec).await;
            });
        }

        return json_response(
            200,
            &normalized,
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }
}

async fn send_embed(
    state: &AppState,
    url: &str,
    headers: &IndexMap<String, String>,
    payload: &Value,
    creds: &Credentials,
) -> Result<reqwest::Response, String> {
    let client = state.http.client_for(url, Some(creds))?;
    let mut hmap = ReqHeaderMap::new();
    for (k, v) in headers {
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::try_from(k.as_str()),
            HeaderValue::try_from(v.as_str()),
        ) {
            hmap.insert(hn, hv);
        }
    }
    let body_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    tokio::time::timeout(
        state.config.fetch_connect_timeout,
        client.post(url).headers(hmap).body(body_bytes).send(),
    )
    .await
    .map_err(|_| "Request timed out".to_string())?
    .map_err(|e| e.to_string())
}

fn apply_refreshed(creds: &mut Credentials, r: &crate::executor::RefreshedCredentials) {
    if let Some(t) = &r.access_token {
        creds.access_token = Some(t.clone());
    }
    if let Some(t) = &r.refresh_token {
        creds.refresh_token = Some(t.clone());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_embedding_input_type_checks_params_and_omits_unspecified_encoding_format() {
        // Asymmetric Nvidia model declares params: ["input_type"]
        assert_eq!(
            resolve_embedding_input_type("nvidia", "nvidia/nemotron-3.5-embed-8b", None),
            Some("query")
        );
        assert_eq!(
            resolve_embedding_input_type("nvidia", "nvidia/nemotron-3.5-embed-8b", Some("PASSAGE")),
            Some("passage")
        );
        assert_eq!(
            resolve_embedding_input_type(
                "nvidia",
                "nvidia/nemotron-3.5-embed-8b",
                Some("invalid-value")
            ),
            Some("query")
        );

        // Symmetric Nvidia model does NOT declare input_type
        assert_eq!(
            resolve_embedding_input_type("nvidia", "nvidia/nvclip", Some("query")),
            None
        );

        // Verify payload omits encoding_format when caller did not provide it
        let creds = Credentials::default();
        let (_, _, sym_payload) = build_request(
            &EmbeddingKind::OpenAiCompat("nvidia".into()),
            "nvidia",
            "nvidia/nvclip",
            &json!({ "input": "hello", "input_type": "query" }),
            &creds,
        )
        .unwrap();
        assert!(sym_payload.get("input_type").is_none());
        assert!(sym_payload.get("encoding_format").is_none());

        let (_, _, asym_payload) = build_request(
            &EmbeddingKind::OpenAiCompat("nvidia".into()),
            "nvidia",
            "nvidia/nemotron-3.5-embed-8b",
            &json!({ "input": "hello", "encoding_format": "base64", "input_type": "passage" }),
            &creds,
        )
        .unwrap();
        assert_eq!(asym_payload["input_type"], json!("passage"));
        assert_eq!(asym_payload["encoding_format"], json!("base64"));
    }
}

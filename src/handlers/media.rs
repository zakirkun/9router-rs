//! Media & auxiliary LLM endpoints:
//! `POST /v1/images/generations`, `POST /v1/audio/speech`, `POST /v1/audio/transcriptions`,
//! `POST /v1/responses/compact`, `GET /api/tags` (Ollama model list).

use crate::auth::api_key::extract_client_api_key;
use crate::error::error_response;
use crate::registry;
use crate::routing::credentials::CredentialLookup;
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashSet;

/// Resolve upstream base URL for OpenAI-compatible media subpaths (`/audio/transcriptions`).
fn media_upstream_url(
    provider: &str,
    subpath: &str,
    creds: &crate::types::Credentials,
) -> Option<String> {
    if registry::is_openai_compatible(provider) {
        let base = creds
            .psd_str("baseUrl")
            .filter(|s| !s.is_empty())
            .unwrap_or("https://api.openai.com/v1")
            .trim_end_matches('/');
        return Some(format!("{base}{subpath}"));
    }
    let transport = registry::transport(provider)?;
    let raw = transport
        .base_url
        .as_deref()
        .or_else(|| transport.base_urls.first().map(String::as_str))?;
    let trimmed = raw
        .trim_end_matches('/')
        .trim_end_matches("/chat/completions")
        .trim_end_matches("/responses");
    Some(format!("{trimmed}{subpath}"))
}

/// `POST /v1/images/generations`.
pub async fn handle_images_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    crate::handlers::media_adapters::handle_images_generations_multi(
        &state,
        &headers,
        uri.query(),
        body_bytes,
    )
    .await
}

/// `POST /v1/audio/speech`.
pub async fn handle_audio_speech(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    crate::handlers::media_adapters::handle_audio_speech_multi(
        &state,
        &headers,
        uri.query(),
        body_bytes,
    )
    .await
}

/// `POST /v1/responses/compact` — matches `src/app/api/v1/responses/compact/route.js` (`body._compact = true`).
pub async fn handle_responses_compact(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let Ok(mut body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    if let Some(obj) = body.as_object_mut() {
        obj.insert("_compact".into(), json!(true));
    }
    crate::handlers::chat::handle_chat_body(&state, &headers, "/v1/responses", uri.query(), body)
        .await
}

/// `POST /v1/audio/transcriptions` — multipart/form-data forwarding with model prefix stripping.
pub async fn handle_audio_transcriptions(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.require_api_key() {
        let Some(key) = extract_client_api_key(&headers, uri.query()) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let Some(boundary) = extract_multipart_boundary(&content_type) else {
        return error_response(
            400,
            "Content-Type must be multipart/form-data with a boundary",
            &[],
        );
    };

    let Some(raw_model) = extract_multipart_field(&body_bytes, &boundary, "model") else {
        return error_response(400, "Missing multipart field 'model'", &[]);
    };
    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, &headers, uri.query()).await {
        if let Ok(Some(denied)) = ctx.enforce(&state.db, &raw_model).await {
            return denied;
        }
    }

    let info = match get_model_info(&state.db, &raw_model).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;

    let excluded = HashSet::new();
    let creds = match state
        .credentials
        .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
        .await
    {
        Ok(CredentialLookup::Found(c)) => *c,
        Ok(CredentialLookup::AllRateLimited {
            retry_after_human, ..
        }) => {
            return error_response(
                503,
                &format!("All accounts unavailable ({retry_after_human})"),
                &[],
            );
        }
        Ok(CredentialLookup::None) => {
            return error_response(
                404,
                &format!("No active credentials for provider: {provider}"),
                &[],
            );
        }
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };

    // Specialized non-OpenAI STT adapters (Deepgram, AssemblyAI, Gemini, HuggingFace)
    if matches!(
        provider.as_str(),
        "deepgram" | "assemblyai" | "gemini" | "google_ai_studio" | "huggingface"
    ) {
        if let Some((audio_bytes, audio_mime)) =
            crate::handlers::media_adapters::extract_multipart_file_bytes(&body_bytes, &boundary)
        {
            if let Some(resp) = crate::handlers::media_adapters::try_specialized_stt(
                &state,
                &provider,
                &model,
                &audio_bytes,
                &audio_mime,
                &creds,
            )
            .await
            {
                return resp;
            }
        }
    }

    let Some(url) = media_upstream_url(&provider, "/audio/transcriptions", &creds) else {
        return error_response(
            400,
            &format!("Provider {provider} does not support /audio/transcriptions"),
            &[],
        );
    };
    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };

    let rewritten = replace_multipart_field(&body_bytes, &boundary, "model", &model)
        .unwrap_or_else(|| body_bytes.to_vec());

    let mut req = client
        .post(&url)
        .header("Content-Type", content_type)
        .body(rewritten);
    if let Some(tok) = creds.token() {
        if provider == "elevenlabs" {
            req = req.header("xi-api-key", tok);
        } else {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
    }

    match tokio::time::timeout(state.config.fetch_connect_timeout, req.send()).await {
        Ok(Ok(upstream)) => {
            let status =
                StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let ct = upstream
                .headers()
                .get(header::CONTENT_TYPE)
                .cloned()
                .unwrap_or_else(|| HeaderValue::from_static("application/json"));
            let bytes = upstream.bytes().await.unwrap_or_default();
            let mut resp = Response::new(Body::from(bytes));
            *resp.status_mut() = status;
            resp.headers_mut().insert(header::CONTENT_TYPE, ct);
            resp.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_ORIGIN,
                HeaderValue::from_static("*"),
            );
            resp
        }
        Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
        Err(_) => error_response(504, "Upstream request timed out", &[]),
    }
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed
            .strip_prefix("boundary=")
            .or_else(|| trimmed.strip_prefix("BOUNDARY="))
        {
            let cleaned = rest.trim().trim_matches('"');
            if !cleaned.is_empty() {
                return Some(cleaned.to_string());
            }
        }
    }
    None
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn locate_multipart_field_span(
    body: &[u8],
    boundary: &str,
    field_name: &str,
) -> Option<(usize, usize)> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let target_needle = format!("name=\"{field_name}\"");
    let mut pos = 0usize;
    while let Some(rel) = find_bytes(&body[pos..], delim_bytes) {
        let part_start = pos + rel + delim_bytes.len();
        if body.get(part_start..part_start + 2) == Some(b"--") {
            break;
        }
        let header_start = if body.get(part_start..part_start + 2) == Some(b"\r\n") {
            part_start + 2
        } else if body.get(part_start..part_start + 1) == Some(b"\n") {
            part_start + 1
        } else {
            part_start
        };
        let next_delim_rel = find_bytes(&body[header_start..], delim_bytes)?;
        let part_end = header_start + next_delim_rel;
        let sep_len;
        let header_sep_rel = if let Some(r) = find_bytes(&body[header_start..part_end], b"\r\n\r\n")
        {
            sep_len = 4;
            r
        } else if let Some(r) = find_bytes(&body[header_start..part_end], b"\n\n") {
            sep_len = 2;
            r
        } else {
            pos = part_end;
            continue;
        };
        let header_text =
            String::from_utf8_lossy(&body[header_start..header_start + header_sep_rel]);
        if header_text.contains(&target_needle) {
            let val_start = header_start + header_sep_rel + sep_len;
            let mut val_end = part_end;
            if val_end >= val_start + 2 && &body[val_end - 2..val_end] == b"\r\n" {
                val_end -= 2;
            } else if val_end > val_start && body[val_end - 1] == b'\n' {
                val_end -= 1;
            }
            return Some((val_start, val_end));
        }
        pos = part_end;
    }
    None
}

fn extract_multipart_field(body: &[u8], boundary: &str, field_name: &str) -> Option<String> {
    let (start, end) = locate_multipart_field_span(body, boundary, field_name)?;
    let val = String::from_utf8_lossy(&body[start..end])
        .trim()
        .to_string();
    if val.is_empty() {
        None
    } else {
        Some(val)
    }
}

fn replace_multipart_field(
    body: &[u8],
    boundary: &str,
    field_name: &str,
    new_val: &str,
) -> Option<Vec<u8>> {
    let (start, end) = locate_multipart_field_span(body, boundary, field_name)?;
    let mut out = Vec::with_capacity(body.len() + new_val.len());
    out.extend_from_slice(&body[..start]);
    out.extend_from_slice(new_val.as_bytes());
    out.extend_from_slice(&body[end..]);
    Some(out)
}

/// Validate a user-supplied URL for `/v1/web/fetch` (SSRF guard rejecting private/loopback/metadata IPs).
pub async fn validate_public_http_url(raw: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "Invalid URL".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err("Only http and https URLs are allowed".to_string());
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "URL missing host".to_string())?
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || host == "metadata.google.internal"
    {
        return Err("Fetching private or local hostnames is forbidden".to_string());
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        if !is_public_ip(ip) {
            return Err(
                "Fetching private, loopback, or link-local IP addresses is forbidden".into(),
            );
        }
        return Ok(parsed);
    }
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = tokio::net::lookup_host((host.as_str(), port))
        .await
        .map_err(|_| "Failed to resolve host".to_string())?;
    let mut saw_any = false;
    for sa in addrs {
        saw_any = true;
        if !is_public_ip(sa.ip()) {
            return Err("Target hostname resolves to a private or non-public IP address".into());
        }
    }
    if !saw_any {
        return Err("Hostname resolved to no addresses".to_string());
    }
    Ok(parsed)
}

fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            let is_cgnat = a == 100 && (64..=127).contains(&b);
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || v4.is_multicast()
                || is_cgnat)
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(mapped));
            }
            let seg0 = v6.segments()[0];
            let is_ula = (seg0 & 0xfe00) == 0xfc00;
            let is_link_local = (seg0 & 0xffc0) == 0xfe80;
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_ula
                || is_link_local)
        }
    }
}

fn html_to_clean_text(html: &str) -> (Option<String>, String) {
    let lower = html.to_ascii_lowercase();
    let title = lower.find("<title>").and_then(|start| {
        let after = start + 7;
        lower[after..].find("</title>").map(|end| {
            html[after..after + end]
                .replace(['\r', '\n'], " ")
                .trim()
                .to_string()
        })
    });
    let mut out = String::with_capacity(html.len().min(65536));
    let mut in_tag = false;
    let mut in_skip_block = false;
    let bytes = html.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest_lower = &lower[i..];
            if rest_lower.starts_with("<script") || rest_lower.starts_with("<style") {
                in_skip_block = true;
            } else if rest_lower.starts_with("</script") || rest_lower.starts_with("</style") {
                in_skip_block = false;
            }
            in_tag = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'>' {
            in_tag = false;
            if !in_skip_block && !out.ends_with(' ') && !out.ends_with('\n') {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        if !in_tag && !in_skip_block {
            if let Some(ch) = html[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
                continue;
            }
        }
        i += 1;
    }
    let cleaned = out.split_whitespace().collect::<Vec<_>>().join(" ");
    (title, cleaned)
}

/// `POST /v1/web/fetch` — SSRF-safe web URL fetch and text extraction.
pub async fn handle_web_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.require_api_key() {
        let Some(key) = extract_client_api_key(&headers, uri.query()) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let Some(raw_url) = body
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_response(400, "Missing 'url' field", &[]);
    };
    let max_chars = body
        .get("maxChars")
        .or_else(|| body.get("max_chars"))
        .or_else(|| body.get("maxCharacters"))
        .and_then(Value::as_u64)
        .unwrap_or(50_000)
        .clamp(100, 200_000) as usize;
    let format = body
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("markdown");

    // Dispatch to configured fetch provider when explicitly requested (`firecrawl`, `jina-reader`,
    // `tavily`, `exa`, `ollama`, `tinyfish`) before falling back to SSRF-safe direct HTTP fetch.
    if let Some(prov) = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(resp) = crate::handlers::media_adapters::try_provider_web_fetch(
            &state, raw_url, prov, format, max_chars,
        )
        .await
        {
            return resp;
        }
    }

    let validated = match validate_public_http_url(raw_url).await {
        Ok(u) => u,
        Err(msg) => return error_response(400, &msg, &[]),
    };

    let client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(20))
        .user_agent("9Router-WebFetch/1.0")
        .build()
    {
        Ok(c) => c,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };

    match client.get(validated.as_str()).send().await {
        Ok(resp) => {
            let status = resp.status().as_u16();
            let content_type = resp
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("text/plain")
                .to_string();
            let raw_text = resp.text().await.unwrap_or_default();
            let (title, text) = if content_type.to_ascii_lowercase().contains("html") {
                html_to_clean_text(&raw_text)
            } else {
                (None, raw_text)
            };
            let truncated: String = text.chars().take(max_chars).collect();
            crate::error::json_response(
                200,
                &json!({
                    "url": validated.as_str(),
                    "status": status,
                    "contentType": content_type,
                    "title": title,
                    "content": truncated,
                }),
                &[("access-control-allow-origin".to_string(), "*".to_string())],
            )
        }
        Err(e) => error_response(502, &format!("Web fetch failed: {e}"), &[]),
    }
}

/// `POST /v1/search` — route web search queries through all 15 configured dedicated search providers.
pub async fn handle_web_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    crate::handlers::media_adapters::handle_web_search_expanded(
        &state,
        &headers,
        uri.query(),
        body_bytes,
    )
    .await
}

/// `GET /api/tags` — matches `src/app/api/tags/route.js` + `open-sse/config/ollamaModels.js`.
pub async fn handle_ollama_tags() -> Response {
    let body = json!({
        "models": [
            {
                "name": "llama3.2",
                "modified_at": "2025-12-26T00:00:00Z",
                "size": 2_000_000_000_i64,
                "digest": "abc123def456",
                "details": {
                    "format": "gguf",
                    "family": "llama",
                    "parameter_size": "3B",
                    "quantization_level": "Q4_K_M"
                }
            },
            {
                "name": "qwen2.5",
                "modified_at": "2025-12-26T00:00:00Z",
                "size": 4_000_000_000_i64,
                "digest": "def456abc123",
                "details": {
                    "format": "gguf",
                    "family": "qwen",
                    "parameter_size": "7B",
                    "quantization_level": "Q4_K_M"
                }
            }
        ]
    });
    crate::error::json_response(
        200,
        &body,
        &[
            ("access-control-allow-origin".to_string(), "*".to_string()),
            (
                "access-control-allow-methods".to_string(),
                "GET, OPTIONS".to_string(),
            ),
            ("access-control-allow-headers".to_string(), "*".to_string()),
        ],
    )
}

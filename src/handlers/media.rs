//! Media & auxiliary LLM endpoints:
//! `POST /v1/images/generations`, `POST /v1/audio/speech`, `POST /v1/audio/transcriptions`,
//! `POST /v1/responses/compact`, `GET /api/tags` (Ollama model list).

use crate::auth::api_key::extract_client_api_key;
use crate::error::error_response;
use crate::handlers::models::build_models_list;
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

/// Resolve upstream base URL for OpenAI-compatible media subpaths (`/images/generations`,
/// `/audio/speech`, `/responses/compact`).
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

async fn forward_json_media(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
    subpath: &str,
) -> Response {
    let Ok(mut body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let settings = state.db.get_settings().await.unwrap_or_default();
    if settings.require_api_key() {
        let Some(key) = extract_client_api_key(headers, query) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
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

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
        if let Ok(Some(denied)) = ctx.enforce(&state.db, &model_str).await {
            return denied;
        }
    }

    let info = match get_model_info(&state.db, &model_str).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;
    if let Some(obj) = body.as_object_mut() {
        obj.insert("model".into(), json!(model));
    }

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

    let Some(url) = media_upstream_url(&provider, subpath, &creds) else {
        return error_response(
            400,
            &format!("Provider {provider} does not support {subpath}"),
            &[],
        );
    };
    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .body(serde_json::to_vec(&body).unwrap_or_default());
    if let Some(tok) = creds.token() {
        req = req.header("Authorization", format!("Bearer {tok}"));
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

/// `POST /v1/images/generations`.
pub async fn handle_images_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    forward_json_media(
        &state,
        &headers,
        uri.query(),
        body_bytes,
        "/images/generations",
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
    forward_json_media(&state, &headers, uri.query(), body_bytes, "/audio/speech").await
}

/// `POST /v1/responses/compact`.
pub async fn handle_responses_compact(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    forward_json_media(
        &state,
        &headers,
        uri.query(),
        body_bytes,
        "/responses/compact",
    )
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
        req = req.header("Authorization", format!("Bearer {tok}"));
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
        .and_then(Value::as_u64)
        .unwrap_or(50_000)
        .clamp(100, 200_000) as usize;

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

/// `POST /v1/search` — route web search queries through configured search provider connections
/// (Tavily, Brave, Exa, Serper, Perplexity, Jina AI).
pub async fn handle_web_search(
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
    let Some(query_str) = body
        .get("query")
        .or_else(|| body.get("q"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return error_response(400, "Missing 'query' field", &[]);
    };
    let max_results = body
        .get("max_results")
        .or_else(|| body.get("maxResults"))
        .or_else(|| body.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(1, 20);

    let requested_provider = body
        .get("provider")
        .or_else(|| body.get("model"))
        .and_then(Value::as_str)
        .map(|s| s.split('/').next().unwrap_or(s))
        .map(registry::resolve_provider_alias);

    let candidates = match requested_provider {
        Some(p) => vec![p],
        None => vec![
            "tavily".to_string(),
            "brave-search".to_string(),
            "exa".to_string(),
            "serper".to_string(),
            "perplexity".to_string(),
        ],
    };

    let mut chosen: Option<(String, crate::types::Credentials)> = None;
    for cand in &candidates {
        let excluded = HashSet::new();
        if let Ok(CredentialLookup::Found(creds)) = state
            .credentials
            .get_provider_credentials(&state.db, cand, &excluded, None)
            .await
        {
            chosen = Some((cand.clone(), *creds));
            break;
        }
    }

    let Some((provider, creds)) = chosen else {
        return error_response(
            404,
            "No active search provider credentials configured (supported: tavily, brave-search, exa, serper, perplexity)",
            &[],
        );
    };

    let token = creds.token().unwrap_or("").to_string();
    let (url, req_method, auth_hdr, req_body) = match provider.as_str() {
        "tavily" => (
            "https://api.tavily.com/search".to_string(),
            "POST",
            None,
            Some(json!({
                "api_key": token,
                "query": query_str,
                "max_results": max_results,
            })),
        ),
        "exa" => (
            "https://api.exa.ai/search".to_string(),
            "POST",
            Some(("x-api-key", token.clone())),
            Some(json!({
                "query": query_str,
                "numResults": max_results,
            })),
        ),
        "serper" => (
            "https://google.serper.dev/search".to_string(),
            "POST",
            Some(("X-API-KEY", token.clone())),
            Some(json!({
                "q": query_str,
                "num": max_results,
            })),
        ),
        "brave-search" => {
            let encoded: String =
                url::form_urlencoded::byte_serialize(query_str.as_bytes()).collect();
            (
                format!("https://api.search.brave.com/res/v1/web/search?q={encoded}&count={max_results}"),
                "GET",
                Some(("X-Subscription-Token", token.clone())),
                None,
            )
        }
        _ => (
            "https://api.perplexity.ai/search".to_string(),
            "POST",
            Some(("Authorization", format!("Bearer {token}"))),
            Some(json!({
                "query": query_str,
                "max_results": max_results,
            })),
        ),
    };

    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };
    let mut req = if req_method == "GET" {
        client.get(&url)
    } else {
        client.post(&url).header("Content-Type", "application/json")
    };
    if let Some((hk, hv)) = auth_hdr {
        req = req.header(hk, hv);
    }
    if let Some(b) = req_body {
        req = req.body(serde_json::to_vec(&b).unwrap_or_default());
    }

    match tokio::time::timeout(std::time::Duration::from_secs(20), req.send()).await {
        Ok(Ok(upstream)) => {
            let status = upstream.status().as_u16();
            let raw: Value = upstream.json().await.unwrap_or_else(|_| json!({}));
            if !(200..300).contains(&status) {
                return error_response(status, &raw.to_string(), &[]);
            }
            let results: Vec<Value> = raw
                .get("results")
                .or_else(|| raw.get("organic"))
                .or_else(|| raw.get("web").and_then(|w| w.get("results")))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .take(max_results as usize)
                        .map(|r| {
                            json!({
                                "title": r.get("title").and_then(Value::as_str).unwrap_or(""),
                                "url": r.get("url").or_else(|| r.get("link")).and_then(Value::as_str).unwrap_or(""),
                                "snippet": r.get("content").or_else(|| r.get("snippet")).or_else(|| r.get("description")).or_else(|| r.get("text")).and_then(Value::as_str).unwrap_or(""),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            crate::error::json_response(
                200,
                &json!({
                    "query": query_str,
                    "provider": provider,
                    "results": results,
                }),
                &[("access-control-allow-origin".to_string(), "*".to_string())],
            )
        }
        Ok(Err(e)) => error_response(502, &format!("Search request failed: {e}"), &[]),
        Err(_) => error_response(504, "Search request timed out", &[]),
    }
}

/// `GET /api/tags` — Ollama-compatible local model listing derived from active `/v1/models`.
pub async fn handle_ollama_tags(State(state): State<AppState>) -> Response {
    let items = build_models_list(&state, &["llm"]).await;
    let now = crate::db::now_iso();
    let models: Vec<Value> = items
        .into_iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            Some(json!({
                "name": id,
                "model": id,
                "modified_at": now,
                "size": 0,
                "digest": "",
                "details": {
                    "format": "gguf",
                    "family": m.get("owned_by").and_then(Value::as_str).unwrap_or("9router"),
                    "parameter_size": "",
                    "quantization_level": ""
                }
            }))
        })
        .collect();
    crate::error::json_response(
        200,
        &json!({ "models": models }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

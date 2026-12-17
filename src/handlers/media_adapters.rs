//! Multi-provider media adapters for Image Generation, TTS + Voices, STT,
//! Web Search (15 providers + chat fallback), and Web Fetch (6 providers + SSRF HTTP fallback)
//! (reference: `open-sse/handlers/{imageGenerationCore,ttsCore,sttCore}.js`,
//! `open-sse/handlers/{imageProviders,ttsProviders,search,fetch}/*`,
//! `src/app/api/media-providers/tts/*`, `src/app/api/v1/audio/voices/route.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, json_response, unavailable_response};
use crate::executor::{refresh_with_retry, DefaultExecutor};
use crate::registry;
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

// ─────────────────────────────────────────────────────────────────────────────
// Audio helpers (PCM → WAV 44-byte RIFF header for Gemini TTS)
// ─────────────────────────────────────────────────────────────────────────────

/// Wrap raw 16-bit signed little-endian PCM bytes into a standard RIFF WAV container.
pub fn pcm_to_wav(pcm: &[u8], sample_rate: u32, channels: u16, bits_per_sample: u16) -> Vec<u8> {
    let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample) / 8;
    let block_align = channels * bits_per_sample / 8;
    let data_len = pcm.len() as u32;
    let chunk_size = 36u32.saturating_add(data_len);
    let mut wav = Vec::with_capacity(44 + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&chunk_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

// ─────────────────────────────────────────────────────────────────────────────
// Multi-Provider Image Generation (`POST /v1/images/generations`)
// ─────────────────────────────────────────────────────────────────────────────

type BuiltMediaRequest = (String, Vec<(String, String)>, Value);

fn build_image_request(
    provider: &str,
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<BuiltMediaRequest, String> {
    let prompt = body
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "Missing required field: prompt".to_string())?;
    let tok = creds.token().unwrap_or("");
    let mut headers = vec![("Content-Type".to_string(), "application/json".to_string())];

    match provider {
        "gemini" | "google_ai_studio" => {
            if model.to_ascii_lowercase().contains("imagen") {
                let url = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:predict?key={tok}"
                );
                let payload = json!({
                    "instances": [{ "prompt": prompt }],
                    "parameters": {
                        "sampleCount": body.get("n").and_then(Value::as_u64).unwrap_or(1),
                        "aspectRatio": body.get("aspect_ratio").and_then(Value::as_str).unwrap_or("1:1"),
                    }
                });
                Ok((url, headers, payload))
            } else {
                let url = format!(
                    "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={tok}"
                );
                let payload = json!({
                    "contents": [{ "role": "user", "parts": [{ "text": prompt }] }],
                    "generationConfig": { "responseModalities": ["TEXT", "IMAGE"] }
                });
                Ok((url, headers, payload))
            }
        }
        "stability" | "stability-ai" => {
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            headers.push(("Accept".into(), "application/json".into()));
            let url = format!("https://api.stability.ai/v2beta/stable-image/generate/{model}");
            Ok((
                url,
                headers,
                json!({
                    "prompt": prompt,
                    "output_format": body.get("output_format").and_then(Value::as_str).unwrap_or("png"),
                }),
            ))
        }
        "bfl" | "black-forest-labs" => {
            headers.push(("x-key".into(), tok.to_string()));
            let url = format!("https://api.bfl.ml/v1/{model}");
            Ok((
                url,
                headers,
                json!({
                    "prompt": prompt,
                    "width": body.get("width").and_then(Value::as_u64).unwrap_or(1024),
                    "height": body.get("height").and_then(Value::as_u64).unwrap_or(1024),
                }),
            ))
        }
        "fal" | "fal-ai" => {
            headers.push(("Authorization".into(), format!("Key {tok}")));
            let url = format!("https://fal.run/{model}");
            Ok((url, headers, json!({ "prompt": prompt })))
        }
        "huggingface" | "hf" => {
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            let url = format!("https://router.huggingface.co/hf-inference/models/{model}");
            Ok((url, headers, json!({ "inputs": prompt })))
        }
        "cloudflare" | "cloudflare-ai" => {
            let acct = creds
                .psd_str("accountId")
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    "Cloudflare AI requires accountId in providerSpecificData".to_string()
                })?;
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            let url =
                format!("https://api.cloudflare.com/client/v4/accounts/{acct}/ai/run/{model}");
            Ok((url, headers, json!({ "prompt": prompt })))
        }
        "sd-webui" => {
            let base = creds
                .psd_str("baseUrl")
                .unwrap_or("http://127.0.0.1:7860")
                .trim_end_matches('/');
            let url = format!("{base}/sdapi/v1/txt2img");
            Ok((
                url,
                headers,
                json!({
                    "prompt": prompt,
                    "steps": body.get("steps").and_then(Value::as_u64).unwrap_or(20),
                    "width": body.get("width").and_then(Value::as_u64).unwrap_or(1024),
                    "height": body.get("height").and_then(Value::as_u64).unwrap_or(1024),
                }),
            ))
        }
        "comfyui" => {
            let base = creds
                .psd_str("baseUrl")
                .unwrap_or("http://127.0.0.1:8188")
                .trim_end_matches('/');
            Ok((format!("{base}/prompt"), headers, body.clone()))
        }
        "runwayml" => {
            headers.push(("Authorization".into(), format!("Bearer {tok}")));
            headers.push(("X-Runway-Version".into(), "2024-11-06".into()));
            Ok((
                "https://api.dev.runwayml.com/v1/text_to_image".to_string(),
                headers,
                json!({ "model": model, "promptText": prompt, "ratio": "1024:1024" }),
            ))
        }
        _ => {
            // OpenAI & OpenAI-compatible image providers (openai, xai, together, fireworks, groq, etc.)
            let base = if registry::is_openai_compatible(provider) {
                creds
                    .psd_str("baseUrl")
                    .filter(|s| !s.is_empty())
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .to_string()
            } else if let Some(u) = registry::entry(provider)
                .and_then(|e| {
                    e.extra
                        .get("media")
                        .and_then(|m| m.get("imageConfig"))
                        .or_else(|| e.extra.get("imageConfig"))
                })
                .and_then(|c| c.get("baseUrl"))
                .and_then(Value::as_str)
            {
                u.trim_end_matches('/').to_string()
            } else if let Some(t) = registry::transport(provider) {
                t.base_url
                    .as_deref()
                    .or_else(|| t.base_urls.first().map(String::as_str))
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/responses")
                    .to_string()
            } else {
                "https://api.openai.com/v1".to_string()
            };
            let url = if base.ends_with("/images/generations") {
                base
            } else {
                format!("{base}/images/generations")
            };
            if !tok.is_empty() {
                headers.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let mut out = body.clone();
            if let Some(obj) = out.as_object_mut() {
                obj.insert("model".into(), json!(model));
            }
            Ok((url, headers, out))
        }
    }
}

fn normalize_image_response(provider: &str, raw: Value) -> Value {
    if raw.get("data").is_some_and(Value::is_array) {
        return raw;
    }
    let created = chrono::Utc::now().timestamp();
    let mut items = Vec::new();
    match provider {
        "gemini" | "google_ai_studio" => {
            if let Some(preds) = raw.get("predictions").and_then(Value::as_array) {
                for p in preds {
                    if let Some(b64) = p.get("bytesBase64Encoded").and_then(Value::as_str) {
                        items.push(json!({ "b64_json": b64 }));
                    }
                }
            }
            if let Some(cands) = raw.get("candidates").and_then(Value::as_array) {
                for c in cands {
                    if let Some(parts) = c
                        .get("content")
                        .and_then(|ct| ct.get("parts"))
                        .and_then(Value::as_array)
                    {
                        for part in parts {
                            if let Some(b64) = part
                                .get("inlineData")
                                .and_then(|d| d.get("data"))
                                .and_then(Value::as_str)
                            {
                                items.push(json!({ "b64_json": b64 }));
                            }
                        }
                    }
                }
            }
        }
        "sd-webui" => {
            if let Some(imgs) = raw.get("images").and_then(Value::as_array) {
                for img in imgs {
                    if let Some(b64) = img.as_str() {
                        items.push(json!({ "b64_json": b64 }));
                    }
                }
            }
        }
        "fal" | "fal-ai" => {
            if let Some(imgs) = raw.get("images").and_then(Value::as_array) {
                for img in imgs {
                    if let Some(u) = img.get("url").and_then(Value::as_str) {
                        items.push(json!({ "url": u }));
                    }
                }
            }
        }
        "cloudflare" | "cloudflare-ai" => {
            if let Some(b64) = raw
                .get("result")
                .and_then(|r| r.get("image"))
                .and_then(Value::as_str)
            {
                items.push(json!({ "b64_json": b64 }));
            }
        }
        "stability" | "stability-ai" => {
            if let Some(b64) = raw.get("image").and_then(Value::as_str) {
                items.push(json!({ "b64_json": b64 }));
            }
        }
        _ => {}
    }
    if items.is_empty() {
        raw
    } else {
        json!({ "created": created, "data": items })
    }
}

/// Multi-provider `POST /v1/images/generations` with account rotation, 401/403 refresh & binary output.
pub async fn handle_images_generations_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(key) = extract_client_api_key(headers, query) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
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
    let binary_output = body.get("response_format").and_then(Value::as_str) == Some("binary");

    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err = None;

    loop {
        let mut creds = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            Ok(CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                ..
            }) => {
                return unavailable_response(
                    503,
                    &format!("All accounts unavailable ({retry_after_human})"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            Ok(CredentialLookup::None) => {
                return error_response(
                    last_status.unwrap_or(404),
                    last_err
                        .as_deref()
                        .unwrap_or(&format!("No active credentials for provider: {provider}")),
                    &[],
                );
            }
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        let (url, hdrs, req_body) = match build_image_request(&provider, &model, &body, &creds) {
            Ok(r) => r,
            Err(msg) => return error_response(400, &msg, &[]),
        };
        let client = match state.http.client_for(&url, Some(&creds)) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };
        let send_call = |h_list: &[(String, String)], target: &str| {
            let mut r = client
                .post(target)
                .body(serde_json::to_vec(&req_body).unwrap_or_default());
            for (k, v) in h_list {
                r = r.header(k.as_str(), v.as_str());
            }
            r.send()
        };

        let mut upstream =
            match tokio::time::timeout(state.config.fetch_connect_timeout, send_call(&hdrs, &url))
                .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
                Err(_) => return error_response(504, "Image generation timed out", &[]),
            };

        let init_st = upstream.status().as_u16();
        if (init_st == 401 || init_st == 403) && creds.refresh_token.is_some() {
            let exec = DefaultExecutor::new(&provider);
            if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await {
                if let Some(at) = refreshed.access_token {
                    creds.access_token = Some(at);
                    if let Ok((u2, h2, _)) = build_image_request(&provider, &model, &body, &creds) {
                        if let Ok(Ok(retry)) = tokio::time::timeout(
                            state.config.fetch_connect_timeout,
                            send_call(&h2, &u2),
                        )
                        .await
                        {
                            upstream = retry;
                        }
                    }
                }
            }
        }

        let status = upstream.status().as_u16();
        let ct = upstream
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/json")
            .to_string();
        let bytes = upstream.bytes().await.unwrap_or_default();

        if (200..300).contains(&status) {
            if !conn_id.is_empty() && conn_id != "noauth" {
                let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
            }
            // Binary image directly from HuggingFace / Cloudflare
            if ct.starts_with("image/") {
                if binary_output {
                    let mut resp = Response::new(Body::from(bytes));
                    *resp.status_mut() = StatusCode::OK;
                    if let Ok(hv) = HeaderValue::from_str(&ct) {
                        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
                    }
                    resp.headers_mut().insert(
                        header::ACCESS_CONTROL_ALLOW_ORIGIN,
                        HeaderValue::from_static("*"),
                    );
                    return resp;
                }
                let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                return json_response(
                    200,
                    &json!({ "created": chrono::Utc::now().timestamp(), "data": [{ "b64_json": b64 }] }),
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                );
            }
            let raw_json: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
            let normalized = normalize_image_response(&provider, raw_json);
            if binary_output {
                if let Some(b64) = normalized
                    .get("data")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|d| d.get("b64_json"))
                    .and_then(Value::as_str)
                {
                    if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(b64) {
                        let mut resp = Response::new(Body::from(decoded));
                        *resp.status_mut() = StatusCode::OK;
                        resp.headers_mut()
                            .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
                        resp.headers_mut().insert(
                            header::ACCESS_CONTROL_ALLOW_ORIGIN,
                            HeaderValue::from_static("*"),
                        );
                        return resp;
                    }
                }
            }
            return json_response(
                200,
                &normalized,
                &[("access-control-allow-origin".to_string(), "*".to_string())],
            );
        }

        let err_str = String::from_utf8_lossy(&bytes).into_owned();
        if matches!(status, 401 | 403 | 429 | 502 | 503)
            && !conn_id.is_empty()
            && conn_id != "noauth"
        {
            let _ = mark_account_unavailable(
                &state.db,
                &conn_id,
                status,
                &err_str,
                Some(&provider),
                Some(&model),
                None,
            )
            .await;
            excluded.insert(conn_id);
            last_status = Some(status);
            last_err = Some(err_str);
            continue;
        }
        return error_response(status, &err_str, &[]);
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Multi-Provider TTS (`POST /v1/audio/speech`) + Voices Catalog APIs
// ─────────────────────────────────────────────────────────────────────────────

/// Multi-provider `POST /v1/audio/speech` supporting OpenAI, ElevenLabs, Deepgram,
/// MiniMax, Gemini (PCM→WAV), Google TTS, Cartesia, PlayHT, Fish Audio, Inworld,
/// Hyperbolic, Nvidia, HuggingFace, xAI, OpenRouter, and Self-Hosted TTS.
pub async fn handle_audio_speech_multi(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(key) = extract_client_api_key(headers, query) else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(&key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let input = body
        .get("input")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if input.is_empty() {
        return error_response(400, "Missing required field: input", &[]);
    }
    let model_str = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("openai/tts-1")
        .to_string();
    let voice = body.get("voice").and_then(Value::as_str).unwrap_or("alloy");
    let response_format = body
        .get("response_format")
        .and_then(Value::as_str)
        .unwrap_or("mp3");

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

    // Google Translate TTS (no auth required)
    if provider == "google-tts" {
        let lang = body.get("language").and_then(Value::as_str).unwrap_or("en");
        let q: String = url::form_urlencoded::byte_serialize(input.as_bytes()).collect();
        let url = format!(
            "https://translate.google.com/translate_tts?ie=UTF-8&tl={lang}&client=tw-ob&q={q}"
        );
        let client = match state.http.client_for(&url, None) {
            Ok(c) => c,
            Err(e) => return error_response(502, &e, &[]),
        };
        return match tokio::time::timeout(
            Duration::from_secs(20),
            client.get(&url).header("User-Agent", "Mozilla/5.0").send(),
        )
        .await
        {
            Ok(Ok(resp)) if resp.status().is_success() => {
                let bytes = resp.bytes().await.unwrap_or_default();
                format_tts_output(bytes.to_vec(), "mpeg", response_format)
            }
            Ok(Ok(resp)) => error_response(resp.status().as_u16(), "Google TTS failed", &[]),
            Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
            Err(_) => error_response(504, "Google TTS timed out", &[]),
        };
    }

    let creds = match state
        .credentials
        .get_provider_credentials(&state.db, &provider, &HashSet::new(), Some(&model))
        .await
    {
        Ok(CredentialLookup::Found(c)) => *c,
        Ok(CredentialLookup::AllRateLimited {
            retry_after_ms,
            retry_after_human,
            ..
        }) => {
            return unavailable_response(
                503,
                &format!("All accounts unavailable ({retry_after_human})"),
                retry_after_ms,
                &retry_after_human,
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

    let tok = creds.token().unwrap_or("");
    let (url, hdrs, payload, format_kind): (String, Vec<(String, String)>, Value, &str) =
        match provider.as_str() {
        "elevenlabs" => {
            let vid = if voice.is_empty() || voice == "alloy" {
                "21m00Tcm4TlvDq8ikWAM"
            } else {
                voice
            };
            (
                format!("https://api.elevenlabs.io/v1/text-to-speech/{vid}"),
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("xi-api-key".into(), tok.to_string()),
                    ("Accept".into(), "audio/mpeg".into()),
                ],
                json!({
                    "text": input,
                    "model_id": if model.is_empty() { "eleven_multilingual_v2" } else { model.as_str() }
                }),
                "binary:mpeg",
            )
        }
        "deepgram" => (
            format!("https://api.deepgram.com/v1/speak?model={model}"),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Token {tok}")),
            ],
            json!({ "text": input }),
            "binary:mpeg",
        ),
        "gemini" | "google_ai_studio" => (
            format!("https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={tok}"),
            vec![("Content-Type".into(), "application/json".into())],
            json!({
                "contents": [{ "role": "user", "parts": [{ "text": input }] }],
                "generationConfig": {
                    "responseModalities": ["AUDIO"],
                    "speechConfig": {
                        "voiceConfig": { "prebuiltVoiceConfig": { "voiceName": voice } }
                    }
                }
            }),
            "gemini_pcm",
        ),
        "minimax" => (
            "https://api.minimax.chat/v1/t2a_v2".to_string(),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {tok}")),
            ],
            json!({
                "model": model,
                "text": input,
                "voice_setting": { "voice_id": voice }
            }),
            "minimax_hex",
        ),
        "cartesia" => (
            "https://api.cartesia.ai/tts/bytes".to_string(),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("X-API-Key".into(), tok.to_string()),
                ("Cartesia-Version".into(), "2024-06-10".into()),
            ],
            json!({
                "model_id": model,
                "transcript": input,
                "voice": { "mode": "id", "id": voice },
                "output_format": { "container": "mp3", "encoding": "mp3", "sample_rate": 44100 }
            }),
            "binary:mpeg",
        ),
        "fish-audio" => (
            "https://api.fish.audio/v1/tts".to_string(),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {tok}")),
            ],
            json!({ "text": input, "reference_id": voice, "format": "mp3" }),
            "binary:mpeg",
        ),
        "playht" => (
            "https://api.play.ht/api/v2/tts/stream".to_string(),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {tok}")),
                (
                    "X-USER-ID".into(),
                    creds.psd_str("userId").unwrap_or("").to_string(),
                ),
            ],
            json!({ "text": input, "voice": voice, "output_format": "mp3" }),
            "binary:mpeg",
        ),
        "inworld" => (
            "https://api.inworld.ai/tts/v1/voice".to_string(),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Basic {tok}")),
            ],
            json!({ "text": input, "voiceId": voice, "modelId": model }),
            "json_audio_content",
        ),
        "huggingface" => (
            format!("https://router.huggingface.co/hf-inference/models/{model}"),
            vec![
                ("Content-Type".into(), "application/json".into()),
                ("Authorization".into(), format!("Bearer {tok}")),
            ],
            json!({ "inputs": input }),
            "binary:flac",
        ),
        _ => {
            // OpenAI, xAI, OpenRouter, Hyperbolic, Nvidia, Self-hosted TTS
            let base = if let Some(b) = creds.psd_str("baseUrl").filter(|s| !s.is_empty()) {
                b.trim_end_matches('/').to_string()
            } else if let Some(t) = registry::transport(&provider) {
                t.base_url
                    .as_deref()
                    .unwrap_or("https://api.openai.com/v1")
                    .trim_end_matches('/')
                    .trim_end_matches("/chat/completions")
                    .trim_end_matches("/responses")
                    .to_string()
            } else {
                "https://api.openai.com/v1".to_string()
            };
            let url = if base.ends_with("/audio/speech") {
                base
            } else {
                format!("{base}/audio/speech")
            };
            let mut h = vec![("Content-Type".into(), "application/json".into())];
            if !tok.is_empty() {
                h.push(("Authorization".into(), format!("Bearer {tok}")));
            }
            let mut b = body.clone();
            if let Some(o) = b.as_object_mut() {
                o.insert("model".into(), json!(model));
            }
            (url, h, b, "binary:mpeg")
        }
    };

    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };
    let mut req = client
        .post(&url)
        .body(serde_json::to_vec(&payload).unwrap_or_default());
    for (k, v) in &hdrs {
        req = req.header(k.as_str(), v.as_str());
    }
    match tokio::time::timeout(state.config.fetch_connect_timeout, req.send()).await {
        Ok(Ok(resp)) => {
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.unwrap_or_default();
            if !(200..300).contains(&status) {
                return error_response(status, &String::from_utf8_lossy(&bytes), &[]);
            }
            match format_kind {
                "gemini_pcm" => {
                    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                    let b64 = v
                        .pointer("/candidates/0/content/parts/0/inlineData/data")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let pcm = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    let wav = pcm_to_wav(&pcm, 24_000, 1, 16);
                    format_tts_output(wav, "wav", response_format)
                }
                "minimax_hex" => {
                    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                    let hex_audio = v
                        .pointer("/data/audio")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let raw = hex::decode(hex_audio).unwrap_or_default();
                    format_tts_output(raw, "mpeg", response_format)
                }
                "json_audio_content" => {
                    let v: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
                    let b64 = v
                        .get("audioContent")
                        .or_else(|| v.get("audio"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let raw = base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .unwrap_or_default();
                    format_tts_output(raw, "mpeg", response_format)
                }
                other => {
                    let fmt = other.strip_prefix("binary:").unwrap_or("mpeg");
                    format_tts_output(bytes.to_vec(), fmt, response_format)
                }
            }
        }
        Ok(Err(e)) => error_response(502, &e.to_string(), &[]),
        Err(_) => error_response(504, "TTS upstream timed out", &[]),
    }
}

fn format_tts_output(audio_bytes: Vec<u8>, audio_fmt: &str, response_format: &str) -> Response {
    if response_format == "json" {
        let b64 = base64::engine::general_purpose::STANDARD.encode(&audio_bytes);
        return json_response(
            200,
            &json!({ "audio": b64, "format": audio_fmt }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }
    let len = audio_bytes.len();
    let mut resp = Response::new(Body::from(audio_bytes));
    *resp.status_mut() = StatusCode::OK;
    if let Ok(hv) = HeaderValue::from_str(&format!("audio/{audio_fmt}")) {
        resp.headers_mut().insert(header::CONTENT_TYPE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, hv);
    }
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    resp
}

// ── Voices & Media Provider TTS Management Routes ────────────────────────────
// Reference: `src/lib/ttsVoices.js`, `src/app/api/v1/audio/voices/route.js`,
// `src/app/api/media-providers/tts/{voices,deepgram/voices,elevenlabs/voices,elevenlabs/models,inworld/voices,minimax/voices}/route.js`.

const EDGE_TTS_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0.0.0 Safari/537.36 Edg/130.0.0.0";
const VOICES_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

const GEMINI_PREBUILT_VOICES: &[(&str, &str, &str)] = &[
    ("Zephyr", "en", "Female"),
    ("Puck", "en", "Male"),
    ("Charon", "en", "Male"),
    ("Kore", "en", "Female"),
    ("Fenrir", "en", "Male"),
    ("Leda", "en", "Female"),
    ("Orus", "en", "Male"),
    ("Aoede", "en", "Female"),
    ("Callirrhoe", "en", "Female"),
    ("Autonoe", "en", "Female"),
    ("Enceladus", "en", "Male"),
    ("Iapetus", "en", "Male"),
    ("Umbriel", "en", "Male"),
    ("Algieba", "en", "Male"),
    ("Despina", "en", "Female"),
    ("Erinome", "en", "Female"),
    ("Algenib", "en", "Male"),
    ("Rasalgethi", "en", "Male"),
    ("Laomedeia", "en", "Female"),
    ("Achernar", "en", "Female"),
    ("Alnilam", "en", "Male"),
    ("Schedar", "en", "Male"),
    ("Gacrux", "en", "Female"),
    ("Pulcherrima", "en", "Female"),
    ("Achird", "en", "Male"),
    ("Zubenelgenubi", "en", "Male"),
    ("Vindemiatrix", "en", "Female"),
    ("Sadachbia", "en", "Male"),
    ("Sadaltager", "en", "Male"),
    ("Sulafat", "en", "Female"),
];

fn lang_display_name(code: &str) -> String {
    match code.to_ascii_lowercase().as_str() {
        "af" => "Afrikaans",
        "am" => "Amharic",
        "ar" => "Arabic",
        "az" => "Azerbaijani",
        "bg" => "Bulgarian",
        "bn" => "Bangla",
        "bs" => "Bosnian",
        "ca" => "Catalan",
        "cs" => "Czech",
        "cy" => "Welsh",
        "da" => "Danish",
        "de" => "German",
        "el" => "Greek",
        "en" => "English",
        "es" => "Spanish",
        "et" => "Estonian",
        "fa" => "Persian",
        "fi" => "Finnish",
        "fil" | "tl" => "Filipino",
        "fr" => "French",
        "ga" => "Irish",
        "gl" => "Galician",
        "gu" => "Gujarati",
        "he" => "Hebrew",
        "hi" => "Hindi",
        "hr" => "Croatian",
        "hu" => "Hungarian",
        "id" => "Indonesian",
        "is" => "Icelandic",
        "it" => "Italian",
        "ja" => "Japanese",
        "jv" => "Javanese",
        "ka" => "Georgian",
        "kk" => "Kazakh",
        "km" => "Khmer",
        "kn" => "Kannada",
        "ko" => "Korean",
        "lo" => "Lao",
        "lt" => "Lithuanian",
        "lv" => "Latvian",
        "mk" => "Macedonian",
        "ml" => "Malayalam",
        "mn" => "Mongolian",
        "mr" => "Marathi",
        "ms" => "Malay",
        "mt" => "Maltese",
        "my" => "Burmese",
        "nb" | "no" => "Norwegian",
        "ne" => "Nepali",
        "nl" => "Dutch",
        "pl" => "Polish",
        "ps" => "Pashto",
        "pt" => "Portuguese",
        "ro" => "Romanian",
        "ru" => "Russian",
        "si" => "Sinhala",
        "sk" => "Slovak",
        "sl" => "Slovenian",
        "so" => "Somali",
        "sq" => "Albanian",
        "sr" => "Serbian",
        "su" => "Sundanese",
        "sv" => "Swedish",
        "sw" => "Swahili",
        "ta" => "Tamil",
        "te" => "Telugu",
        "th" => "Thai",
        "tr" => "Turkish",
        "uk" => "Ukrainian",
        "ur" => "Urdu",
        "uz" => "Uzbek",
        "vi" => "Vietnamese",
        "zh" => "Chinese",
        "zu" => "Zulu",
        _ => code,
    }
    .to_string()
}

fn country_display_name(code: &str) -> String {
    match code.to_ascii_uppercase().as_str() {
        "AU" => "Australia",
        "BR" => "Brazil",
        "CA" => "Canada",
        "CN" => "China",
        "DE" => "Germany",
        "ES" => "Spain",
        "FR" => "France",
        "GB" => "United Kingdom",
        "HK" => "Hong Kong SAR China",
        "ID" => "Indonesia",
        "IN" => "India",
        "IT" => "Italy",
        "JP" => "Japan",
        "KR" => "South Korea",
        "MX" => "Mexico",
        "NL" => "Netherlands",
        "PH" => "Philippines",
        "PL" => "Poland",
        "PT" => "Portugal",
        "RU" => "Russia",
        "SA" => "Saudi Arabia",
        "SG" => "Singapore",
        "TH" => "Thailand",
        "TR" => "Turkey",
        "TW" => "Taiwan",
        "UA" => "Ukraine",
        "US" => "United States",
        "VN" => "Vietnam",
        _ => code,
    }
    .to_string()
}

type TimedValueCache = std::sync::Mutex<Option<(Instant, Vec<Value>)>>;
type KeyedTimedValueCache = std::sync::Mutex<HashMap<String, (Instant, Vec<Value>)>>;

fn edge_voices_cache() -> &'static TimedValueCache {
    static CACHE: std::sync::OnceLock<TimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn elevenlabs_voices_cache() -> &'static KeyedTimedValueCache {
    static CACHE: std::sync::OnceLock<KeyedTimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn elevenlabs_models_cache() -> &'static KeyedTimedValueCache {
    static CACHE: std::sync::OnceLock<KeyedTimedValueCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

async fn fetch_edge_tts_voices_raw(state: &AppState) -> Result<Vec<Value>, String> {
    if let Ok(guard) = edge_voices_cache().lock() {
        if let Some((at, cached)) = guard.as_ref() {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://speech.platform.bing.com/consumer/speech/synthesize/readaloud/voices/list?trustedclienttoken=6A5AA1D4EAFF4E9FB37E23D68491D6F4";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.get(url).header("User-Agent", EDGE_TTS_UA).send(),
    )
    .await
    .map_err(|_| "Edge TTS voices fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "Edge TTS voices fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let voices = resp.json::<Vec<Value>>().await.map_err(|e| e.to_string())?;
    if let Ok(mut guard) = edge_voices_cache().lock() {
        *guard = Some((Instant::now(), voices.clone()));
    }
    Ok(voices)
}

async fn fetch_local_device_voices_raw() -> Vec<Value> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<Option<Vec<Value>>>> =
        std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some(cached) = guard.as_ref() {
            return cached.clone();
        }
    }

    let voices = tokio::task::spawn_blocking(|| {
        #[cfg(windows)]
        {
            let script = "Add-Type -AssemblyName System.Speech; $s = New-Object System.Speech.Synthesis.SpeechSynthesizer; $s.GetInstalledVoices() | ForEach-Object { $v = $_.VoiceInfo; [PSCustomObject]@{ Name=$v.Name; Culture=$v.Culture.Name; Gender=$v.Gender } } | ConvertTo-Json -Compress";
            let out = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let parsed: Value = serde_json::from_str(stdout.trim()).ok()?;
            let arr = match parsed {
                Value::Array(a) => a,
                other if !other.is_null() => vec![other],
                _ => Vec::new(),
            };
            let mapped: Vec<Value> = arr
                .into_iter()
                .filter_map(|v| {
                    let name = v.get("Name")?.as_str()?.to_string();
                    let culture = v
                        .get("Culture")
                        .and_then(Value::as_str)
                        .unwrap_or("en-US");
                    let mut parts = culture.split('-');
                    let lang = parts.next().unwrap_or("en").to_string();
                    let country = parts.next().unwrap_or("").to_string();
                    let gender = match v.get("Gender") {
                        Some(Value::Number(n)) if n.as_i64() == Some(1) => "Male",
                        Some(Value::Number(n)) if n.as_i64() == Some(2) => "Female",
                        Some(Value::String(s)) if s == "Male" => "Male",
                        Some(Value::String(s)) if s == "Female" => "Female",
                        _ => "",
                    };
                    Some(json!({
                        "id": name,
                        "name": name,
                        "locale": culture.replace('-', "_"),
                        "lang": lang,
                        "country": country,
                        "gender": gender,
                    }))
                })
                .collect();
            Some(mapped)
        }
        #[cfg(target_os = "macos")]
        {
            let out = std::process::Command::new("say")
                .args(["-v", "?"])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            let re = regex::Regex::new(r"^([^\s].*?)\s{2,}([a-z]{2}_[A-Z]{2})").ok()?;
            let mapped: Vec<Value> = stdout
                .lines()
                .filter_map(|line| {
                    let cap = re.captures(line)?;
                    let name = cap.get(1)?.as_str().trim().to_string();
                    let locale = cap.get(2)?.as_str().trim().to_string();
                    let mut parts = locale.split('_');
                    let lang = parts.next().unwrap_or("en").to_string();
                    let country = parts.next().unwrap_or("").to_string();
                    Some(json!({
                        "id": name,
                        "name": name,
                        "locale": locale,
                        "lang": lang,
                        "country": country,
                        "gender": "",
                    }))
                })
                .collect();
            Some(mapped)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            None::<Vec<Value>>
        }
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default();

    if let Ok(mut guard) = cache.lock() {
        *guard = Some(voices.clone());
    }
    voices
}

async fn fetch_elevenlabs_voices_raw(
    state: &AppState,
    api_key: &str,
) -> Result<Vec<Value>, String> {
    if api_key.is_empty() {
        return Err("ElevenLabs API key required".to_string());
    }
    if let Ok(guard) = elevenlabs_voices_cache().lock() {
        if let Some((at, cached)) = guard.get(api_key) {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://api.elevenlabs.io/v1/voices";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("xi-api-key", api_key)
            .header("Content-Type", "application/json")
            .send(),
    )
    .await
    .map_err(|_| "ElevenLabs voices fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "ElevenLabs voices fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let data: Value = resp.json().await.map_err(|e| e.to_string())?;
    let voices: Vec<Value> = data
        .get("voices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut v| {
            let lang = v
                .pointer("/labels/language")
                .and_then(Value::as_str)
                .unwrap_or("en")
                .to_string();
            if let Some(obj) = v.as_object_mut() {
                obj.insert("lang".into(), json!(lang));
            }
            v
        })
        .collect();
    if let Ok(mut guard) = elevenlabs_voices_cache().lock() {
        guard.insert(api_key.to_string(), (Instant::now(), voices.clone()));
    }
    Ok(voices)
}

async fn fetch_elevenlabs_models_raw(
    state: &AppState,
    api_key: &str,
) -> Result<Vec<Value>, String> {
    if api_key.is_empty() {
        return Err("ElevenLabs API key required".to_string());
    }
    if let Ok(guard) = elevenlabs_models_cache().lock() {
        if let Some((at, cached)) = guard.get(api_key) {
            if at.elapsed() < VOICES_CACHE_TTL {
                return Ok(cached.clone());
            }
        }
    }
    let url = "https://api.elevenlabs.io/v1/models";
    let client = state.http.client_for(url, None)?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.get(url).header("xi-api-key", api_key).send(),
    )
    .await
    .map_err(|_| "ElevenLabs models fetch timed out".to_string())?
    .map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!(
            "ElevenLabs models fetch failed: {}",
            resp.status().as_u16()
        ));
    }
    let arr: Vec<Value> = resp.json().await.unwrap_or_default();
    let models: Vec<Value> = arr
        .into_iter()
        .filter(|m| {
            m.get("can_do_text_to_speech").and_then(Value::as_bool) == Some(true)
                && m.get("requires_alpha_access").and_then(Value::as_bool) != Some(true)
        })
        .filter_map(|m| {
            let id = m.get("model_id")?.as_str()?.to_string();
            let name = m
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_string();
            Some(json!({ "id": id, "name": name, "type": "tts" }))
        })
        .collect();
    if let Ok(mut guard) = elevenlabs_models_cache().lock() {
        guard.insert(api_key.to_string(), (Instant::now(), models.clone()));
    }
    Ok(models)
}

async fn first_active_api_key(state: &AppState, provider: &str) -> Option<String> {
    let conns = state
        .db
        .get_provider_connections(crate::db::ConnectionFilter {
            provider: Some(provider.to_string()),
            is_active: Some(true),
        })
        .await
        .ok()?;
    conns
        .into_iter()
        .next()
        .and_then(|c| c.api_key().map(str::to_string))
        .filter(|k| !k.is_empty())
}

fn group_voices_by_lang(voices: &[Value]) -> (Vec<Value>, Map<String, Value>) {
    let mut by_lang: Map<String, Value> = Map::new();
    for v in voices {
        let key = v
            .get("lang")
            .and_then(Value::as_str)
            .unwrap_or("en")
            .to_string();
        let lang_name = v
            .get("langName")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| lang_display_name(&key));
        let entry = by_lang.entry(key.clone()).or_insert_with(|| {
            json!({
                "code": key,
                "name": lang_name,
                "voices": [],
            })
        });
        if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
            arr.push(v.clone());
        }
    }
    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });
    (languages, by_lang)
}

async fn list_tts_voices_shared(
    state: &AppState,
    provider: &str,
    lang_filter: Option<&str>,
    api_key: Option<&str>,
) -> Result<(u16, Value), String> {
    if !matches!(
        provider,
        "edge-tts" | "local-device" | "elevenlabs" | "gemini"
    ) {
        return Ok((
            400,
            json!({ "error": format!("Provider '{provider}' does not support voice listing") }),
        ));
    }

    let mut voices: Vec<Value> = match provider {
        "local-device" => fetch_local_device_voices_raw()
            .await
            .into_iter()
            .map(|v| {
                let id = v.get("id").and_then(Value::as_str).unwrap_or("");
                let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
                let locale = v
                    .get("locale")
                    .and_then(Value::as_str)
                    .unwrap_or("en-US")
                    .replace('_', "-");
                let lang = v.get("lang").and_then(Value::as_str).unwrap_or("en");
                let country = v.get("country").and_then(Value::as_str).unwrap_or("");
                let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": id,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": country,
                    "countryName": country_display_name(country),
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
        "elevenlabs" => fetch_elevenlabs_voices_raw(state, api_key.unwrap_or(""))
            .await?
            .into_iter()
            .map(|v| {
                let id = v.get("voice_id").and_then(Value::as_str).unwrap_or("");
                let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
                let locale = v
                    .pointer("/labels/language")
                    .and_then(Value::as_str)
                    .unwrap_or("en");
                let lang = locale.split('-').next().unwrap_or("en");
                let gender = v
                    .pointer("/labels/gender")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let category = v.get("category").cloned().unwrap_or(Value::Null);
                json!({
                    "id": id,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": "",
                    "countryName": "",
                    "langName": lang_display_name(lang),
                    "gender": gender,
                    "category": category,
                })
            })
            .collect(),
        "gemini" => GEMINI_PREBUILT_VOICES
            .iter()
            .map(|&(id, lang, gender)| {
                json!({
                    "id": id,
                    "name": id,
                    "locale": lang,
                    "lang": lang,
                    "country": "",
                    "countryName": "",
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
        _ => fetch_edge_tts_voices_raw(state)
            .await?
            .into_iter()
            .map(|v| {
                let locale = v.get("Locale").and_then(Value::as_str).unwrap_or("en-US");
                let mut parts = locale.split('-');
                let lang = parts.next().unwrap_or("en");
                let country = parts.next().unwrap_or("");
                let short_name = v.get("ShortName").and_then(Value::as_str).unwrap_or("");
                let friendly = v.get("FriendlyName").and_then(Value::as_str).unwrap_or(short_name);
                let name = friendly
                    .replacen("Microsoft ", "", 1)
                    .replace(" Online (Natural) - ", " (");
                let gender = v.get("Gender").and_then(Value::as_str).unwrap_or("");
                json!({
                    "id": short_name,
                    "name": name,
                    "locale": locale,
                    "lang": lang,
                    "country": country,
                    "countryName": country_display_name(if country.is_empty() { lang } else { country }),
                    "langName": lang_display_name(lang),
                    "gender": gender,
                })
            })
            .collect(),
    };

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        voices.retain(|v| v.get("lang").and_then(Value::as_str) == Some(lf));
    }

    let (languages, by_lang) = group_voices_by_lang(&voices);
    Ok((
        200,
        json!({
            "voices": voices,
            "languages": languages,
            "byLang": by_lang,
        }),
    ))
}

async fn deepgram_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "deepgram").await else {
        return (400, json!({ "error": "No Deepgram connection found" }));
    };
    let url = "https://api.deepgram.com/v1/models";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return (502, json!({ "error": e })),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("Authorization", format!("Token {api_key}"))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (502, json!({ "error": e.to_string() })),
        Err(_) => return (502, json!({ "error": "Failed to fetch voices" })),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let detail = if text.is_empty() {
            "Failed"
        } else {
            text.as_str()
        };
        return (
            502,
            json!({ "error": format!("Deepgram API {st}: {detail}") }),
        );
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let tts_models = data
        .get("tts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut by_lang: Map<String, Value> = Map::new();
    for m in tts_models {
        let langs: Vec<String> = match m.get("languages").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => {
                let inferred = m
                    .get("canonical_name")
                    .and_then(Value::as_str)
                    .and_then(|s| s.rsplit('-').next())
                    .unwrap_or("en");
                vec![inferred.to_string()]
            }
        };
        let voice_id = m
            .get("canonical_name")
            .or_else(|| m.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let voice_name = m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(&voice_id)
            .to_string();
        let gender = m
            .pointer("/metadata/tags")
            .and_then(Value::as_array)
            .and_then(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .find(|t| *t == "masculine" || *t == "feminine")
            })
            .unwrap_or("");
        for code in langs {
            let entry = by_lang.entry(code.clone()).or_insert_with(|| {
                json!({
                    "code": code,
                    "name": lang_display_name(&code),
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(voice_id.as_str()))
                {
                    arr.push(json!({
                        "id": voice_id,
                        "name": voice_name,
                        "gender": gender,
                        "lang": code,
                    }));
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

async fn elevenlabs_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "elevenlabs").await else {
        return (400, json!({ "error": "No ElevenLabs connection found" }));
    };
    let voices = match fetch_elevenlabs_voices_raw(state, &api_key).await {
        Ok(v) => v,
        Err(e) => return (502, json!({ "error": e })),
    };

    let mut by_lang: Map<String, Value> = Map::new();
    let add_to_lang = |map: &mut Map<String, Value>, code: &str, v: &Value| {
        let entry = map.entry(code.to_string()).or_insert_with(|| {
            json!({
                "code": code,
                "name": lang_display_name(code),
                "voices": [],
            })
        });
        let vid = v.get("voice_id").and_then(Value::as_str).unwrap_or("");
        if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
            if !arr
                .iter()
                .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
            {
                let free = v.get("category").and_then(Value::as_str) == Some("premade")
                    || v.get("is_owner").and_then(Value::as_bool) == Some(true);
                arr.push(json!({
                    "id": vid,
                    "name": v.get("name").and_then(Value::as_str).unwrap_or(vid),
                    "gender": v.pointer("/labels/gender").and_then(Value::as_str).unwrap_or(""),
                    "lang": code,
                    "free_users_allowed": free,
                }));
            }
        }
    };

    for v in &voices {
        let primary = v
            .pointer("/labels/language")
            .and_then(Value::as_str)
            .unwrap_or("en");
        add_to_lang(&mut by_lang, primary, v);
        if let Some(verified) = v.get("verified_languages").and_then(Value::as_array) {
            for vl in verified {
                if let Some(code) = vl
                    .get("language")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty() && *c != primary)
                {
                    add_to_lang(&mut by_lang, code, v);
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

async fn inworld_voices_data(state: &AppState, lang_filter: Option<&str>) -> (u16, Value) {
    let Some(api_key) = first_active_api_key(state, "inworld").await else {
        return (400, json!({ "error": "No Inworld connection found" }));
    };
    let url = "https://api.inworld.ai/tts/v1/voices";
    let client = match state.http.client_for(url, None) {
        Ok(c) => c,
        Err(e) => return (502, json!({ "error": e })),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .get(url)
            .header("Authorization", format!("Basic {api_key}"))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return (502, json!({ "error": e.to_string() })),
        Err(_) => return (502, json!({ "error": "Failed to fetch voices" })),
    };
    if !resp.status().is_success() {
        let st = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let detail = if text.is_empty() {
            "Failed"
        } else {
            text.as_str()
        };
        return (
            502,
            json!({ "error": format!("Inworld API {st}: {detail}") }),
        );
    }
    let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
    let voices = data
        .get("voices")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut by_lang: Map<String, Value> = Map::new();
    for v in voices {
        let langs: Vec<String> = match v.get("languages").and_then(Value::as_array) {
            Some(arr) if !arr.is_empty() => arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect(),
            _ => vec!["en".to_string()],
        };
        let vid = v.get("voiceId").and_then(Value::as_str).unwrap_or("");
        let name = v.get("displayName").and_then(Value::as_str).unwrap_or(vid);
        let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
        for code in langs {
            let entry = by_lang.entry(code.clone()).or_insert_with(|| {
                json!({
                    "code": code,
                    "name": lang_display_name(&code),
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
                {
                    arr.push(json!({
                        "id": vid,
                        "name": name,
                        "gender": gender,
                        "lang": code,
                    }));
                }
            }
        }
    }

    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let an = a.get("name").and_then(Value::as_str).unwrap_or("");
        let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
        an.cmp(bn)
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return (200, json!({ "voices": voices }));
    }
    (200, json!({ "languages": languages, "byLang": by_lang }))
}

/// `GET /api/media-providers/tts/voices?provider=edge-tts|local-device|elevenlabs|gemini[&lang=...][&apiKey=...]`.
pub async fn handle_media_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = q.get("provider").map(String::as_str).unwrap_or("edge-tts");
    let lang = q.get("lang").map(String::as_str);
    let api_key = q.get("apiKey").map(String::as_str);
    match list_tts_voices_shared(&state, provider, lang, api_key).await {
        Ok((status, payload)) => json_response(status, &payload, &[]),
        Err(e) => json_response(502, &json!({ "error": e }), &[]),
    }
}

/// `GET /api/media-providers/tts/deepgram/voices[?lang=en]`.
pub async fn handle_deepgram_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = deepgram_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/elevenlabs/voices[?lang=en]`.
pub async fn handle_elevenlabs_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = elevenlabs_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/elevenlabs/models`.
pub async fn handle_elevenlabs_models(State(state): State<AppState>) -> Response {
    let fallback = json!({
        "models": [
            { "id": "eleven_v4", "name": "Eleven v4 (Best quality)", "type": "tts" },
            { "id": "eleven_v4_turbo", "name": "Eleven v4 Turbo (Realtime)", "type": "tts" },
            { "id": "eleven_flash_v2_5", "name": "Flash v2.5 (Fastest, cheap)", "type": "tts" },
            { "id": "eleven_flash_v2", "name": "Flash v2 (English)", "type": "tts" },
            { "id": "eleven_multilingual_v2", "name": "Multilingual v2 (Stable)", "type": "tts" },
            { "id": "eleven_v3", "name": "Eleven v3 (Previous gen)", "type": "tts" }
        ],
        "source": "static"
    });
    let Some(api_key) = first_active_api_key(&state, "elevenlabs").await else {
        return json_response(200, &fallback, &[]);
    };
    match fetch_elevenlabs_models_raw(&state, &api_key).await {
        Ok(models) if !models.is_empty() => {
            json_response(200, &json!({ "models": models, "source": "live" }), &[])
        }
        _ => json_response(200, &fallback, &[]),
    }
}

/// `GET /api/media-providers/tts/inworld/voices[?lang=en]`.
pub async fn handle_inworld_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let (status, payload) = inworld_voices_data(&state, q.get("lang").map(String::as_str)).await;
    json_response(status, &payload, &[])
}

/// `GET /api/media-providers/tts/minimax/voices[?provider=minimax|minimax-cn&voice_type=all&lang=...]`.
pub async fn handle_minimax_tts_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let provider = if q.get("provider").map(String::as_str) == Some("minimax-cn") {
        "minimax-cn"
    } else {
        "minimax"
    };
    let voice_type = q.get("voice_type").map(String::as_str).unwrap_or("all");
    let lang_filter = q.get("lang").map(String::as_str);

    let Some(api_key) = first_active_api_key(&state, provider).await else {
        return json_response(
            400,
            &json!({ "error": format!("No {provider} connection found") }),
            &[],
        );
    };

    let endpoint = if provider == "minimax-cn" {
        "https://api.minimaxi.com/v1/get_voice"
    } else {
        "https://api.minimax.io/v1/get_voice"
    };
    let client = match state.http.client_for(endpoint, None) {
        Ok(c) => c,
        Err(e) => return json_response(502, &json!({ "error": e }), &[]),
    };
    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client
            .post(endpoint)
            .header("Authorization", format!("Bearer {api_key}"))
            .header("Content-Type", "application/json")
            .json(&json!({ "voice_type": voice_type }))
            .send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
        Err(_) => {
            return json_response(
                502,
                &json!({ "error": "Failed to fetch MiniMax voices" }),
                &[],
            )
        }
    };

    let http_ok = resp.status().is_success();
    let http_status = resp.status().as_u16();
    let raw_text = resp.text().await.unwrap_or_default();
    let data: Value = serde_json::from_str(&raw_text).unwrap_or_else(|_| json!({}));

    let base_resp = data
        .get("base_resp")
        .or_else(|| data.get("baseResp"))
        .and_then(Value::as_object);
    let status_code = base_resp
        .and_then(|b| b.get("status_code").or_else(|| b.get("statusCode")))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let status_msg = base_resp
        .and_then(|b| b.get("status_msg").or_else(|| b.get("statusMsg")))
        .and_then(Value::as_str)
        .or_else(|| data.get("message").and_then(Value::as_str))
        .unwrap_or("");

    if !http_ok {
        let detail = if !status_msg.is_empty() {
            status_msg
        } else if !raw_text.is_empty() {
            raw_text.as_str()
        } else {
            "Failed"
        };
        return json_response(
            502,
            &json!({ "error": format!("MiniMax API {http_status}: {detail}") }),
            &[],
        );
    }
    if status_code != 0 {
        let msg = if status_msg.is_empty() {
            "MiniMax voice API error"
        } else {
            status_msg
        };
        return json_response(502, &json!({ "error": msg }), &[]);
    }

    let groups = [
        ("system_voice", "System"),
        ("voice_cloning", "Cloned"),
        ("voice_generation", "Generated"),
        ("music_generation", "Music"),
    ];
    let mut by_lang: Map<String, Value> = Map::new();
    for (gkey, glabel) in groups {
        let Some(items) = data.get(gkey).and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let Some(vid) = item
                .get("voice_id")
                .or_else(|| item.get("voiceId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let vname = item
                .get("voice_name")
                .or_else(|| item.get("voiceName"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(vid);
            let lang = if gkey == "system_voice" {
                let trimmed = vid.trim();
                if let Some((prefix, _)) = trimmed.split_once('_') {
                    if prefix.is_empty() {
                        "Custom"
                    } else {
                        prefix
                    }
                } else {
                    "Custom"
                }
            } else {
                "Custom"
            };
            let display = if gkey == "system_voice" {
                vname.to_string()
            } else {
                format!("{vname} · {glabel}")
            };
            let entry = by_lang.entry(lang.to_string()).or_insert_with(|| {
                json!({
                    "code": lang,
                    "name": lang,
                    "voices": [],
                })
            });
            if let Some(arr) = entry.get_mut("voices").and_then(Value::as_array_mut) {
                if !arr
                    .iter()
                    .any(|x| x.get("id").and_then(Value::as_str) == Some(vid))
                {
                    arr.push(json!({
                        "id": vid,
                        "name": display,
                        "lang": lang,
                        "category": gkey,
                    }));
                }
            }
        }
    }

    for group in by_lang.values_mut() {
        if let Some(arr) = group.get_mut("voices").and_then(Value::as_array_mut) {
            arr.sort_by(|a, b| {
                let an = a.get("name").and_then(Value::as_str).unwrap_or("");
                let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
                an.cmp(bn)
            });
        }
    }
    let mut languages: Vec<Value> = by_lang.values().cloned().collect();
    languages.sort_by(|a, b| {
        let ac = a.get("code").and_then(Value::as_str).unwrap_or("");
        let bc = b.get("code").and_then(Value::as_str).unwrap_or("");
        if ac == "Custom" && bc != "Custom" {
            std::cmp::Ordering::Greater
        } else if bc == "Custom" && ac != "Custom" {
            std::cmp::Ordering::Less
        } else {
            let an = a.get("name").and_then(Value::as_str).unwrap_or("");
            let bn = b.get("name").and_then(Value::as_str).unwrap_or("");
            an.cmp(bn)
        }
    });

    if let Some(lf) = lang_filter.filter(|s| !s.is_empty()) {
        let voices = by_lang
            .get(lf)
            .and_then(|g| g.get("voices"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        return json_response(200, &json!({ "voices": voices }), &[]);
    }
    json_response(
        200,
        &json!({ "languages": languages, "byLang": by_lang }),
        &[],
    )
}

/// `GET /v1/audio/voices?provider={p}[&lang=xx]` (reference: `src/app/api/v1/audio/voices/route.js`).
pub async fn handle_audio_voices(
    State(state): State<AppState>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let provider = q.get("provider").map(String::as_str).unwrap_or("");
    let lang = q.get("lang").map(String::as_str);

    if !matches!(
        provider,
        "elevenlabs" | "deepgram" | "inworld" | "edge-tts" | "local-device"
    ) {
        return json_response(
            400,
            &json!({
                "error": {
                    "message": "provider must be one of: elevenlabs, deepgram, inworld, edge-tts, local-device",
                    "type": "invalid_request_error"
                }
            }),
            &cors,
        );
    }

    let (status, data) = match provider {
        "edge-tts" | "local-device" => {
            match list_tts_voices_shared(&state, provider, lang, None).await {
                Ok(pair) => pair,
                Err(e) => {
                    return json_response(
                        502,
                        &json!({ "error": { "message": e, "type": "server_error" } }),
                        &cors,
                    );
                }
            }
        }
        "elevenlabs" => elevenlabs_voices_data(&state, lang).await,
        "deepgram" => deepgram_voices_data(&state, lang).await,
        "inworld" => inworld_voices_data(&state, lang).await,
        _ => (
            400,
            json!({ "error": format!("Provider '{provider}' does not support voice listing") }),
        ),
    };

    if status >= 400 || data.get("error").is_some() {
        let msg = data
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Upstream {status}"));
        return json_response(
            status,
            &json!({ "error": { "message": msg, "type": "server_error" } }),
            &cors,
        );
    }

    let raw_voices: Vec<Value> = if lang.is_some_and(|s| !s.is_empty()) {
        data.get("voices")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    } else if let Some(by_lang) = data.get("byLang").and_then(Value::as_object) {
        by_lang
            .values()
            .flat_map(|g| {
                g.get("voices")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
            })
            .collect()
    } else {
        Vec::new()
    };

    let alias = registry::entry(provider)
        .and_then(|e| e.alias.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or(provider);

    let out: Vec<Value> = raw_voices
        .into_iter()
        .map(|v| {
            let id = v.get("id").and_then(Value::as_str).unwrap_or("");
            let name = v.get("name").and_then(Value::as_str).unwrap_or(id);
            let l = v.get("lang").and_then(Value::as_str).unwrap_or("");
            let gender = v.get("gender").and_then(Value::as_str).unwrap_or("");
            json!({
                "id": id,
                "name": name,
                "lang": l,
                "gender": gender,
                "model": format!("{alias}/{id}"),
            })
        })
        .collect();

    json_response(200, &json!({ "object": "list", "data": out }), &cors)
}

// ─────────────────────────────────────────────────────────────────────────────
// Expanded Web Search (15 Dedicated Providers + Chat Fallback)
// ─────────────────────────────────────────────────────────────────────────────

const ALL_DEDICATED_SEARCH_PROVIDERS: &[&str] = &[
    "tavily",
    "brave-search",
    "exa",
    "serper",
    "perplexity",
    "jina-ai",
    "google-pse",
    "searxng",
    "youcom",
    "linkup",
    "searchapi",
    "desearch",
    "xquik",
    "tinyfish",
    "ollama-search",
    "glm",
];

/// Expanded `POST /v1/search` supporting all 15 dedicated search providers + `SEARXNG_URL` +
/// key access `enforce_provider` + Tavily Bearer header + normalized rich schema.
pub async fn handle_web_search_expanded(
    state: &AppState,
    headers: &HeaderMap,
    query: Option<&str>,
    body_bytes: Bytes,
) -> Response {
    let started = Instant::now();
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(key) = extract_client_api_key(headers, query) else {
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
        .clamp(1, 50);

    let requested_provider = body
        .get("provider")
        .or_else(|| body.get("model"))
        .and_then(Value::as_str)
        .map(|s| s.split('/').next().unwrap_or(s))
        .map(registry::resolve_provider_alias);

    let candidates: Vec<String> = match requested_provider {
        Some(p) => vec![p],
        None => ALL_DEDICATED_SEARCH_PROVIDERS
            .iter()
            .map(|s| s.to_string())
            .collect(),
    };

    let mut chosen: Option<(String, Credentials)> = None;
    for cand in &candidates {
        if cand == "searxng" {
            if let Ok(CredentialLookup::Found(creds)) = state
                .credentials
                .get_provider_credentials(&state.db, cand, &HashSet::new(), None)
                .await
            {
                chosen = Some((cand.clone(), *creds));
                break;
            }
            if state.config.searxng_url.is_some() {
                chosen = Some(("searxng".to_string(), Credentials::default()));
                break;
            }
            continue;
        }
        if let Ok(CredentialLookup::Found(creds)) = state
            .credentials
            .get_provider_credentials(&state.db, cand, &HashSet::new(), None)
            .await
        {
            chosen = Some((cand.clone(), *creds));
            break;
        }
    }

    let Some((provider, creds)) = chosen else {
        return error_response(404, "No active search provider credentials configured", &[]);
    };

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, headers, query).await {
        if let Ok(Some(denied)) = ctx.enforce_provider(&state.db, &provider).await {
            return denied;
        }
    }

    let token = creds.token().unwrap_or("").to_string();
    let encoded_q: String = url::form_urlencoded::byte_serialize(query_str.as_bytes()).collect();
    let (url, method, extra_headers, req_body): (String, &str, Vec<(String, String)>, Option<Value>) =
        match provider.as_str() {
            "tavily" => (
                "https://api.tavily.com/search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "query": query_str, "max_results": max_results })),
            ),
            "exa" => (
                "https://api.exa.ai/search".into(),
                "POST",
                vec![("x-api-key".into(), token.clone())],
                Some(json!({ "query": query_str, "numResults": max_results })),
            ),
            "serper" => (
                "https://google.serper.dev/search".into(),
                "POST",
                vec![("X-API-KEY".into(), token.clone())],
                Some(json!({ "q": query_str, "num": max_results })),
            ),
            "brave-search" => (
                format!("https://api.search.brave.com/res/v1/web/search?q={encoded_q}&count={max_results}"),
                "GET",
                vec![("X-Subscription-Token".into(), token.clone())],
                None,
            ),
            "jina-ai" => (
                format!("https://s.jina.ai/{encoded_q}"),
                "GET",
                vec![
                    ("Authorization".into(), format!("Bearer {token}")),
                    ("Accept".into(), "application/json".into()),
                ],
                None,
            ),
            "google-pse" => {
                let cx = creds.psd_str("cx").or_else(|| creds.psd_str("searchEngineId")).unwrap_or("");
                (
                    format!("https://www.googleapis.com/customsearch/v1?key={token}&cx={cx}&q={encoded_q}&num={}", max_results.min(10)),
                    "GET",
                    Vec::new(),
                    None,
                )
            }
            "searxng" => {
                let base = creds
                    .psd_str("baseUrl")
                    .or(state.config.searxng_url.as_deref())
                    .unwrap_or("http://localhost:8080")
                    .trim_end_matches('/');
                (
                    format!("{base}/search?q={encoded_q}&format=json"),
                    "GET",
                    Vec::new(),
                    None,
                )
            }
            "youcom" => (
                format!("https://api.ydc-index.io/search?query={encoded_q}&num_web_results={max_results}"),
                "GET",
                vec![("X-API-Key".into(), token.clone())],
                None,
            ),
            "linkup" => (
                "https://api.linkup.so/v1/search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "q": query_str, "depth": "standard", "outputType": "searchResults" })),
            ),
            "searchapi" => (
                format!("https://www.searchapi.io/api/v1/search?engine=google&q={encoded_q}&api_key={token}"),
                "GET",
                Vec::new(),
                None,
            ),
            "desearch" => (
                "https://api.desearch.ai/web".into(),
                "POST",
                vec![("Authorization".into(), token.clone())],
                Some(json!({ "query": query_str, "num": max_results })),
            ),
            "xquik" => (
                "https://api.xquik.com/v1/search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "query": query_str, "max_results": max_results })),
            ),
            "tinyfish" => (
                "https://api.tinyfish.ai/v1/search".into(),
                "POST",
                vec![("X-API-Key".into(), token.clone())],
                Some(json!({ "query": query_str, "count": max_results })),
            ),
            "ollama-search" => (
                "https://ollama.com/api/web_search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "query": query_str, "max_results": max_results })),
            ),
            "glm" => (
                "https://open.bigmodel.cn/api/paas/v4/web_search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "search_query": query_str, "search_engine": "search_std" })),
            ),
            _ => (
                "https://api.perplexity.ai/search".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {token}"))],
                Some(json!({ "query": query_str, "max_results": max_results })),
            ),
        };

    let client = match state.http.client_for(&url, Some(&creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };
    let mut req = if method == "GET" {
        client.get(&url)
    } else {
        client.post(&url).header("Content-Type", "application/json")
    };
    for (k, v) in &extra_headers {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(b) = req_body {
        req = req.body(serde_json::to_vec(&b).unwrap_or_default());
    }

    match tokio::time::timeout(Duration::from_secs(20), req.send()).await {
        Ok(Ok(upstream)) => {
            let status = upstream.status().as_u16();
            let raw: Value = upstream.json().await.unwrap_or_else(|_| json!({}));
            if !(200..300).contains(&status) {
                return error_response(status, &raw.to_string(), &[]);
            }
            let items_arr = raw
                .get("results")
                .or_else(|| raw.get("organic"))
                .or_else(|| raw.get("organic_results"))
                .or_else(|| raw.get("items"))
                .or_else(|| raw.get("hits"))
                .or_else(|| raw.get("data"))
                .or_else(|| raw.get("search_result"))
                .or_else(|| raw.get("web").and_then(|w| w.get("results")))
                .and_then(Value::as_array);
            let results: Vec<Value> = items_arr
                .map(|arr| {
                    arr.iter()
                        .take(max_results as usize)
                        .map(|r| {
                            json!({
                                "title": r.get("title").and_then(Value::as_str).unwrap_or(""),
                                "url": r.get("url").or_else(|| r.get("link")).and_then(Value::as_str).unwrap_or(""),
                                "snippet": r.get("content")
                                    .or_else(|| r.get("snippet"))
                                    .or_else(|| r.get("description"))
                                    .or_else(|| r.get("text"))
                                    .and_then(Value::as_str)
                                    .unwrap_or(""),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let elapsed = started.elapsed().as_millis() as u64;
            json_response(
                200,
                &json!({
                    "provider": provider,
                    "query": query_str,
                    "results": results,
                    "answer": raw.get("answer").cloned().unwrap_or(Value::Null),
                    "usage": { "queries_used": 1, "search_cost_usd": Value::Null },
                    "metrics": {
                        "response_time_ms": elapsed,
                        "upstream_latency_ms": elapsed,
                        "total_results_available": results.len()
                    },
                    "errors": []
                }),
                &[("access-control-allow-origin".to_string(), "*".to_string())],
            )
        }
        Ok(Err(e)) => error_response(502, &format!("Search request failed: {e}"), &[]),
        Err(_) => error_response(504, "Search request timed out", &[]),
    }
}

/// Dispatch `POST /v1/web/fetch` to configured fetch provider (`firecrawl`, `jina-reader`,
/// `tavily`, `exa`, `ollama`, `tinyfish`), returning `None` when caller should fall back to
/// direct SSRF-safe HTTP fetch.
pub async fn try_provider_web_fetch(
    state: &AppState,
    url_to_fetch: &str,
    provider_name: &str,
    format: &str,
    max_chars: usize,
) -> Option<Response> {
    let started = Instant::now();
    let prov = registry::resolve_provider_alias(provider_name);
    let creds = match state
        .credentials
        .get_provider_credentials(&state.db, &prov, &HashSet::new(), None)
        .await
    {
        Ok(CredentialLookup::Found(c)) => *c,
        _ => return None,
    };
    let tok = creds.token().unwrap_or("").to_string();

    let (ep, method, hdrs, body): (String, &str, Vec<(String, String)>, Option<Value>) =
        match prov.as_str() {
            "firecrawl" => (
                "https://api.firecrawl.dev/v1/scrape".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {tok}"))],
                Some(json!({ "url": url_to_fetch, "formats": [format] })),
            ),
            "jina-reader" | "jina-ai" => {
                let mut h = vec![("Accept".into(), "text/plain".into())];
                if !tok.is_empty() {
                    h.push(("Authorization".into(), format!("Bearer {tok}")));
                }
                (format!("https://r.jina.ai/{url_to_fetch}"), "GET", h, None)
            }
            "tavily" => (
                "https://api.tavily.com/extract".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {tok}"))],
                Some(json!({ "urls": [url_to_fetch] })),
            ),
            "exa" => (
                "https://api.exa.ai/contents".into(),
                "POST",
                vec![("x-api-key".into(), tok)],
                Some(json!({ "ids": [url_to_fetch], "text": true })),
            ),
            "tinyfish" => (
                "https://api.tinyfish.ai/v1/fetch".into(),
                "POST",
                vec![("X-API-Key".into(), tok)],
                Some(json!({ "urls": [url_to_fetch], "format": format })),
            ),
            "ollama" | "ollama-search" => (
                "https://ollama.com/api/web_fetch".into(),
                "POST",
                vec![("Authorization".into(), format!("Bearer {tok}"))],
                Some(json!({ "url": url_to_fetch })),
            ),
            _ => return None,
        };

    let client = state.http.client_for(&ep, Some(&creds)).ok()?;
    let mut req = if method == "GET" {
        client.get(&ep)
    } else {
        client.post(&ep).header("Content-Type", "application/json")
    };
    for (k, v) in &hdrs {
        req = req.header(k.as_str(), v.as_str());
    }
    if let Some(b) = body {
        req = req.body(serde_json::to_vec(&b).unwrap_or_default());
    }
    let resp = tokio::time::timeout(Duration::from_secs(20), req.send())
        .await
        .ok()?
        .ok()?;
    let status = resp.status().as_u16();
    let text_raw = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Some(error_response(status, &text_raw, &[]));
    }

    let (title, extracted) = if let Ok(v) = serde_json::from_str::<Value>(&text_raw) {
        let title = v
            .pointer("/data/metadata/title")
            .or_else(|| v.pointer("/results/0/title"))
            .or_else(|| v.get("title"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let content = v
            .pointer("/data/markdown")
            .or_else(|| v.pointer("/data/html"))
            .or_else(|| v.pointer("/results/0/raw_content"))
            .or_else(|| v.pointer("/results/0/text"))
            .or_else(|| v.get("content"))
            .and_then(Value::as_str)
            .unwrap_or(&text_raw)
            .to_string();
        (title, content)
    } else {
        (None, text_raw)
    };
    let truncated: String = extracted.chars().take(max_chars).collect();
    let elapsed = started.elapsed().as_millis() as u64;
    Some(json_response(
        200,
        &json!({
            "provider": prov,
            "url": url_to_fetch,
            "title": title,
            "content": { "format": format, "text": truncated, "length": truncated.len() },
            "metadata": { "author": Value::Null, "published_at": Value::Null, "language": Value::Null },
            "usage": { "fetch_cost_usd": Value::Null },
            "metrics": { "response_time_ms": elapsed, "upstream_latency_ms": elapsed }
        }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    ))
}

/// Multi-provider `POST /v1/audio/transcriptions` dispatcher for non-OpenAI STT providers
/// (Deepgram raw binary, AssemblyAI upload+poll, ElevenLabs, Gemini inline_data, HuggingFace ASR).
pub async fn try_specialized_stt(
    state: &AppState,
    provider: &str,
    model: &str,
    audio_bytes: &[u8],
    audio_mime: &str,
    creds: &Credentials,
) -> Option<Response> {
    let tok = creds.token().unwrap_or("");
    match provider {
        "deepgram" => {
            let url = format!(
                "https://api.deepgram.com/v1/listen?model={model}&smart_format=true&punctuate=true"
            );
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let resp = tokio::time::timeout(
                Duration::from_secs(60),
                client
                    .post(&url)
                    .header("Authorization", format!("Token {tok}"))
                    .header("Content-Type", audio_mime)
                    .body(audio_bytes.to_vec())
                    .send(),
            )
            .await
            .ok()?
            .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let text = data
                .pointer("/results/channels/0/alternatives/0/transcript")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(json_response(200, &json!({ "text": text }), &[]))
        }
        "assemblyai" => {
            let client = state
                .http
                .client_for("https://api.assemblyai.com/v2/upload", Some(creds))
                .ok()?;
            let up = client
                .post("https://api.assemblyai.com/v2/upload")
                .header("Authorization", tok)
                .header("Content-Type", "application/octet-stream")
                .body(audio_bytes.to_vec())
                .send()
                .await
                .ok()?;
            if !up.status().is_success() {
                return Some(error_response(
                    up.status().as_u16(),
                    &up.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let upload_url = up
                .json::<Value>()
                .await
                .ok()?
                .get("upload_url")?
                .as_str()?
                .to_string();
            let sub = client
                .post("https://api.assemblyai.com/v2/transcript")
                .header("Authorization", tok)
                .json(&json!({ "audio_url": upload_url, "language_detection": true }))
                .send()
                .await
                .ok()?;
            if !sub.status().is_success() {
                return Some(error_response(
                    sub.status().as_u16(),
                    &sub.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let tid = sub
                .json::<Value>()
                .await
                .ok()?
                .get("id")?
                .as_str()?
                .to_string();
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(120) {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if let Ok(poll) = client
                    .get(format!("https://api.assemblyai.com/v2/transcript/{tid}"))
                    .header("Authorization", tok)
                    .send()
                    .await
                {
                    if let Ok(r) = poll.json::<Value>().await {
                        match r.get("status").and_then(Value::as_str) {
                            Some("completed") => {
                                return Some(json_response(
                                    200,
                                    &json!({ "text": r.get("text").and_then(Value::as_str).unwrap_or("") }),
                                    &[],
                                ));
                            }
                            Some("error") => {
                                return Some(error_response(
                                    500,
                                    r.get("error")
                                        .and_then(Value::as_str)
                                        .unwrap_or("AssemblyAI error"),
                                    &[],
                                ));
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some(error_response(504, "AssemblyAI timeout after 120s", &[]))
        }
        "gemini" | "google_ai_studio" => {
            let url = format!(
                "https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={tok}"
            );
            let b64 = base64::engine::general_purpose::STANDARD.encode(audio_bytes);
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let resp = client
                .post(&url)
                .json(&json!({
                    "contents": [{
                        "parts": [
                            { "inlineData": { "mimeType": audio_mime, "data": b64 } },
                            { "text": "Generate a transcript of the speech. Return only the transcribed text, no commentary." }
                        ]
                    }]
                }))
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            let text = data
                .pointer("/candidates/0/content/parts/0/text")
                .and_then(Value::as_str)
                .unwrap_or("");
            Some(json_response(200, &json!({ "text": text.trim() }), &[]))
        }
        "huggingface" => {
            let url = format!("https://router.huggingface.co/hf-inference/models/{model}");
            let client = state.http.client_for(&url, Some(creds)).ok()?;
            let resp = client
                .post(&url)
                .header("Authorization", format!("Bearer {tok}"))
                .header("Content-Type", audio_mime)
                .body(audio_bytes.to_vec())
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return Some(error_response(
                    resp.status().as_u16(),
                    &resp.text().await.unwrap_or_default(),
                    &[],
                ));
            }
            let data: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            Some(json_response(
                200,
                &json!({ "text": data.get("text").and_then(Value::as_str).unwrap_or("") }),
                &[],
            ))
        }
        _ => None,
    }
}

/// Extract raw file bytes and Content-Type from a multipart/form-data body for field `"file"`.
pub fn extract_multipart_file_bytes(body: &[u8], boundary: &str) -> Option<(Vec<u8>, String)> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..]
        .windows(delim_bytes.len())
        .position(|w| w == delim_bytes)
    {
        let start = pos + rel + delim_bytes.len();
        if start >= body.len() || body[start..].starts_with(b"--") {
            break;
        }
        let next_rel = body[start..]
            .windows(delim_bytes.len())
            .position(|w| w == delim_bytes)?;
        let part = &body[start..start + next_rel];
        if let Some(hdr_end) = part.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_str = String::from_utf8_lossy(&part[..hdr_end]);
            if hdr_str.contains("name=\"file\"") {
                let mime = hdr_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("content-type:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_string())
                    .unwrap_or_else(|| "audio/wav".to_string());
                let mut payload = &part[hdr_end + 4..];
                if payload.ends_with(b"\r\n") {
                    payload = &payload[..payload.len() - 2];
                }
                return Some((payload.to_vec(), mime));
            }
        }
        pos = start + next_rel;
    }
    None
}

/// Check if an embedding request targets NVIDIA and inject default `input_type: "query"`.
pub fn apply_nvidia_embedding_defaults(provider: &str, payload: &mut Map<String, Value>) {
    if provider == "nvidia" && !payload.contains_key("input_type") {
        payload.insert("input_type".into(), json!("query"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_to_wav_writes_valid_44_byte_riff_header() {
        let pcm = vec![0u8; 480];
        let wav = pcm_to_wav(&pcm, 24_000, 1, 16);
        assert_eq!(wav.len(), 44 + 480);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]),
            480
        );
    }
}

//! Media & auxiliary LLM endpoints:
//! `POST /v1/images/generations`, `POST /v1/audio/speech`, `POST /v1/audio/transcriptions`,
//! `POST /v1/responses/compact`, `GET /api/tags` (Ollama model list).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, unavailable_response};
use crate::executor::{
    check_and_refresh_token, persist_refreshed_credentials_to_db, refresh_with_retry,
    DefaultExecutor,
};
use crate::handlers::media_adapters::{
    apply_refreshed_media_creds, build_simple_multipart_form, codex_cli_version,
    dispatch_web_fetch_providers, pcm_to_wav, provider_media_config, record_media_usage,
    resolve_codex_account_id, WsMessage, WsTlsClient,
};
use crate::registry;
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const MAX_STT_AUDIO_BYTES: usize = 25 * 1024 * 1024;
const MAX_STT_AUDIO_SECONDS: u64 = 120;
const CODEX_STT_SAMPLE_RATE: u32 = 24_000;
const GEMINI_LIVE_SAMPLE_RATE: u32 = 16_000;
const GEMINI_LIVE_CHUNK_BYTES: usize = 16_384;
const GEMINI_LIVE_MAX_TIMEOUT_MS: u64 = 300_000;

static ACTIVE_CODEX_STT: AtomicUsize = AtomicUsize::new(0);

struct CodexSttSlotGuard;

impl CodexSttSlotGuard {
    fn try_acquire() -> Option<Self> {
        let prev = ACTIVE_CODEX_STT.fetch_add(1, Ordering::AcqRel);
        if prev >= 2 {
            ACTIVE_CODEX_STT.fetch_sub(1, Ordering::AcqRel);
            None
        } else {
            Some(Self)
        }
    }
}

impl Drop for CodexSttSlotGuard {
    fn drop(&mut self) {
        ACTIVE_CODEX_STT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Resolve upstream base URL for OpenAI-compatible media subpaths (`/audio/transcriptions`).
fn media_upstream_url(provider: &str, subpath: &str, creds: &Credentials) -> Option<String> {
    if let Some(custom) = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let trimmed = custom.trim_end_matches('/');
        if trimmed.ends_with(subpath) {
            return Some(trimmed.to_string());
        }
        return Some(format!("{trimmed}{subpath}"));
    }
    if let Some(u) = provider_media_config(provider, "sttConfig")
        .as_ref()
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
    {
        return Some(u.trim_end_matches('/').to_string());
    }
    if registry::is_openai_compatible(provider) {
        return Some(format!("https://api.openai.com/v1{subpath}"));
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

fn resolve_audio_mime(filename: &str, declared_mime: Option<&str>) -> String {
    if let Some(m) = declared_mime {
        let lower = m.trim().to_ascii_lowercase();
        if lower.starts_with("audio/") {
            return lower;
        }
    }
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "mp3" => "audio/mpeg",
        "mp4" | "m4a" => "audio/mp4",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "webm" => "audio/webm",
        "aac" => "audio/aac",
        "opus" => "audio/opus",
        _ => "application/octet-stream",
    }
    .to_string()
}

fn is_valid_riff_wav(bytes: &[u8]) -> bool {
    bytes.len() >= 44 && bytes.get(0..4) == Some(b"RIFF") && bytes.get(8..12) == Some(b"WAVE")
}

/// Extract raw PCM16 mono bytes directly from a RIFF WAV if it already matches `target_rate`.
fn try_extract_matching_wav_pcm(bytes: &[u8], target_rate: u32) -> Option<Vec<u8>> {
    if !is_valid_riff_wav(bytes) {
        return None;
    }
    let audio_fmt = u16::from_le_bytes([*bytes.get(20)?, *bytes.get(21)?]);
    let channels = u16::from_le_bytes([*bytes.get(22)?, *bytes.get(23)?]);
    let sample_rate = u32::from_le_bytes([
        *bytes.get(24)?,
        *bytes.get(25)?,
        *bytes.get(26)?,
        *bytes.get(27)?,
    ]);
    let bits = u16::from_le_bytes([*bytes.get(34)?, *bytes.get(35)?]);
    if audio_fmt != 1 || channels != 1 || sample_rate != target_rate || bits != 16 {
        return None;
    }
    // Locate "data" subchunk
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = bytes.get(pos..pos + 4)?;
        let sz = u32::from_le_bytes([
            *bytes.get(pos + 4)?,
            *bytes.get(pos + 5)?,
            *bytes.get(pos + 6)?,
            *bytes.get(pos + 7)?,
        ]) as usize;
        let data_start = pos + 8;
        if id == b"data" {
            let end = data_start.saturating_add(sz).min(bytes.len());
            return bytes.get(data_start..end).map(|s| s.to_vec());
        }
        pos = data_start.saturating_add(sz);
        if sz % 2 == 1 {
            pos = pos.saturating_add(1);
        }
    }
    None
}

async fn decode_pcm_via_ffmpeg(
    audio_bytes: Vec<u8>,
    sample_rate: u32,
) -> Result<Vec<u8>, (u16, String)> {
    if audio_bytes.len() > MAX_STT_AUDIO_BYTES {
        return Err((413, "Audio exceeds 25 MiB".to_string()));
    }
    let max_pcm_bytes = (MAX_STT_AUDIO_SECONDS as usize)
        .saturating_mul(sample_rate as usize)
        .saturating_mul(2);

    tokio::task::spawn_blocking(move || {
        let dir = std::env::temp_dir().join(format!("9r-stt-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)
            .map_err(|e| (500u16, format!("Failed to create STT temp dir: {e}")))?;
        let input_path = dir.join("input");
        let write_res = std::fs::write(&input_path, &audio_bytes);
        if let Err(e) = write_res {
            let _ = std::fs::remove_dir_all(&dir);
            return Err((500u16, format!("Failed to stage audio: {e}")));
        }
        let max_dur = format!("{}.01", MAX_STT_AUDIO_SECONDS);
        let rate_str = sample_rate.to_string();
        let mut cmd = std::process::Command::new("ffmpeg");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        let output = cmd
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-threads",
                "1",
                "-protocol_whitelist",
                "file,pipe",
                "-format_whitelist",
                "wav,mp3,mov,matroska,webm,ogg,flac,aac",
                "-i",
            ])
            .arg(&input_path)
            .args([
                "-map",
                "0:a:0",
                "-vn",
                "-t",
                &max_dur,
                "-threads",
                "1",
                "-ac",
                "1",
                "-ar",
                &rate_str,
                "-c:a",
                "pcm_s16le",
                "-f",
                "s16le",
                "pipe:1",
            ])
            .output();
        let _ = std::fs::remove_dir_all(&dir);

        match output {
            Ok(out) => {
                if out.stdout.len() > max_pcm_bytes {
                    return Err((
                        400,
                        format!("Audio duration exceeds {MAX_STT_AUDIO_SECONDS} seconds"),
                    ));
                }
                if !out.status.success() || out.stdout.is_empty() {
                    return Err((400, "Invalid or unsupported audio".to_string()));
                }
                Ok(out.stdout)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Fallback when ffmpeg is unavailable: accept already-matching 16-bit mono PCM WAV directly
                if let Some(pcm) = try_extract_matching_wav_pcm(&audio_bytes, sample_rate) {
                    if pcm.len() <= max_pcm_bytes {
                        return Ok(pcm);
                    }
                    return Err((
                        400,
                        format!("Audio duration exceeds {MAX_STT_AUDIO_SECONDS} seconds"),
                    ));
                }
                Err((503, "ffmpeg is required for transcription".to_string()))
            }
            Err(e) => Err((504, format!("Audio conversion failed: {e}"))),
        }
    })
    .await
    .map_err(|e| (500u16, format!("STT conversion task error: {e}")))?
}

async fn resolve_stt_transport(state: &AppState, provider: &str, model: &str) -> Option<String> {
    if let Ok(customs) = state.db.get_custom_models().await {
        for c in customs {
            if c.get("type").and_then(Value::as_str) == Some("stt")
                && c.get("providerAlias").and_then(Value::as_str) == Some(provider)
                && c.get("id").and_then(Value::as_str) == Some(model)
            {
                if let Some(t) = c
                    .get("transport")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(t.to_string());
                }
            }
        }
    }
    let alias = registry::provider_alias(provider);
    registry::models::find_model(&alias, model)
        .or_else(|| registry::models::find_model(provider, model))
        .and_then(|m| {
            m.extra
                .get("transport")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        })
        .or_else(|| {
            if matches!(provider, "gemini" | "google_ai_studio")
                && (model.contains("native-audio")
                    || model.starts_with("gemini-3.5-transcribe-live"))
            {
                Some("gemini-live".to_string())
            } else {
                None
            }
        })
}

fn is_printable_ascii(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

async fn handle_codex_stt(
    state: &AppState,
    file_part: &ParsedMultipartPart,
    multi_fields: &HashMap<String, Vec<String>>,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    let access_token = creds.access_token_str().unwrap_or("");
    let account_id = resolve_codex_account_id(creds);
    if !is_printable_ascii(access_token)
        || account_id.is_empty()
        || account_id.len() > 256
        || !is_printable_ascii(&account_id)
    {
        return Err((401, "A valid Codex OAuth account is required".to_string()));
    }

    for (k, vals) in multi_fields {
        if !matches!(
            k.as_str(),
            "model" | "file" | "response_format" | "language" | "prompt" | "temperature"
        ) || vals.len() != 1
        {
            return Err((400, "Unsupported or duplicate form field".to_string()));
        }
    }
    let format = multi_fields
        .get("response_format")
        .and_then(|v| v.first())
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("json");
    if !matches!(format, "json" | "text") {
        return Err((
            400,
            "Only json and text response formats are supported".to_string(),
        ));
    }
    for unsupported in ["language", "prompt", "temperature"] {
        if multi_fields
            .get(unsupported)
            .and_then(|v| v.first())
            .is_some_and(|s| !s.is_empty())
        {
            return Err((
                400,
                format!("{unsupported} is not supported by Codex transcription"),
            ));
        }
    }
    if file_part.data.is_empty() {
        return Err((400, "A non-empty audio file is required".to_string()));
    }
    if file_part.data.len() > MAX_STT_AUDIO_BYTES {
        return Err((413, "Audio exceeds 25 MiB".to_string()));
    }

    let _slot = CodexSttSlotGuard::try_acquire()
        .ok_or_else(|| (503u16, "Transcription capacity reached".to_string()))?;

    let wav_bytes = match decode_pcm_via_ffmpeg(file_part.data.clone(), CODEX_STT_SAMPLE_RATE).await
    {
        Ok(pcm) => pcm_to_wav(&pcm, CODEX_STT_SAMPLE_RATE, 1, 16),
        Err((503, _)) if is_valid_riff_wav(&file_part.data) => file_part.data.clone(),
        Err(e) => return Err(e),
    };

    let (mp_ct, mp_body) = build_simple_multipart_form(
        &[],
        &[("file", "audio.wav", "audio/wav", wav_bytes.as_slice())],
    );
    let url = provider_media_config("codex", "sttConfig")
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "https://chatgpt.com/backend-api/transcribe".to_string());
    let ua = registry::transport("codex")
        .and_then(|t| t.headers.get("User-Agent").cloned())
        .unwrap_or_else(|| format!("codex_cli_rs/{}", codex_cli_version()));

    let client = state
        .http
        .no_redirect_client_for(&url, Some(creds))
        .map_err(|e| (503u16, e))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(&url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("ChatGPT-Account-Id", &account_id)
            .header("User-Agent", &ua)
            .header("Content-Type", mp_ct)
            .body(mp_body)
            .send(),
    )
    .await
    .map_err(|_| (504u16, "Codex transcription timed out".to_string()))?
    .map_err(|e| (502u16, format!("Codex transcription failed: {e}")))?;

    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let code = if (400..=599).contains(&status) {
            status
        } else {
            502
        };
        return Err((code, "Codex transcription failed".to_string()));
    }
    if bytes.len() > 1024 * 1024 {
        return Err((502, "Invalid transcription response".to_string()));
    }
    let data: Value = serde_json::from_slice(&bytes)
        .map_err(|_| (502u16, "Invalid transcription response".to_string()))?;
    let Some(text) = data.get("text").and_then(Value::as_str) else {
        return Err((502, "Invalid transcription response".to_string()));
    };
    if text.len() > 250_000 {
        return Err((502, "Invalid transcription response".to_string()));
    }

    if format == "text" {
        let mut r = Response::new(Body::from(text.to_string()));
        *r.status_mut() = StatusCode::OK;
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        r.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return Ok(r);
    }
    Ok(crate::error::json_response(
        200,
        &json!({ "text": text }),
        &[
            ("access-control-allow-origin".to_string(), "*".to_string()),
            ("cache-control".to_string(), "no-store".to_string()),
        ],
    ))
}

async fn handle_gemini_live_stt(
    model: &str,
    file_part: &ParsedMultipartPart,
    fields: &HashMap<String, String>,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    let token = creds
        .token()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (401u16, "No credentials for Gemini Live STT".to_string()))?;
    if file_part.data.is_empty() {
        return Err((400, "Empty audio file".to_string()));
    }

    let filename = file_part.filename.as_deref().unwrap_or("audio.wav");
    let mime = resolve_audio_mime(filename, file_part.content_type.as_deref());
    let pcm_mime = format!("audio/pcm;rate={GEMINI_LIVE_SAMPLE_RATE}");
    let normalized_mime = mime.replace(' ', "").to_ascii_lowercase();
    let max_pcm_bytes = (MAX_STT_AUDIO_SECONDS as usize) * (GEMINI_LIVE_SAMPLE_RATE as usize) * 2;

    let pcm_bytes = if normalized_mime == pcm_mime {
        if file_part.data.len() % 2 != 0 || file_part.data.len() > max_pcm_bytes {
            return Err((400, "Invalid PCM audio length".to_string()));
        }
        file_part.data.clone()
    } else {
        decode_pcm_via_ffmpeg(file_part.data.clone(), GEMINI_LIVE_SAMPLE_RATE).await?
    };

    let get_field = |k: &str| -> &str { fields.get(k).map(|s| s.trim()).unwrap_or("") };
    let instruction = {
        let p = get_field("prompt");
        if p.is_empty() {
            "Transcribe the spoken audio verbatim."
        } else {
            p
        }
    };
    let language = get_field("language");
    let override_sys = get_field("system_instruction");
    let system_text = if !override_sys.is_empty() {
        override_sys.to_string()
    } else if !language.is_empty() {
        format!("{instruction} Language: {language}.")
    } else {
        instruction.to_string()
    };
    let setup_timeout_ms = get_field("setup_timeout_ms")
        .parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
        .map(|v| v.min(GEMINI_LIVE_MAX_TIMEOUT_MS))
        .unwrap_or(10_000);
    let turn_timeout_ms = get_field("turn_timeout_ms")
        .parse::<u64>()
        .ok()
        .filter(|&v| v > 0)
        .map(|v| v.min(GEMINI_LIVE_MAX_TIMEOUT_MS))
        .unwrap_or(60_000);

    let base_http = provider_media_config("gemini", "sttConfig")
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta/models".to_string());
    let host = url::Url::parse(&base_http)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| "generativelanguage.googleapis.com".to_string());
    let encoded_key: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
    let ws_url = format!(
        "wss://{host}/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent?key={encoded_key}"
    );

    let mut ws = WsTlsClient::connect(&ws_url, &[], Duration::from_millis(setup_timeout_ms))
        .await
        .map_err(|e| {
            (
                502u16,
                format!("Gemini Live websocket connection failed: {e}"),
            )
        })?;

    let transcription_only = model.starts_with("gemini-3.5-transcribe-live");
    let mut setup = json!({
        "model": format!("models/{model}"),
        "generationConfig": { "responseModalities": [if transcription_only { "TEXT" } else { "AUDIO" }] },
        "inputAudioTranscription": {},
    });
    if !transcription_only {
        if let Some(o) = setup.as_object_mut() {
            o.insert(
                "systemInstruction".into(),
                json!({ "parts": [{ "text": system_text }] }),
            );
        }
    }
    ws.send_text(&json!({ "setup": setup }).to_string())
        .await
        .map_err(|e| (502u16, format!("Gemini Live setup could not be sent: {e}")))?;

    // Wait for setupComplete
    let setup_deadline = Instant::now() + Duration::from_millis(setup_timeout_ms);
    loop {
        let rem = setup_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err((
                504,
                "Gemini Live timed out waiting for setupComplete".to_string(),
            ));
        }
        let msg = tokio::time::timeout(rem, ws.recv_message())
            .await
            .map_err(|_| {
                (
                    504u16,
                    "Gemini Live timed out waiting for setupComplete".to_string(),
                )
            })?
            .map_err(|e| (502u16, e))?;
        match msg {
            WsMessage::Text(txt) => {
                if let Ok(frame) = serde_json::from_str::<Value>(&txt) {
                    if let Some(err) = frame.get("error") {
                        let emsg = err
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown");
                        return Err((502, format!("Gemini Live error: {emsg}")));
                    }
                    if frame.get("setupComplete").is_some() {
                        break;
                    }
                }
            }
            WsMessage::Binary(bin) => {
                if let Ok(frame) = serde_json::from_slice::<Value>(&bin) {
                    if frame.get("setupComplete").is_some() {
                        break;
                    }
                }
            }
            WsMessage::Close(code, _) => {
                return Err((
                    502,
                    format!("Gemini Live socket closed during setup (code {:?})", code),
                ));
            }
        }
    }

    // Stream 16 KiB PCM chunks + audioStreamEnd
    for chunk in pcm_bytes.chunks(GEMINI_LIVE_CHUNK_BYTES) {
        let b64 = base64::engine::general_purpose::STANDARD.encode(chunk);
        let frame = json!({
            "realtimeInput": {
                "audio": { "mimeType": pcm_mime, "data": b64 }
            }
        });
        ws.send_text(&frame.to_string()).await.map_err(|_| {
            (
                502u16,
                "Gemini Live socket closed while streaming audio".to_string(),
            )
        })?;
    }
    ws.send_text(&json!({ "realtimeInput": { "audioStreamEnd": true } }).to_string())
        .await
        .map_err(|_| {
            (
                502u16,
                "Gemini Live socket closed before audio ended".to_string(),
            )
        })?;

    let mut transcript = String::new();
    let mut chunks: Vec<String> = Vec::new();
    let turn_deadline = Instant::now() + Duration::from_millis(turn_timeout_ms);
    loop {
        let rem = turn_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err((504, "Gemini Live transcription timed out".to_string()));
        }
        let msg = tokio::time::timeout(rem, ws.recv_message())
            .await
            .map_err(|_| (504u16, "Gemini Live transcription timed out".to_string()))?
            .map_err(|e| (502u16, e))?;
        let frame_opt = match msg {
            WsMessage::Text(txt) => serde_json::from_str::<Value>(&txt).ok(),
            WsMessage::Binary(bin) => serde_json::from_slice::<Value>(&bin).ok(),
            WsMessage::Close(code, _) => {
                if code == Some(1000) && !transcript.trim().is_empty() {
                    break;
                }
                return Err((
                    502,
                    format!(
                        "Gemini Live socket closed before completion (code {:?})",
                        code
                    ),
                ));
            }
        };
        let Some(frame) = frame_opt else {
            continue;
        };
        if let Some(err) = frame.get("error") {
            let emsg = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            return Err((502, format!("Gemini Live error: {emsg}")));
        }
        if let Some(sc) = frame.get("serverContent") {
            if let Some(delta) = sc
                .pointer("/inputTranscription/text")
                .and_then(Value::as_str)
            {
                if !delta.trim().is_empty() {
                    transcript.push_str(delta);
                    chunks.push(delta.to_string());
                }
            }
            if sc.get("turnComplete").and_then(Value::as_bool) == Some(true) {
                break;
            }
        }
    }
    let _ = ws.send_close(1000).await;

    let fmt = get_field("response_format").to_ascii_lowercase();
    let out = if fmt == "verbose_json" {
        let segments: Vec<Value> = chunks
            .into_iter()
            .enumerate()
            .map(|(id, t)| json!({ "id": id, "text": t }))
            .collect();
        json!({ "text": transcript, "segments": segments })
    } else {
        json!({ "text": transcript })
    };
    Ok(crate::error::json_response(
        200,
        &out,
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    ))
}

async fn handle_xai_stt(
    state: &AppState,
    model: &str,
    file_part: &ParsedMultipartPart,
    multi_fields: &HashMap<String, Vec<String>>,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    let tok = creds
        .api_key_str()
        .or_else(|| creds.token())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| (401u16, "No API key for xAI transcription".to_string()))?;
    if file_part.data.is_empty() {
        return Err((400, "Expected a non-empty audio file".to_string()));
    }
    let response_format = multi_fields
        .get("response_format")
        .and_then(|v| v.first())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "json".to_string());
    let stream_true = multi_fields
        .get("stream")
        .and_then(|v| v.first())
        .is_some_and(|s| s.trim() == "true");
    if !matches!(response_format.as_str(), "json" | "text" | "verbose_json") || stream_true {
        return Err((
            400,
            "xAI file transcription supports json, text, and verbose_json without streaming"
                .to_string(),
        ));
    }
    for ts_key in ["timestamp_granularities", "timestamp_granularities[]"] {
        if let Some(vals) = multi_fields.get(ts_key) {
            if vals.iter().any(|v| v.trim() != "word") {
                return Err((
                    400,
                    "xAI file transcription supports word timestamps".to_string(),
                ));
            }
        }
    }

    let mut form_fields = vec![("model".to_string(), model.to_string())];
    for key in [
        "language",
        "format",
        "multichannel",
        "channels",
        "diarize",
        "filler_words",
        "vad_threshold",
        "show_redacted_text",
        "keyterm",
        "redact",
    ] {
        if let Some(vals) = multi_fields.get(key) {
            let repeatable = matches!(key, "keyterm" | "redact");
            if (!repeatable && vals.len() > 1) || vals.iter().any(|v| v.trim().is_empty()) {
                return Err((400, format!("Invalid xAI transcription parameter: {key}")));
            }
            for v in vals {
                form_fields.push((key.to_string(), v.clone()));
            }
        }
    }

    let filename = file_part.filename.as_deref().unwrap_or("audio.wav");
    let mime = resolve_audio_mime(filename, file_part.content_type.as_deref());
    // xAI requires the `file` field LAST (`sttCore.js:53,78`)
    let (mp_ct, mp_body) = build_simple_multipart_form(
        &form_fields,
        &[("file", filename, mime.as_str(), file_part.data.as_slice())],
    );
    let url = provider_media_config("xai", "sttConfig")
        .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| "https://api.x.ai/v1/stt".to_string());
    let client = state
        .http
        .no_redirect_client_for(&url, Some(creds))
        .map_err(|e| (502u16, e))?;
    let resp = tokio::time::timeout(
        Duration::from_secs(60),
        client
            .post(&url)
            .header("Authorization", format!("Bearer {tok}"))
            .header("Content-Type", mp_ct)
            .body(mp_body)
            .send(),
    )
    .await
    .map_err(|_| (504u16, "xAI transcription timed out".to_string()))?
    .map_err(|_| (502u16, "xAI transcription endpoint unavailable".to_string()))?;

    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let code = if status >= 400 { status } else { 502 };
        return Err((code, "xAI transcription request failed".to_string()));
    }
    let mut data: Value = serde_json::from_slice(&bytes)
        .map_err(|_| (502u16, "xAI did not return a transcript".to_string()))?;
    let Some(text) = data.get("text").and_then(Value::as_str).map(str::to_string) else {
        return Err((502, "xAI did not return a transcript".to_string()));
    };
    if response_format == "text" {
        let mut r = Response::new(Body::from(text));
        *r.status_mut() = StatusCode::OK;
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        r.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        return Ok(r);
    }
    if response_format == "verbose_json" {
        if let Some(words) = data.get_mut("words").and_then(Value::as_array_mut) {
            for w in words.iter_mut() {
                if let Some(t) = w.get("text").and_then(Value::as_str).map(str::to_string) {
                    if let Some(obj) = w.as_object_mut() {
                        obj.insert("word".into(), json!(t));
                    }
                }
            }
        }
    }
    Ok(crate::error::json_response(
        200,
        &data,
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    ))
}

async fn handle_nvidia_stt(
    state: &AppState,
    model: &str,
    file_part: &ParsedMultipartPart,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    let tok = creds.token().unwrap_or("");
    let filename = file_part.filename.as_deref().unwrap_or("audio.wav");
    let mime = resolve_audio_mime(filename, file_part.content_type.as_deref());
    let (mp_ct, mp_body) = build_simple_multipart_form(
        &[("model".to_string(), model.to_string())],
        &[("file", filename, mime.as_str(), file_part.data.as_slice())],
    );
    let url = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            provider_media_config("nvidia", "sttConfig")
                .and_then(|c| c.get("baseUrl").and_then(Value::as_str).map(str::to_string))
        })
        .unwrap_or_else(|| "https://integrate.api.nvidia.com/v1/audio/transcriptions".to_string());
    let client = state
        .http
        .client_for(&url, Some(creds))
        .map_err(|e| (502u16, e))?;
    let mut req = client
        .post(&url)
        .header("Content-Type", mp_ct)
        .body(mp_body);
    if !tok.is_empty() {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    let resp = tokio::time::timeout(Duration::from_secs(60), req.send())
        .await
        .map_err(|_| (504u16, "Nvidia STT timed out".to_string()))?
        .map_err(|e| (502u16, e.to_string()))?;
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    let data: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let text = data
        .get("text")
        .or_else(|| data.get("transcript"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(crate::error::json_response(
        200,
        &json!({ "text": text }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    ))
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

/// `POST /v1/images/edits` — accepts `multipart/form-data` (OpenAI image edits) OR JSON
/// with reference image bytes/data-URI/URL (`imageGenerationCore.js`).
pub async fn handle_images_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if content_type
        .to_ascii_lowercase()
        .contains("multipart/form-data")
    {
        let Some(boundary) = extract_multipart_boundary(&content_type) else {
            return error_response(
                400,
                "Content-Type must be multipart/form-data with a boundary",
                &[],
            );
        };
        let parsed_body = parse_multipart_image_edit(&body, &boundary);
        let raw_mp = crate::handlers::media_adapters::RawMultipartImageEdit {
            content_type,
            boundary,
            bytes: body.to_vec(),
        };
        return crate::handlers::media_adapters::handle_images_edits_multi(
            &state,
            &headers,
            None,
            parsed_body,
            Some(raw_mp),
        )
        .await;
    }

    let Ok(json_body) = serde_json::from_slice::<Value>(&body) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    crate::handlers::media_adapters::handle_images_edits_multi(
        &state, &headers, None, json_body, None,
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

#[allow(clippy::too_many_arguments)] // Keeps per-attempt STT dispatch explicit without wrapper boilerplate
async fn execute_stt_once(
    state: &AppState,
    provider: &str,
    model: &str,
    transport: Option<&str>,
    file_part: &ParsedMultipartPart,
    single_fields: &HashMap<String, String>,
    multi_fields: &HashMap<String, Vec<String>>,
    body_bytes: &[u8],
    content_type: &str,
    boundary: &str,
    creds: &Credentials,
) -> Result<Response, (u16, String)> {
    if provider == "codex" {
        return handle_codex_stt(state, file_part, multi_fields, creds).await;
    }
    if transport == Some("gemini-live") {
        return handle_gemini_live_stt(model, file_part, single_fields, creds).await;
    }
    if provider == "xai" {
        return handle_xai_stt(state, model, file_part, multi_fields, creds).await;
    }
    if provider == "nvidia" {
        return handle_nvidia_stt(state, model, file_part, creds).await;
    }
    if provider == "elevenlabs" {
        let resp = handle_elevenlabs_stt(state, model, body_bytes, boundary, creds).await;
        if resp.status().is_success() {
            return Ok(resp);
        }
        return Err((resp.status().as_u16(), "ElevenLabs STT failed".to_string()));
    }
    if matches!(
        provider,
        "deepgram" | "assemblyai" | "gemini" | "google_ai_studio" | "huggingface"
    ) {
        let filename = file_part.filename.as_deref().unwrap_or("audio.wav");
        let audio_mime = resolve_audio_mime(filename, file_part.content_type.as_deref());
        if let Some(resp) = crate::handlers::media_adapters::try_specialized_stt_with_opts(
            state,
            provider,
            model,
            &file_part.data,
            &audio_mime,
            single_fields.get("language").map(String::as_str),
            single_fields.get("prompt").map(String::as_str),
            creds,
        )
        .await
        {
            if resp.status().is_success() {
                return Ok(resp);
            }
            return Err((resp.status().as_u16(), format!("{provider} STT failed")));
        }
    }

    let Some(url) = media_upstream_url(provider, "/audio/transcriptions", creds) else {
        return Err((
            400,
            format!("Provider {provider} does not support /audio/transcriptions"),
        ));
    };
    let client = state
        .http
        .client_for(&url, Some(creds))
        .map_err(|e| (502u16, e))?;
    let rewritten = replace_multipart_field(body_bytes, boundary, "model", model)
        .unwrap_or_else(|| body_bytes.to_vec());
    let mut req = client
        .post(&url)
        .header("Content-Type", content_type)
        .body(rewritten);
    if let Some(tok) = creds.token() {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }

    let upstream = tokio::time::timeout(state.config.fetch_connect_timeout, req.send())
        .await
        .map_err(|_| (504u16, "Upstream request timed out".to_string()))?
        .map_err(|e| (502u16, e.to_string()))?;
    let status = upstream.status().as_u16();
    let ct = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static("application/json"));
    let bytes = upstream.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err((status, String::from_utf8_lossy(&bytes).into_owned()));
    }
    let mut resp = Response::new(Body::from(bytes));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    resp.headers_mut().insert(header::CONTENT_TYPE, ct);
    resp.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    Ok(resp)
}

/// `POST /v1/audio/transcriptions` — multi-provider STT with `codexStt`, `geminiLiveStt`, `xai`,
/// `nvidia`, `elevenlabs`, `deepgram`, `assemblyai`, `gemini`, `huggingface`, OpenAI-compat,
/// multi-account fallback loop, and 401 OAuth refresh retry.
pub async fn handle_audio_transcriptions(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(&headers, uri.query());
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

    let parts = parse_all_multipart_parts(&body_bytes, &boundary);
    let mut file_part: Option<ParsedMultipartPart> = None;
    let mut single_fields: HashMap<String, String> = HashMap::new();
    let mut multi_fields: HashMap<String, Vec<String>> = HashMap::new();
    for part in parts {
        if part.name == "file" {
            multi_fields.entry("file".to_string()).or_default().push(
                part.filename
                    .clone()
                    .unwrap_or_else(|| "audio.wav".to_string()),
            );
            file_part = Some(part);
        } else {
            let val = String::from_utf8_lossy(&part.data).trim().to_string();
            single_fields.insert(part.name.clone(), val.clone());
            multi_fields.entry(part.name).or_default().push(val);
        }
    }
    let Some(raw_model) = single_fields
        .get("model")
        .filter(|s| !s.is_empty())
        .cloned()
    else {
        return error_response(400, "Missing multipart field 'model'", &[]);
    };
    let Some(fp) = file_part else {
        return error_response(400, "Missing required field: file", &[]);
    };

    let info = match get_model_info(&state.db, &raw_model).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;
    if provider == "codex" && model != "transcribe" {
        return error_response(400, "Use model cx/transcribe for Codex STT", &[]);
    }

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, &headers, uri.query()).await {
        if let Ok(Some(denied)) = ctx
            .enforce_resolved(&state.db, &raw_model, &provider, &model)
            .await
        {
            return denied;
        }
    }

    let transport = resolve_stt_transport(&state, &provider, &model).await;
    let stt_no_auth = registry::entry(&provider).is_some_and(|e| e.no_auth)
        || provider_media_config(&provider, "sttConfig")
            .as_ref()
            .and_then(|c| c.get("authType").and_then(Value::as_str))
            == Some("none");

    if stt_no_auth {
        let creds = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &HashSet::new(), Some(&model))
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            _ => Credentials::default(),
        };
        return match execute_stt_once(
            &state,
            &provider,
            &model,
            transport.as_deref(),
            &fp,
            &single_fields,
            &multi_fields,
            &body_bytes,
            &content_type,
            &boundary,
            &creds,
        )
        .await
        {
            Ok(resp) => {
                record_media_usage(
                    &state,
                    &provider,
                    &model,
                    None,
                    api_key.as_deref(),
                    "/v1/audio/transcriptions",
                    Map::new(),
                    0.0,
                )
                .await;
                resp
            }
            Err((st, msg)) => error_response(st, &msg, &[]),
        };
    }

    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_err: Option<String> = None;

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
                last_error: db_err,
                last_error_code,
            }) => {
                let msg = last_err
                    .or(db_err)
                    .unwrap_or_else(|| "Unavailable".to_string());
                let st = last_status.or(last_error_code).unwrap_or(503);
                return unavailable_response(
                    st,
                    &format!("[{provider}/{model}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            Ok(CredentialLookup::None) => {
                if excluded.is_empty() {
                    return error_response(
                        404,
                        &format!("No active credentials for provider: {provider}"),
                        &[],
                    );
                }
                return error_response(
                    last_status.unwrap_or(503),
                    last_err.as_deref().unwrap_or("All accounts unavailable"),
                    &[],
                );
            }
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;

        let mut outcome = execute_stt_once(
            &state,
            &provider,
            &model,
            transport.as_deref(),
            &fp,
            &single_fields,
            &multi_fields,
            &body_bytes,
            &content_type,
            &boundary,
            &creds,
        )
        .await;

        // Single 401 OAuth refresh retry persisting refreshed tokens to DB
        if let Err((401, _)) = outcome {
            if creds.refresh_token.is_some() {
                let exec = DefaultExecutor::new(&provider);
                if let Some(refreshed) = refresh_with_retry(&exec, &state.http, &mut creds, 2).await
                {
                    if refreshed.has_credential_update() {
                        apply_refreshed_media_creds(&mut creds, &refreshed);
                        if !conn_id.is_empty() && conn_id != "noauth" {
                            let _ = persist_refreshed_credentials_to_db(
                                &state.db, &conn_id, &refreshed,
                            )
                            .await;
                        }
                        outcome = execute_stt_once(
                            &state,
                            &provider,
                            &model,
                            transport.as_deref(),
                            &fp,
                            &single_fields,
                            &multi_fields,
                            &body_bytes,
                            &content_type,
                            &boundary,
                            &creds,
                        )
                        .await;
                    }
                }
            }
        }

        match outcome {
            Ok(resp) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
                }
                record_media_usage(
                    &state,
                    &provider,
                    &model,
                    Some(&conn_id),
                    api_key.as_deref(),
                    "/v1/audio/transcriptions",
                    Map::new(),
                    0.0,
                )
                .await;
                return resp;
            }
            Err((st, msg)) => {
                // Bad audio / unsupported parameters are client errors, not broken accounts.
                if (provider == "codex" && matches!(st, 400 | 413 | 504))
                    || (provider == "xai" && matches!(st, 400 | 413 | 415 | 422 | 504))
                {
                    return error_response(st, &msg, &[]);
                }
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let should_fb = mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        st,
                        &msg,
                        Some(&provider),
                        Some(&model),
                        None,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false);
                    if should_fb {
                        excluded.insert(conn_id);
                        last_status = Some(st);
                        last_err = Some(msg);
                        continue;
                    }
                }
                return error_response(st, &msg, &[]);
            }
        }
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

pub(crate) fn replace_multipart_field_pub(
    body: &[u8],
    boundary: &str,
    field_name: &str,
    new_val: &str,
) -> Option<Vec<u8>> {
    replace_multipart_field(body, boundary, field_name, new_val)
}

struct ParsedMultipartPart {
    name: String,
    filename: Option<String>,
    content_type: Option<String>,
    data: Vec<u8>,
}

fn extract_header_param(header_line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = header_line.find(&needle)? + needle.len();
    let rest = header_line.get(start..)?;
    let end = rest.find('"')?;
    rest.get(..end).map(ToString::to_string)
}

fn parse_all_multipart_parts(body: &[u8], boundary: &str) -> Vec<ParsedMultipartPart> {
    let delim = format!("--{boundary}");
    let delim_bytes = delim.as_bytes();
    let mut parts = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = body.get(pos..).and_then(|s| find_bytes(s, delim_bytes)) {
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
        let Some(next_delim_rel) = body
            .get(header_start..)
            .and_then(|s| find_bytes(s, delim_bytes))
        else {
            break;
        };
        let part_end = header_start + next_delim_rel;
        let Some(part_slice) = body.get(header_start..part_end) else {
            break;
        };
        let sep_len;
        let header_sep_rel = if let Some(r) = find_bytes(part_slice, b"\r\n\r\n") {
            sep_len = 4;
            r
        } else if let Some(r) = find_bytes(part_slice, b"\n\n") {
            sep_len = 2;
            r
        } else {
            pos = part_end;
            continue;
        };
        let header_bytes = part_slice.get(..header_sep_rel).unwrap_or(&[]);
        let header_text = String::from_utf8_lossy(header_bytes);
        let mut name = None;
        let mut filename = None;
        let mut content_type = None;
        for line in header_text.lines() {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("content-disposition:") {
                name = extract_header_param(line, "name");
                filename = extract_header_param(line, "filename");
            } else if lower.starts_with("content-type:") {
                if let Some((_, val)) = line.split_once(':') {
                    let trimmed = val.trim();
                    if !trimmed.is_empty() {
                        content_type = Some(trimmed.to_string());
                    }
                }
            }
        }
        if let Some(field_name) = name {
            let val_start = header_start + header_sep_rel + sep_len;
            let mut val_end = part_end;
            if val_end >= val_start + 2
                && body.get(val_end - 2..val_end) == Some(b"\r\n".as_slice())
            {
                val_end -= 2;
            } else if val_end > val_start && body.get(val_end - 1) == Some(&b'\n') {
                val_end -= 1;
            }
            let data = body
                .get(val_start..val_end)
                .map(|s| s.to_vec())
                .unwrap_or_default();
            parts.push(ParsedMultipartPart {
                name: field_name,
                filename,
                content_type,
                data,
            });
        }
        pos = part_end;
    }
    parts
}

fn parse_multipart_image_edit(body: &[u8], boundary: &str) -> Value {
    let parts = parse_all_multipart_parts(body, boundary);
    let mut obj = Map::new();
    let mut images: Vec<Value> = Vec::new();
    for part in parts {
        match part.name.as_str() {
            "image" | "image[]" | "images" | "images[]" => {
                let mime = part.content_type.unwrap_or_else(|| "image/png".to_string());
                let b64 = base64::engine::general_purpose::STANDARD.encode(&part.data);
                images.push(json!(format!("data:{mime};base64,{b64}")));
            }
            "mask" | "mask_image" => {
                let mime = part.content_type.unwrap_or_else(|| "image/png".to_string());
                let b64 = base64::engine::general_purpose::STANDARD.encode(&part.data);
                obj.insert("mask".into(), json!(format!("data:{mime};base64,{b64}")));
            }
            "n" => {
                let s = String::from_utf8_lossy(&part.data).trim().to_string();
                if let Ok(n) = s.parse::<u64>() {
                    obj.insert("n".into(), json!(n));
                }
            }
            other => {
                let s = String::from_utf8_lossy(&part.data).trim().to_string();
                if !s.is_empty() {
                    obj.insert(other.to_string(), json!(s));
                }
            }
        }
    }
    if let Some(first) = images.first().cloned() {
        obj.insert("image".into(), first);
    }
    if !images.is_empty() {
        obj.insert("images".into(), Value::Array(images));
    }
    Value::Object(obj)
}

/// Build an ElevenLabs Scribe `/v1/speech-to-text` multipart request (`sttCore.js:194-230`).
pub(crate) fn build_elevenlabs_stt_multipart(
    model: &str,
    audio_bytes: &[u8],
    filename: &str,
    audio_mime: &str,
    fields: &std::collections::HashMap<String, String>,
) -> (String, Vec<u8>, Option<&'static str>, String) {
    let boundary = format!("----9rElevenStt{}", uuid::Uuid::new_v4().simple());
    let mut out = Vec::with_capacity(audio_bytes.len() + 512);
    let push_text = |buf: &mut Vec<u8>, name: &str, val: &str| {
        buf.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        buf.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };

    out.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {audio_mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    out.extend_from_slice(audio_bytes);
    out.extend_from_slice(b"\r\n");

    push_text(&mut out, "model_id", model);

    let get = |k: &str| -> &str { fields.get(k).map(|s| s.trim()).unwrap_or("") };
    let lang = get("language");
    if !lang.is_empty() {
        push_text(&mut out, "language_code", lang);
    }
    let gran = get("timestamps_granularity");
    if matches!(gran, "word" | "character" | "none") {
        push_text(&mut out, "timestamps_granularity", gran);
    }
    if get("tag_audio_events") == "true" {
        push_text(&mut out, "tag_audio_events", "true");
    }
    if get("diarize") == "true" {
        push_text(&mut out, "diarize", "true");
    } else if let Ok(num) = get("num_speakers").parse::<u32>() {
        if (1..=32).contains(&num) {
            push_text(&mut out, "num_speakers", &num.to_string());
        }
    }

    let fmt = {
        let raw = get("response_format").to_ascii_lowercase();
        if raw.is_empty() {
            "json".to_string()
        } else {
            raw
        }
    };
    let extra_format = match fmt.as_str() {
        "srt" => Some("srt"),
        "vtt" => Some("vtt"),
        "verbose_json" => Some("seg_json"),
        _ => None,
    };
    if let Some(ef) = extra_format {
        let af = json!([{ "format": ef }]).to_string();
        push_text(&mut out, "additional_formats", &af);
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());

    (
        format!("multipart/form-data; boundary={boundary}"),
        out,
        extra_format,
        fmt,
    )
}

async fn handle_elevenlabs_stt(
    state: &AppState,
    model: &str,
    body_bytes: &[u8],
    boundary: &str,
    creds: &crate::types::Credentials,
) -> Response {
    let parts = parse_all_multipart_parts(body_bytes, boundary);
    let mut file_part: Option<ParsedMultipartPart> = None;
    let mut fields = std::collections::HashMap::new();
    for part in parts {
        if part.name == "file" {
            file_part = Some(part);
        } else {
            let val = String::from_utf8_lossy(&part.data).trim().to_string();
            fields.insert(part.name, val);
        }
    }
    let Some(fp) = file_part else {
        return error_response(400, "Missing required field: file", &[]);
    };
    let filename = fp.filename.unwrap_or_else(|| "audio.wav".to_string());
    let mime = fp.content_type.unwrap_or_else(|| "audio/wav".to_string());

    let (mp_ct, mp_body, extra_fmt, resp_fmt) =
        build_elevenlabs_stt_multipart(model, &fp.data, &filename, &mime, &fields);

    let url = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|b| b.trim_end_matches('/').to_string())
        .unwrap_or_else(|| "https://api.elevenlabs.io/v1/speech-to-text".to_string());

    let client = match state.http.client_for(&url, Some(creds)) {
        Ok(c) => c,
        Err(e) => return error_response(502, &e, &[]),
    };
    let mut req = client
        .post(&url)
        .header("Content-Type", mp_ct)
        .body(mp_body);
    if let Some(tok) = creds.token() {
        req = req.header("xi-api-key", tok);
    }

    let upstream = match tokio::time::timeout(state.config.fetch_connect_timeout, req.send()).await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return error_response(502, &e.to_string(), &[]),
        Err(_) => return error_response(504, "Upstream request timed out", &[]),
    };

    let status = upstream.status().as_u16();
    let bytes = upstream.bytes().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        let err_text = String::from_utf8_lossy(&bytes);
        let msg = serde_json::from_slice::<Value>(&bytes)
            .ok()
            .and_then(|j| {
                j.pointer("/error/message")
                    .or_else(|| j.get("error"))
                    .or_else(|| j.get("message"))
                    .or_else(|| j.pointer("/detail/message"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| err_text.into_owned());
        return error_response(status, &msg, &[]);
    }

    let data: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!({}));
    let text = data
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let extra_content = extra_fmt.and_then(|fmt_name| {
        data.get("additional_formats")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|f| f.get("format").and_then(Value::as_str) == Some(fmt_name))
            })
            .and_then(|f| f.get("content"))
            .and_then(Value::as_str)
    });

    if matches!(resp_fmt.as_str(), "srt" | "vtt" | "text") {
        let body_str = if matches!(resp_fmt.as_str(), "srt" | "vtt") {
            extra_content.unwrap_or(&text).to_string()
        } else {
            text
        };
        let mut resp = Response::new(Body::from(body_str));
        *resp.status_mut() = StatusCode::OK;
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        resp.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_ORIGIN,
            HeaderValue::from_static("*"),
        );
        return resp;
    }

    if resp_fmt == "verbose_json" {
        let mut out = Map::new();
        out.insert("text".into(), json!(text));
        out.insert(
            "language".into(),
            data.get("language_code").cloned().unwrap_or(Value::Null),
        );
        if let Some(lp) = data.get("language_probability").filter(|v| !v.is_null()) {
            out.insert("language_probability".into(), lp.clone());
        }
        if let Some(words) = data.get("words").filter(|v| v.is_array()) {
            out.insert("words".into(), words.clone());
        }
        if let Some(ns) = data.get("num_speakers").filter(|v| !v.is_null()) {
            out.insert("num_speakers".into(), ns.clone());
        }
        if let Some(seg_raw) = extra_content {
            if let Ok(segs) = serde_json::from_str::<Value>(seg_raw) {
                out.insert("segments".into(), segs);
            }
        }
        return crate::error::json_response(
            200,
            &Value::Object(out),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }

    crate::error::json_response(
        200,
        &json!({ "text": text }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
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

/// `POST /v1/web/fetch` (and `/v1/fetch`) — SSRF-safe web URL fetch and text extraction.
pub async fn handle_web_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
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
        .or_else(|| body.get("max_characters"))
        .or_else(|| body.get("maxCharacters"))
        .and_then(Value::as_u64)
        .unwrap_or(50_000)
        .clamp(100, 200_000) as usize;
    let format = body
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("markdown");

    // SSRF guard MUST run BEFORE dispatching to any provider or direct HTTP fetch (`src/sse/handlers/fetch.js:83-90`).
    let validated = match validate_public_http_url(raw_url).await {
        Ok(u) => u,
        Err(msg) => return error_response(400, &msg, &[]),
    };

    // Dispatch to configured fetch provider (explicit provider/combo OR auto-selected provider)
    // before falling back to direct SSRF-safe HTTP fetch.
    let prov_opt = body
        .get("provider")
        .or_else(|| body.get("model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(resp) = dispatch_web_fetch_providers(
        &state,
        &headers,
        uri.query(),
        validated.as_str(),
        prov_opt,
        format,
        max_chars,
    )
    .await
    {
        return resp;
    }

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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validate_public_http_url_blocks_loopback_and_metadata() {
        assert!(validate_public_http_url("http://127.0.0.1/admin")
            .await
            .is_err());
        assert!(
            validate_public_http_url("http://169.254.169.254/latest/meta-data")
                .await
                .is_err()
        );
        assert!(validate_public_http_url("http://localhost:8080/secret")
            .await
            .is_err());
    }

    #[test]
    fn elevenlabs_stt_multipart_uses_model_id_and_scribe_fields() {
        let mut fields = std::collections::HashMap::new();
        fields.insert("language".into(), "en".into());
        fields.insert("response_format".into(), "srt".into());
        fields.insert("diarize".into(), "true".into());
        let (ct, bytes, extra, fmt) = build_elevenlabs_stt_multipart(
            "scribe_v2",
            b"RIFFfakewav",
            "clip.wav",
            "audio/wav",
            &fields,
        );
        assert!(ct.starts_with("multipart/form-data; boundary="));
        assert_eq!(extra, Some("srt"));
        assert_eq!(fmt, "srt");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("name=\"model_id\"\r\n\r\nscribe_v2"));
        assert!(!text.contains("name=\"model\"\r\n"));
        assert!(text.contains("name=\"language_code\"\r\n\r\nen"));
        assert!(text.contains("name=\"diarize\"\r\n\r\ntrue"));
        assert!(text.contains("name=\"additional_formats\""));
    }

    #[test]
    fn multipart_image_edit_parses_file_and_prompt() {
        let body = concat!(
            "--b1\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nopenai/gpt-image-1\r\n",
            "--b1\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nmake it blue\r\n",
            "--b1\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n",
            "--b1--\r\n"
        );
        let parsed = parse_multipart_image_edit(body.as_bytes(), "b1");
        assert_eq!(parsed["model"], json!("openai/gpt-image-1"));
        assert_eq!(parsed["prompt"], json!("make it blue"));
        assert!(parsed["image"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));
    }

    #[test]
    fn stt_wav_pcm_extraction_and_audio_mime_resolution() {
        let pcm = vec![0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
        let wav16 = pcm_to_wav(&pcm, 16_000, 1, 16);
        assert!(is_valid_riff_wav(&wav16));
        assert_eq!(
            try_extract_matching_wav_pcm(&wav16, 16_000).as_deref(),
            Some(pcm.as_slice())
        );
        assert!(try_extract_matching_wav_pcm(&wav16, 24_000).is_none());
        assert_eq!(resolve_audio_mime("clip.mp3", None), "audio/mpeg");
        assert_eq!(
            resolve_audio_mime("clip.bin", Some("audio/webm")),
            "audio/webm"
        );
        assert!(is_printable_ascii("acct_123-XYZ"));
        assert!(!is_printable_ascii("bad token\r\n"));
    }
}

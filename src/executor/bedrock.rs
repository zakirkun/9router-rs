//! Amazon Bedrock executor: AWS Signature Version 4 signing, region SSRF guard,
//! credential probing, and AWS EventStream binary framing decoder
//! (reference: `open-sse/executors/bedrock.js`, `open-sse/utils/awsSigv4.js`,
//! `open-sse/utils/awsEventStream.js`, `open-sse/config/awsConstants.js`).

use crate::executor::{ExecutorError, HttpClients};
use crate::formats::Format;
use crate::types::Credentials;
use base64::Engine;
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

type HmacSha256 = Hmac<Sha256>;

pub const AWS_ALGORITHM: &str = "AWS4-HMAC-SHA256";
pub const AWS_TERMINATOR: &str = "aws4_request";
pub const AWS_KEY_PREFIX: &str = "AWS4";
pub const AWS_DATE_HEADER: &str = "x-amz-date";
pub const AWS_SECURITY_TOKEN_HEADER: &str = "x-amz-security-token";

pub const BEDROCK_SERVICE: &str = "bedrock";
pub const BEDROCK_DEFAULT_REGION: &str = "us-east-1";
pub const BEDROCK_ANTHROPIC_VERSION: &str = "bedrock-2023-05-31";
pub const BEDROCK_STREAM_PATH: &str = "invoke-with-response-stream";
pub const BEDROCK_INVOKE_PATH: &str = "invoke";
pub const BEDROCK_ERROR_TYPE_HEADER: &str = "x-amzn-errortype";
pub const BEDROCK_ACCESS_DENIED_ERROR: &str = "AccessDeniedException";

pub const EVENTSTREAM_MAX_MESSAGE_BYTES: usize = 24 * 1024 * 1024;
pub const EVENTSTREAM_MAX_HEADERS_BYTES: usize = 128 * 1024;

static AWS_REGION_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,30}$").ok());
static CLAUDE_FAMILY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(^|[./])anthropic\.").ok());
static XAI_FAMILY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(^|[./])xai\.").ok());

/// Static AWS credentials for SigV4 signing.
#[derive(Debug, Clone)]
pub struct AwsCredentials {
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

/// True when `provider` uses the Amazon Bedrock executor (`bedrock`, `br`, `bedrock-xai`, `brx`).
pub fn is_bedrock_provider(provider: &str) -> bool {
    matches!(provider, "bedrock" | "br" | "bedrock-xai" | "brx")
}

/// True when `provider` is the xAI OpenAI-wire Bedrock variant.
pub fn is_bedrock_xai(provider: &str) -> bool {
    matches!(provider, "bedrock-xai" | "brx")
}

/// Percent-encode per RFC 3986 (also escaping `!'()*` as required by AWS SigV4).
pub fn escape_uri(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        let is_unreserved =
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if is_unreserved {
            out.push(*byte as char);
        } else {
            out.push('%');
            let hi = (byte >> 4) & 0x0f;
            let lo = byte & 0x0f;
            out.push(hex_upper(hi));
            out.push(hex_upper(lo));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => (b'0' + nibble) as char,
        10..=15 => (b'A' + (nibble - 10)) as char,
        _ => '0',
    }
}

/// Validate an AWS region string to prevent host injection / SSRF.
pub fn validate_aws_region(region: &str) -> Result<String, ExecutorError> {
    let trimmed = region.trim();
    if AWS_REGION_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
    {
        Ok(trimmed.to_string())
    } else {
        Err(ExecutorError::Config(format!(
            "Invalid AWS region: {trimmed:?}"
        )))
    }
}

/// Validate that a Bedrock model ID belongs to the expected provider family.
pub fn validate_bedrock_model_family(provider: &str, model: &str) -> Result<(), ExecutorError> {
    if is_bedrock_xai(provider) {
        if XAI_FAMILY_RE.as_ref().is_some_and(|re| re.is_match(model)) {
            Ok(())
        } else {
            Err(ExecutorError::Config(format!(
                "Model \"{model}\" is not an xAI Bedrock model (expected e.g. \"us.xai.grok-4.6\")"
            )))
        }
    } else if CLAUDE_FAMILY_RE
        .as_ref()
        .is_some_and(|re| re.is_match(model))
    {
        Ok(())
    } else {
        Err(ExecutorError::Config(format!(
            "Model \"{model}\" is not an Anthropic Bedrock model (expected e.g. \"us.anthropic.claude-sonnet-4-5-20250929-v1:0\")"
        )))
    }
}

/// Resolve AWS credentials from `Credentials` (`providerSpecificData` / `apiKey`) or env vars.
pub fn resolve_aws_credentials(creds: &Credentials) -> Result<AwsCredentials, ExecutorError> {
    let mut access_key = creds
        .psd_str("accessKeyId")
        .or_else(|| creds.psd_str("awsAccessKeyId"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let mut secret_key = creds
        .psd_str("secretAccessKey")
        .or_else(|| creds.psd_str("awsSecretAccessKey"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let session_token = creds
        .psd_str("sessionToken")
        .or_else(|| creds.psd_str("awsSessionToken"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var("AWS_SESSION_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty())
        });

    // Support `apiKey` carrying either `accessKeyId:secretAccessKey` or secretAccessKey alongside psd.accessKeyId
    if let Some(raw) = creds.api_key_str().map(str::trim).filter(|s| !s.is_empty()) {
        if access_key.is_none() && secret_key.is_none() {
            if let Some((ak, sk)) = raw.split_once(':') {
                if !ak.trim().is_empty() && !sk.trim().is_empty() {
                    access_key = Some(ak.trim().to_string());
                    secret_key = Some(sk.trim().to_string());
                }
            }
        } else if access_key.is_some() && secret_key.is_none() {
            secret_key = Some(raw.to_string());
        } else if access_key.is_none() && secret_key.is_some() {
            access_key = Some(raw.to_string());
        }
    }

    if access_key.is_none() {
        access_key = std::env::var("AWS_ACCESS_KEY_ID")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }
    if secret_key.is_none() {
        secret_key = std::env::var("AWS_SECRET_ACCESS_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
    }

    match (access_key, secret_key) {
        (Some(access_key_id), Some(secret_access_key)) => Ok(AwsCredentials {
            access_key_id,
            secret_access_key,
            session_token,
        }),
        _ => Err(ExecutorError::Config(
            "AWS Bedrock requires accessKeyId and secretAccessKey (in providerSpecificData, apiKey 'AK:SK', or AWS_ACCESS_KEY_ID/AWS_SECRET_ACCESS_KEY)".into(),
        )),
    }
}

/// Resolve and validate the AWS region for a Bedrock connection.
pub fn resolve_bedrock_region(creds: &Credentials) -> Result<String, ExecutorError> {
    let raw = creds
        .psd_str("region")
        .or_else(|| creds.psd_str("awsRegion"))
        .map(str::to_string)
        .or_else(|| std::env::var("AWS_REGION").ok())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| BEDROCK_DEFAULT_REGION.to_string());
    validate_aws_region(&raw)
}

/// Build the Bedrock runtime invocation URL.
pub fn build_bedrock_url(
    model: &str,
    stream: bool,
    creds: &Credentials,
) -> Result<(String, String), ExecutorError> {
    let region = resolve_bedrock_region(creds)?;
    let action = if stream {
        BEDROCK_STREAM_PATH
    } else {
        BEDROCK_INVOKE_PATH
    };
    let escaped = escape_uri(model);
    if let Some(custom_base) = creds
        .psd_str("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return Ok((
            format!(
                "{}/model/{escaped}/{action}",
                custom_base.trim_end_matches('/')
            ),
            region,
        ));
    }
    Ok((
        format!("https://bedrock-runtime.{region}.amazonaws.com/model/{escaped}/{action}"),
        region,
    ))
}

/// Transform a request body for Amazon Bedrock (`bedrock` Claude wire vs `bedrock-xai` OpenAI wire).
pub fn transform_bedrock_request(provider: &str, mut body: Value) -> Value {
    if let Some(obj) = body.as_object_mut() {
        obj.remove("model");
        obj.remove("stream");
        obj.remove("stream_options");
        if !is_bedrock_xai(provider) {
            obj.insert("anthropic_version".into(), json!(BEDROCK_ANTHROPIC_VERSION));
        }
    }
    body
}

/// Wire format returned by Bedrock for this provider.
pub fn bedrock_wire_format(provider: &str) -> Format {
    if is_bedrock_xai(provider) {
        Format::OpenAi
    } else {
        Format::Claude
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>, ExecutorError> {
    let mut mac = HmacSha256::new_from_slice(key)
        .map_err(|e| ExecutorError::Config(format!("HMAC key error: {e}")))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

fn canonical_path(pathname: &str, double_encode_path: bool) -> String {
    let p = if pathname.is_empty() { "/" } else { pathname };
    if !double_encode_path {
        return p.to_string();
    }
    let encoded = p.split('/').map(escape_uri).collect::<Vec<_>>().join("/");
    if encoded.is_empty() {
        "/".to_string()
    } else {
        encoded
    }
}

fn collapse_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

/// Sign an HTTP request with AWS Signature Version 4 (`signAwsRequest`).
#[allow(clippy::too_many_arguments)]
pub fn sign_aws_request(
    method: &str,
    url: &str,
    headers: &IndexMap<String, String>,
    body: &[u8],
    region: &str,
    service: &str,
    credentials: &AwsCredentials,
    double_encode_path: bool,
    now: DateTime<Utc>,
) -> Result<IndexMap<String, String>, ExecutorError> {
    if credentials.access_key_id.is_empty() || credentials.secret_access_key.is_empty() {
        return Err(ExecutorError::Config(
            "AWS SigV4 requires both accessKeyId and secretAccessKey".into(),
        ));
    }

    let parsed =
        url::Url::parse(url).map_err(|e| ExecutorError::Config(format!("Invalid AWS URL: {e}")))?;
    if parsed.query().is_some_and(|q| !q.is_empty()) {
        return Err(ExecutorError::Config(
            "AWS SigV4 signing does not support query strings".into(),
        ));
    }

    let host = match (parsed.host_str(), parsed.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_string(),
        _ => return Err(ExecutorError::Config("AWS URL missing host".into())),
    };

    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let payload_hash = sha256_hex(body);

    let mut headers_to_sign = headers.clone();
    headers_to_sign.insert("host".to_string(), host);
    headers_to_sign.insert(AWS_DATE_HEADER.to_string(), amz_date.clone());
    if let Some(ref st) = credentials.session_token {
        headers_to_sign.insert(AWS_SECURITY_TOKEN_HEADER.to_string(), st.clone());
    }

    let mut normalized: Vec<(String, String)> = headers_to_sign
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), collapse_whitespace(v)))
        .collect();
    normalized.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut canonical_headers = String::new();
    let mut signed_names = Vec::with_capacity(normalized.len());
    for (k, v) in &normalized {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
        signed_names.push(k.as_str());
    }
    let signed_headers = signed_names.join(";");

    let canonical_request = format!(
        "{}\n{}\n\n{}\n{}\n{}",
        method.to_ascii_uppercase(),
        canonical_path(parsed.path(), double_encode_path),
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let credential_scope = format!("{date_stamp}/{region}/{service}/{AWS_TERMINATOR}");
    let string_to_sign = format!(
        "{AWS_ALGORITHM}\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_secret = format!("{AWS_KEY_PREFIX}{}", credentials.secret_access_key);
    let k_date = hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes())?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, service.as_bytes())?;
    let k_signing = hmac_sha256(&k_service, AWS_TERMINATOR.as_bytes())?;
    let sig_bytes = hmac_sha256(&k_signing, string_to_sign.as_bytes())?;
    let signature = hex::encode(sig_bytes);

    let mut out = headers_to_sign;
    out.insert(
        "Authorization".to_string(),
        format!(
            "{AWS_ALGORITHM} Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key_id
        ),
    );
    Ok(out)
}

/// Copy of signed headers safe to write to request logs (`redactSignedHeaders` in `bedrock.js`).
/// Redacts the SigV4 signature and temporary AWS session token while retaining key id / signed headers.
pub fn redact_signed_headers(headers: &IndexMap<String, String>) -> IndexMap<String, String> {
    let mut redacted = headers.clone();
    if let Some(auth) = redacted.get_mut("Authorization") {
        if let Some(idx) = auth.find("Signature=") {
            let prefix = &auth[..idx + "Signature=".len()];
            let rest = &auth[idx + "Signature=".len()..];
            let hex_len = rest.bytes().take_while(|b| b.is_ascii_hexdigit()).count();
            if hex_len > 0 {
                let tail = &rest[hex_len..];
                *auth = format!("{prefix}<redacted>{tail}");
            }
        }
    }
    if let Some(token) = redacted.get_mut(AWS_SECURITY_TOKEN_HEADER) {
        *token = "<redacted>".to_string();
    }
    redacted
}

/// Probe Bedrock credentials using `GET https://bedrock.{region}.amazonaws.com/foundation-models`.
pub async fn probe_bedrock_credentials(
    clients: &HttpClients,
    creds: &Credentials,
) -> (bool, Option<String>) {
    let aws_creds = match resolve_aws_credentials(creds) {
        Ok(c) => c,
        Err(e) => return (false, Some(e.to_string())),
    };
    let region = match resolve_bedrock_region(creds) {
        Ok(r) => r,
        Err(e) => return (false, Some(e.to_string())),
    };
    let url = if let Some(base) = creds
        .psd_str("controlPlaneUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("{}/foundation-models", base.trim_end_matches('/'))
    } else {
        format!("https://bedrock.{region}.amazonaws.com/foundation-models")
    };

    let mut base_headers = IndexMap::new();
    base_headers.insert("Accept".to_string(), "application/json".to_string());
    let signed = match sign_aws_request(
        "GET",
        &url,
        &base_headers,
        b"",
        &region,
        BEDROCK_SERVICE,
        &aws_creds,
        true,
        Utc::now(),
    ) {
        Ok(h) => h,
        Err(e) => return (false, Some(e.to_string())),
    };

    let client = match clients.no_redirect_client_for(&url, Some(creds)) {
        Ok(c) => c,
        Err(e) => return (false, Some(e)),
    };
    let mut req = client.get(&url);
    for (k, v) in &signed {
        if !k.eq_ignore_ascii_case("host") {
            req = req.header(k.as_str(), v.as_str());
        }
    }
    match tokio::time::timeout(Duration::from_secs(8), req.send()).await {
        Ok(Ok(resp)) => {
            if resp.status().is_success() {
                return (true, None);
            }
            let status = resp.status().as_u16();
            let err_type = resp
                .headers()
                .get(BEDROCK_ERROR_TYPE_HEADER)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .split(':')
                .next()
                .unwrap_or("")
                .to_string();
            if err_type == BEDROCK_ACCESS_DENIED_ERROR {
                return (true, None);
            }
            let body_msg = resp
                .text()
                .await
                .ok()
                .and_then(|t| serde_json::from_str::<Value>(&t).ok())
                .and_then(|v| {
                    v.get("message")
                        .or_else(|| v.get("Message"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                });
            let detail = match (err_type.is_empty(), body_msg) {
                (false, Some(msg)) => format!("{err_type}: {msg}"),
                (false, None) => err_type,
                (true, Some(msg)) => msg,
                (true, None) => format!("HTTP {status}"),
            };
            (
                false,
                Some(format!("AWS Bedrock probe failed (HTTP {status} {detail})")),
            )
        }
        Ok(Err(e)) => (false, Some(e.to_string())),
        Err(_) => (false, Some("AWS Bedrock probe timed out".into())),
    }
}

// ─── AWS EventStream binary framing ──────────────────────────────────────────

static CRC32_TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
    let mut table = [0u32; 256];
    for (idx, slot) in table.iter_mut().enumerate() {
        let mut value = idx as u32;
        for _ in 0..8 {
            value = if (value & 1) != 0 {
                (value >> 1) ^ 0xedb8_8320
            } else {
                value >> 1
            };
        }
        *slot = value;
    }
    table
});

/// Standard IEEE CRC32 used by AWS EventStream preludes and message trailers.
pub fn crc32(bytes: &[u8]) -> u32 {
    let table = &*CRC32_TABLE;
    let mut crc: u32 = 0xffff_ffff;
    for &b in bytes {
        let idx = ((crc ^ (b as u32)) & 0xff) as usize;
        crc = table[idx] ^ (crc >> 8);
    }
    !crc
}

/// Decoded AWS EventStream frame.
#[derive(Debug, Clone)]
pub struct EventFrame {
    pub headers: IndexMap<String, String>,
    pub payload: Option<Value>,
}

/// Decode one complete AWS EventStream binary frame (`parseEventFrame`).
pub fn parse_event_frame(data: &[u8]) -> Result<EventFrame, String> {
    if data.len() < 16 {
        return Err("AWS EventStream frame is shorter than 16 bytes".into());
    }
    let total_length = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    let headers_length = u32::from_be_bytes([data[4], data[5], data[6], data[7]]) as usize;
    let prelude_crc = u32::from_be_bytes([data[8], data[9], data[10], data[11]]);

    if total_length != data.len() {
        return Err("AWS EventStream frame length does not match its prelude".into());
    }
    if total_length > EVENTSTREAM_MAX_MESSAGE_BYTES
        || headers_length > EVENTSTREAM_MAX_HEADERS_BYTES
        || headers_length > total_length.saturating_sub(16)
    {
        return Err("AWS EventStream frame bounds are invalid".into());
    }
    if prelude_crc != crc32(&data[0..8]) {
        return Err("AWS EventStream prelude CRC mismatch".into());
    }
    let msg_crc_offset = total_length - 4;
    let msg_crc = u32::from_be_bytes([
        data[msg_crc_offset],
        data[msg_crc_offset + 1],
        data[msg_crc_offset + 2],
        data[msg_crc_offset + 3],
    ]);
    if msg_crc != crc32(&data[0..msg_crc_offset]) {
        return Err("AWS EventStream message CRC mismatch".into());
    }

    let mut headers = IndexMap::new();
    let mut names = HashSet::new();
    let mut offset = 12usize;
    let header_end = offset + headers_length;

    while offset < header_end {
        let name_len = *data
            .get(offset)
            .ok_or_else(|| "AWS EventStream header exceeds bounds".to_string())?
            as usize;
        offset += 1;
        if offset + name_len + 1 > header_end {
            return Err("AWS EventStream header exceeds its declared bounds".into());
        }
        let name = String::from_utf8_lossy(&data[offset..offset + name_len]).into_owned();
        offset += name_len;
        if !names.insert(name.clone()) {
            return Err(format!("AWS EventStream contains duplicate header: {name}"));
        }
        let htype = data[offset];
        offset += 1;
        match htype {
            0 => {
                headers.insert(name, "true".into());
            }
            1 => {
                headers.insert(name, "false".into());
            }
            2 => {
                if offset + 1 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                headers.insert(name, (data[offset] as i8).to_string());
                offset += 1;
            }
            3 => {
                if offset + 2 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                let v = i16::from_be_bytes([data[offset], data[offset + 1]]);
                headers.insert(name, v.to_string());
                offset += 2;
            }
            4 => {
                if offset + 4 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                let v = i32::from_be_bytes([
                    data[offset],
                    data[offset + 1],
                    data[offset + 2],
                    data[offset + 3],
                ]);
                headers.insert(name, v.to_string());
                offset += 4;
            }
            5 | 8 => {
                if offset + 8 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                offset += 8;
            }
            6 | 7 => {
                if offset + 2 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                let vlen = u16::from_be_bytes([data[offset], data[offset + 1]]) as usize;
                offset += 2;
                if offset + vlen > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                if htype == 7 {
                    let s = String::from_utf8_lossy(&data[offset..offset + vlen]).into_owned();
                    headers.insert(name, s);
                }
                offset += vlen;
            }
            9 => {
                if offset + 16 > header_end {
                    return Err("AWS EventStream header exceeds its declared bounds".into());
                }
                offset += 16;
            }
            other => {
                return Err(format!(
                    "AWS EventStream header {name} has unknown type {other}"
                ));
            }
        }
    }

    let payload_bytes = &data[header_end..msg_crc_offset];
    if payload_bytes.is_empty() {
        return Ok(EventFrame {
            headers,
            payload: None,
        });
    }
    let payload_text = String::from_utf8_lossy(payload_bytes);
    if payload_text.trim().is_empty() {
        return Ok(EventFrame {
            headers,
            payload: None,
        });
    }
    let payload: Value = serde_json::from_str(&payload_text)
        .map_err(|e| format!("AWS EventStream payload is not valid JSON ({e})"))?;
    Ok(EventFrame {
        headers,
        payload: Some(payload),
    })
}

/// Encode one AWS EventStream binary frame (`encodeEventFrame`), useful for fixtures and tests.
pub fn encode_event_frame(headers: &IndexMap<String, String>, payload: Option<&Value>) -> Vec<u8> {
    let mut header_bytes = Vec::new();
    for (name, value) in headers {
        let nb = name.as_bytes();
        let vb = value.as_bytes();
        header_bytes.push(nb.len().min(255) as u8);
        header_bytes.extend_from_slice(&nb[..nb.len().min(255)]);
        header_bytes.push(7); // string type
        let vlen = vb.len().min(u16::MAX as usize) as u16;
        header_bytes.extend_from_slice(&vlen.to_be_bytes());
        header_bytes.extend_from_slice(&vb[..vlen as usize]);
    }
    let payload_bytes = match payload {
        Some(v) => serde_json::to_vec(v).unwrap_or_default(),
        None => Vec::new(),
    };
    let total_length = 16 + header_bytes.len() + payload_bytes.len();
    let mut frame = Vec::with_capacity(total_length);
    frame.extend_from_slice(&(total_length as u32).to_be_bytes());
    frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    let prelude_crc = crc32(&frame[0..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(&payload_bytes);
    let msg_crc = crc32(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

/// Stateful incremental decoder translating Bedrock AWS EventStream frames into SSE bytes
/// consumable by [`crate::stream::transform::SseTransformer`].
pub struct EventStreamToSseDecoder {
    buf: Vec<u8>,
    wire_format: Format,
    saw_terminal_event: bool,
    failed: bool,
}

impl EventStreamToSseDecoder {
    pub fn new(wire_format: Format) -> Self {
        Self {
            buf: Vec::new(),
            wire_format,
            saw_terminal_event: false,
            failed: false,
        }
    }

    fn fail(&mut self, msg: impl Into<String>) -> Result<Vec<u8>, String> {
        self.failed = true;
        Err(msg.into())
    }

    /// Push arbitrary network bytes and emit any completed SSE payloads.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<u8>, String> {
        if self.failed {
            return Err("Bedrock EventStream decoder already failed".to_string());
        }
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while self.buf.len() >= 12 {
            let Some(prelude) = self.buf.get(..8) else {
                break;
            };
            let Some(crc_slice) = self.buf.get(8..12) else {
                break;
            };
            let Some(total_bytes) = prelude.get(..4).and_then(|s| <[u8; 4]>::try_from(s).ok())
            else {
                return self.fail("Bedrock EventStream frame bounds are invalid");
            };
            let Some(headers_bytes) = prelude.get(4..8).and_then(|s| <[u8; 4]>::try_from(s).ok())
            else {
                return self.fail("Bedrock EventStream frame bounds are invalid");
            };
            let Ok(prelude_crc_bytes): Result<[u8; 4], _> = crc_slice.try_into() else {
                return self.fail("Bedrock EventStream prelude CRC mismatch");
            };

            // Verify prelude CRC immediately before buffering `total_len` bytes (`bedrock.js` L245-250).
            let prelude_crc = u32::from_be_bytes(prelude_crc_bytes);
            if prelude_crc != crc32(prelude) {
                return self.fail("Bedrock EventStream prelude CRC mismatch");
            }

            let total_len = u32::from_be_bytes(total_bytes) as usize;
            let headers_len = u32::from_be_bytes(headers_bytes) as usize;
            if !(16..=EVENTSTREAM_MAX_MESSAGE_BYTES).contains(&total_len)
                || headers_len > EVENTSTREAM_MAX_HEADERS_BYTES
                || headers_len > total_len.saturating_sub(16)
            {
                return self.fail("Bedrock EventStream frame bounds are invalid");
            }
            if self.buf.len() < total_len {
                break;
            }
            let frame_bytes: Vec<u8> = self.buf.drain(..total_len).collect();
            let frame = match parse_event_frame(&frame_bytes) {
                Ok(f) => f,
                Err(e) => return self.fail(e),
            };
            let msg_type = frame
                .headers
                .get(":message-type")
                .map(String::as_str)
                .unwrap_or("event");
            if msg_type == "exception" || msg_type == "error" {
                let err_msg = frame
                    .payload
                    .as_ref()
                    .and_then(|p| {
                        p.get("message")
                            .or_else(|| p.get("Message"))
                            .and_then(Value::as_str)
                    })
                    .or_else(|| frame.headers.get(":error-message").map(String::as_str))
                    .or_else(|| frame.headers.get(":exception-type").map(String::as_str))
                    .or_else(|| frame.headers.get(":error-code").map(String::as_str))
                    .unwrap_or("Bedrock stream error");
                return self.fail(err_msg.to_string());
            }

            if self.wire_format == Format::Kiro {
                let ev_type = frame
                    .headers
                    .get(":event-type")
                    .cloned()
                    .unwrap_or_default();
                let mut obj = match frame.payload {
                    Some(Value::Object(m)) => m,
                    Some(other) => {
                        let mut m = serde_json::Map::new();
                        m.insert("payload".into(), other);
                        m
                    }
                    None => serde_json::Map::new(),
                };
                if !ev_type.is_empty() {
                    obj.insert("_eventType".into(), json!(ev_type));
                }
                if let Ok(line) = serde_json::to_string(&Value::Object(obj)) {
                    out.extend_from_slice(format!("data: {line}\n\n").as_bytes());
                }
                continue;
            }

            // Bedrock InvokeModelWithResponseStream only defines `chunk` events; skip unknown types
            // rather than crashing or silently misinterpreting metadata frames (`bedrock.js` L296).
            let ev_type = frame.headers.get(":event-type").map(String::as_str);
            if ev_type != Some("chunk") {
                tracing::warn!(
                    event_type = ?ev_type,
                    "BEDROCK skipped unrecognised EventStream event type"
                );
                continue;
            }

            // A CRC-valid chunk with no payload bytes means the protocol changed or frame is
            // corrupt. Fail explicitly rather than silently dropping content (`bedrock.js` L306-312).
            let Some(b64) = frame
                .payload
                .as_ref()
                .and_then(|p| p.get("bytes").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
            else {
                return self.fail("Bedrock chunk frame carried no payload bytes");
            };

            let decoded = match base64::engine::general_purpose::STANDARD.decode(b64) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return self.fail(format!("Invalid base64 chunk in Bedrock EventStream: {e}"));
                }
            };
            let inner_str = match String::from_utf8(decoded) {
                Ok(s) => s,
                Err(e) => return self.fail(format!("Bedrock chunk was not valid UTF-8 ({e})")),
            };
            let trimmed = inner_str.trim();
            let inner: Value = match serde_json::from_str(trimmed) {
                Ok(v) => v,
                Err(e) => return self.fail(format!("Bedrock chunk was not valid JSON ({e})")),
            };

            if self.wire_format == Format::Claude {
                let Some(inner_type) = inner
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return self.fail("Bedrock chunk decoded to an event with no type");
                };
                if inner_type == "message_stop" {
                    self.saw_terminal_event = true;
                }
                out.extend_from_slice(
                    format!("event: {inner_type}\ndata: {trimmed}\n\n").as_bytes(),
                );
            } else {
                let Some(choices) = inner.get("choices").and_then(Value::as_array) else {
                    return self.fail("Bedrock chunk decoded without a `choices` array");
                };
                if choices.iter().any(|c| {
                    c.get("finish_reason")
                        .and_then(Value::as_str)
                        .is_some_and(|r| !r.is_empty())
                }) {
                    self.saw_terminal_event = true;
                }
                out.extend_from_slice(format!("data: {trimmed}\n\n").as_bytes());
            }
        }
        Ok(out)
    }

    /// Emit terminal marker (or an in-band SSE error event if Bedrock closed before
    /// its terminal event, matching `bedrock.js` L383-395).
    pub fn finish(&mut self) -> Result<Vec<u8>, String> {
        if self.failed {
            return Ok(Vec::new());
        }
        if !self.buf.is_empty() {
            return Err(format!(
                "Truncated AWS EventStream frame ({} trailing bytes)",
                self.buf.len()
            ));
        }
        if self.wire_format == Format::OpenAi {
            if !self.saw_terminal_event {
                let err_frame = json!({
                    "error": {
                        "type": "api_error",
                        "message": "Bedrock stream ended before any choice reported a finish_reason",
                        "code": "api_error"
                    }
                });
                return Ok(format!("data: {err_frame}\n\n").into_bytes());
            }
            Ok(b"data: [DONE]\n\n".to_vec())
        } else if self.wire_format == Format::Kiro {
            Ok(b"data: {\"_eventType\":\"messageStopEvent\"}\n\ndata: [DONE]\n\n".to_vec())
        } else {
            if !self.saw_terminal_event {
                let err_frame = json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "Bedrock stream ended before message_stop"
                    }
                });
                return Ok(format!("event: error\ndata: {err_frame}\n\n").into_bytes());
            }
            Ok(Vec::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn escape_uri_matches_rfc3986() {
        assert_eq!(
            escape_uri("us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            "us.anthropic.claude-sonnet-4-5-20250929-v1%3A0"
        );
        assert_eq!(escape_uri("a!b'c(d)e*f"), "a%21b%27c%28d%29e%2Af");
    }

    #[test]
    fn region_validation_blocks_host_injection() {
        assert!(validate_aws_region("us-east-1").is_ok());
        assert!(validate_aws_region("ap-southeast-3").is_ok());
        assert!(validate_aws_region("evil.com/x").is_err());
        assert!(validate_aws_region("US-EAST-1").is_err());
        assert!(validate_aws_region("").is_err());
    }

    #[test]
    fn sigv4_signs_bedrock_double_encoded_path_deterministically() {
        let mut hdrs = IndexMap::new();
        hdrs.insert("content-type".into(), "application/json".into());
        let dt = Utc.with_ymd_and_hms(2025, 1, 15, 12, 0, 0).unwrap();
        let creds = AwsCredentials {
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            session_token: Some("AQoDYXdzEJr".into()),
        };
        let signed = sign_aws_request(
            "POST",
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.anthropic.claude-3-5-sonnet-20241022-v2%3A0/invoke",
            &hdrs,
            br#"{"anthropic_version":"bedrock-2023-05-31","max_tokens":10,"messages":[]}"#,
            "us-east-1",
            "bedrock",
            &creds,
            true,
            dt,
        )
        .unwrap();
        let auth = signed.get("Authorization").unwrap();
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20250115/us-east-1/bedrock/aws4_request, "));
        assert!(auth.contains("SignedHeaders=content-type;host;x-amz-date;x-amz-security-token, "));
        assert_eq!(
            signed.get("x-amz-date").map(String::as_str),
            Some("20250115T120000Z")
        );
        assert_eq!(
            signed.get("x-amz-security-token").map(String::as_str),
            Some("AQoDYXdzEJr")
        );
    }

    #[test]
    fn eventstream_roundtrip_and_incremental_sse_decode() {
        let mut h = IndexMap::new();
        h.insert(":event-type".into(), "chunk".into());
        h.insert(":message-type".into(), "event".into());
        let ev_json =
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(ev_json.as_bytes());
        let frame = encode_event_frame(&h, Some(&json!({ "bytes": b64 })));

        // Verify direct parse and corruption rejection
        let parsed = parse_event_frame(&frame).unwrap();
        assert_eq!(
            parsed.headers.get(":event-type").map(String::as_str),
            Some("chunk")
        );

        let mut corrupted = frame.clone();
        corrupted[15] ^= 0xff;
        assert!(parse_event_frame(&corrupted).is_err());

        // Feed in tiny 5-byte chunks into incremental decoder
        let mut dec = EventStreamToSseDecoder::new(Format::Claude);
        let mut sse = Vec::new();
        for piece in frame.chunks(5) {
            sse.extend_from_slice(&dec.push(piece).unwrap());
        }
        sse.extend_from_slice(&dec.finish().unwrap());
        let text = String::from_utf8(sse).unwrap();
        assert!(text.contains("event: content_block_delta\n"));
        assert!(text.contains(r#""text":"hi""#));
        // Without message_stop, finish() emits an in-band truncation error event
        assert!(text.contains("Bedrock stream ended before message_stop"));
    }

    #[test]
    fn redact_signed_headers_masks_signature_and_session_token() {
        let mut h = IndexMap::new();
        h.insert(
            "Authorization".into(),
            "AWS4-HMAC-SHA256 Credential=AKIA/20250115/us-east-1/bedrock/aws4_request, SignedHeaders=host, Signature=deadbeef1234".into(),
        );
        h.insert(
            AWS_SECURITY_TOKEN_HEADER.into(),
            "secret-session-tok".into(),
        );
        let r = redact_signed_headers(&h);
        assert!(r["Authorization"].contains("Signature=<redacted>"));
        assert!(!r["Authorization"].contains("deadbeef1234"));
        assert_eq!(r[AWS_SECURITY_TOKEN_HEADER], "<redacted>");
    }

    #[test]
    fn malformed_eventstream_frames_return_explicit_errors_instead_of_skipping() {
        let mut h = IndexMap::new();
        h.insert(":event-type".into(), "chunk".into());
        h.insert(":message-type".into(), "event".into());

        // 1. Corrupt prelude CRC fails immediately on first 12 bytes even if declared length is huge
        let mut bad_prelude = vec![0u8; 12];
        bad_prelude[0..4].copy_from_slice(&(1024u32).to_be_bytes());
        bad_prelude[4..8].copy_from_slice(&(0u32).to_be_bytes());
        bad_prelude[8..12].copy_from_slice(&0xdead_beefu32.to_be_bytes());
        let mut dec = EventStreamToSseDecoder::new(Format::Claude);
        let err = dec.push(&bad_prelude).unwrap_err();
        assert!(err.contains("prelude CRC mismatch"), "got: {err}");

        // 2. Valid prelude CRC with invalid headersLength > totalLength - 16 fails immediately
        let mut bad_bounds = vec![0u8; 12];
        bad_bounds[0..4].copy_from_slice(&(20u32).to_be_bytes());
        bad_bounds[4..8].copy_from_slice(&(10u32).to_be_bytes());
        let crc = crc32(&bad_bounds[0..8]);
        bad_bounds[8..12].copy_from_slice(&crc.to_be_bytes());
        let mut dec_bounds = EventStreamToSseDecoder::new(Format::Claude);
        let err_bounds = dec_bounds.push(&bad_bounds).unwrap_err();
        assert!(
            err_bounds.contains("bounds are invalid"),
            "got: {err_bounds}"
        );

        // 3. Corrupt message CRC fails explicitly
        let ok_b64 =
            base64::engine::general_purpose::STANDARD.encode(br#"{"type":"message_stop"}"#);
        let mut bad_msg_crc = encode_event_frame(&h, Some(&json!({ "bytes": ok_b64 })));
        let last = bad_msg_crc.len() - 1;
        bad_msg_crc[last] ^= 0x01;
        let mut dec_mcrc = EventStreamToSseDecoder::new(Format::Claude);
        let err_mcrc = dec_mcrc.push(&bad_msg_crc).unwrap_err();
        assert!(err_mcrc.contains("message CRC mismatch"), "got: {err_mcrc}");

        // 4. Chunk frame carrying no `bytes` field fails explicitly (not silently skipped)
        let missing_bytes = encode_event_frame(&h, Some(&json!({})));
        let mut dec_nobytes = EventStreamToSseDecoder::new(Format::Claude);
        let err_nobytes = dec_nobytes.push(&missing_bytes).unwrap_err();
        assert!(
            err_nobytes.contains("no payload bytes"),
            "got: {err_nobytes}"
        );

        // 5. Chunk frame with non-JSON decoded payload fails explicitly
        let non_json = base64::engine::general_purpose::STANDARD.encode(b"not-json-at-all");
        let bad_json_frame = encode_event_frame(&h, Some(&json!({ "bytes": non_json })));
        let mut dec_json = EventStreamToSseDecoder::new(Format::Claude);
        let err_json = dec_json.push(&bad_json_frame).unwrap_err();
        assert!(err_json.contains("not valid JSON"), "got: {err_json}");

        // 6. Claude wire chunk missing `type` fails explicitly
        let no_type = base64::engine::general_purpose::STANDARD.encode(br#"{"foo":"bar"}"#);
        let no_type_frame = encode_event_frame(&h, Some(&json!({ "bytes": no_type })));
        let mut dec_notype = EventStreamToSseDecoder::new(Format::Claude);
        let err_notype = dec_notype.push(&no_type_frame).unwrap_err();
        assert!(err_notype.contains("no type"), "got: {err_notype}");

        // 7. OpenAI wire chunk missing `choices` array fails explicitly
        let no_choices = base64::engine::general_purpose::STANDARD.encode(br#"{"id":"1"}"#);
        let no_choices_frame = encode_event_frame(&h, Some(&json!({ "bytes": no_choices })));
        let mut dec_oai = EventStreamToSseDecoder::new(Format::OpenAi);
        let err_oai = dec_oai.push(&no_choices_frame).unwrap_err();
        assert!(err_oai.contains("choices"), "got: {err_oai}");
    }
}

//! SSRF-safe remote image pre-fetching into inline base64 data URIs
//! (reference: `open-sse/translator/concerns/prefetch.js`, `concerns/image.js`).

use crate::executor::HttpClients;
use crate::formats::Format;
use crate::translator::concerns::encode_data_uri;
use base64::Engine;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::time::Duration;

const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024; // 20 MiB cap

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64 // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
        }
    }
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Download a remote `http(s)://` image with SSRF guard + magic-byte validation, returning `(mime, base64)`.
pub async fn fetch_image_as_base64(
    clients: &HttpClients,
    raw_url: &str,
) -> Option<(String, String)> {
    let parsed = url::Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let port = parsed.port_or_known_default().unwrap_or(443);

    // Resolve DNS and block private/loopback/link-local addresses (SSRF protection)
    let addrs = tokio::net::lookup_host((host, port)).await.ok()?;
    let mut has_public = false;
    for addr in addrs {
        if is_private_ip(addr.ip()) {
            return None;
        }
        has_public = true;
    }
    if !has_public {
        return None;
    }

    let client = clients.client_for(raw_url, None).ok()?;
    let resp = tokio::time::timeout(
        Duration::from_secs(15),
        client.get(raw_url).header("Accept", "image/*").send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    if resp
        .content_length()
        .is_some_and(|len| len as usize > MAX_IMAGE_BYTES)
    {
        return None;
    }
    let header_mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|ct| ct.split(';').next())
        .map(str::trim)
        .filter(|ct| ct.starts_with("image/"))
        .map(str::to_string);

    let bytes = tokio::time::timeout(Duration::from_secs(20), resp.bytes())
        .await
        .ok()?
        .ok()?;
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return None;
    }
    let mime = sniff_image_mime(&bytes)
        .map(str::to_string)
        .or(header_mime)?;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some((mime, b64))
}

/// True when `target_format` requires inline base64 images rather than remote URLs.
pub fn target_needs_inline_images(target_format: Format) -> bool {
    matches!(
        target_format,
        Format::Claude
            | Format::Gemini
            | Format::GeminiCli
            | Format::Antigravity
            | Format::Vertex
            | Format::Kiro
            | Format::Cursor
            | Format::Ollama
            | Format::CommandCode
    )
}

/// Convert any remote `http(s)://` image URLs in an OpenAI/Claude/Responses body into `data:` URIs.
pub async fn prefetch_remote_images(
    clients: &HttpClients,
    body: &mut Value,
    target_format: Format,
) {
    if !target_needs_inline_images(target_format) {
        return;
    }

    // OpenAI `messages[].content[].image_url.url`
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in msgs {
            let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                if btype == "image_url" {
                    let remote_url = block
                        .get("image_url")
                        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
                        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                        .map(str::to_string);
                    if let Some(u) = remote_url {
                        if let Some((mime, b64)) = fetch_image_as_base64(clients, &u).await {
                            let uri = encode_data_uri(&mime, &b64);
                            if block.get("image_url").is_some_and(Value::is_object) {
                                if let Some(iu) =
                                    block.get_mut("image_url").and_then(Value::as_object_mut)
                                {
                                    iu.insert("url".into(), json!(uri));
                                }
                            } else if let Some(obj) = block.as_object_mut() {
                                obj.insert("image_url".into(), json!({ "url": uri }));
                            }
                        }
                    }
                } else if btype == "image" {
                    let remote_url = block
                        .get("source")
                        .filter(|s| s.get("type").and_then(Value::as_str) == Some("url"))
                        .and_then(|s| s.get("url").and_then(Value::as_str))
                        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
                        .map(str::to_string);
                    if let Some(u) = remote_url {
                        if let Some((mime, b64)) = fetch_image_as_base64(clients, &u).await {
                            if let Some(obj) = block.as_object_mut() {
                                obj.insert(
                                    "source".into(),
                                    json!({
                                        "type": "base64",
                                        "media_type": mime,
                                        "data": b64,
                                    }),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

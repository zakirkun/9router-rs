//! SSRF-safe remote image pre-fetching into inline base64 data URIs
//! (reference: `open-sse/translator/concerns/prefetch.js`, `concerns/image.js`).

use crate::executor::HttpClients;
use crate::formats::Format;
use crate::translator::concerns::encode_data_uri;
use base64::Engine;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::time::Duration;

const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024; // 10 MiB cap (open-sse/config/mediaConfig.js)
const FETCH_TIMEOUT_SECS: u64 = 10;

const BLOCKED_HOSTS: &[&str] = &[
    "localhost",
    "127.0.0.1",
    "0.0.0.0",
    "::1",
    "169.254.169.254",
    "metadata.google.internal",
];

fn is_blocked_host(host: &str) -> bool {
    let trimmed = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if trimmed.is_empty()
        || BLOCKED_HOSTS.contains(&trimmed.as_str())
        || trimmed.ends_with(".localhost")
    {
        return true;
    }
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return is_private_ip(ip);
    }
    false
}

fn is_private_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.octets()[0] == 0
                || (v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 64) // CGNAT 100.64.0.0/10
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_private_ip(IpAddr::V4(v4)))
        }
    }
}

fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]) {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF8") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.starts_with(b"BM") {
        Some("image/bmp")
    } else {
        None
    }
}

fn is_remote_http_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Download a remote `http(s)://` image with SSRF guard + no-redirect + magic-byte validation,
/// returning `(mime, base64)`.
pub async fn fetch_image_as_base64(
    clients: &HttpClients,
    raw_url: &str,
) -> Option<(String, String)> {
    if !is_remote_http_url(raw_url) {
        return None;
    }
    let parsed = url::Url::parse(raw_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    if is_blocked_host(host) {
        return None;
    }
    let port = parsed.port_or_known_default().unwrap_or(443);

    // Resolve DNS and block private/loopback/link-local addresses (SSRF protection).
    // Rejects if ANY resolved record is private/reserved (defeats multi-A rebinding tricks).
    let lookup_host = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = tokio::net::lookup_host((lookup_host, port)).await.ok()?;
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

    // Never follow HTTP 30x redirects (SSRF redirect bypass prevention).
    let client = clients.no_redirect_client_for(raw_url, None).ok()?;
    let mut resp = tokio::time::timeout(
        Duration::from_secs(FETCH_TIMEOUT_SECS),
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

    // Stream-read with a hard byte cap to avoid loading huge payloads into memory.
    let mut bytes = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(FETCH_TIMEOUT_SECS * 2);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let chunk = tokio::time::timeout(remaining, resp.chunk())
            .await
            .ok()?
            .ok()?;
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return None;
    }

    // Strictly verify magic bytes; never fall back to untrusted HTTP Content-Type headers.
    let mime = sniff_image_mime(&bytes)?.to_string();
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
            | Format::OpenAiResponses
    )
}

async fn rewrite_image_url_block<F, Fut>(block: &mut Value, fetch: &F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<(String, String)>>,
{
    let remote_url = block
        .get("image_url")
        .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)))
        .filter(|u| is_remote_http_url(u))
        .map(str::to_string);
    if let Some(u) = remote_url {
        if let Some((mime, b64)) = fetch(u).await {
            let uri = encode_data_uri(&mime, &b64);
            if block.get("image_url").is_some_and(Value::is_object) {
                if let Some(iu) = block.get_mut("image_url").and_then(Value::as_object_mut) {
                    iu.insert("url".into(), json!(uri));
                }
            } else if let Some(obj) = block.as_object_mut() {
                if obj.get("type").and_then(Value::as_str) == Some("input_image") {
                    obj.insert("image_url".into(), json!(uri));
                } else {
                    obj.insert("image_url".into(), json!({ "url": uri }));
                }
            }
        }
    }
}

async fn rewrite_gemini_contents<F, Fut>(contents: &mut [Value], fetch: &F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<(String, String)>>,
{
    for content in contents {
        let Some(parts) = content.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts {
            let remote_url = part
                .get("fileData")
                .and_then(|fd| fd.get("fileUri"))
                .and_then(Value::as_str)
                .filter(|u| is_remote_http_url(u))
                .map(str::to_string);
            if let Some(u) = remote_url {
                if let Some((mime, b64)) = fetch(u).await {
                    if let Some(obj) = part.as_object_mut() {
                        obj.remove("fileData");
                        obj.insert(
                            "inlineData".into(),
                            json!({
                                "mimeType": mime,
                                "data": b64,
                            }),
                        );
                    }
                }
            }
        }
    }
}

async fn prefetch_remote_images_with<F, Fut>(body: &mut Value, fetch: F)
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Option<(String, String)>>,
{
    // OpenAI / Claude `messages[].content[]`
    if let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in msgs {
            let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                if btype == "image_url" || btype == "input_image" {
                    rewrite_image_url_block(block, &fetch).await;
                } else if btype == "image" {
                    let remote_url = block
                        .get("source")
                        .filter(|s| s.get("type").and_then(Value::as_str) == Some("url"))
                        .and_then(|s| s.get("url").and_then(Value::as_str))
                        .filter(|u| is_remote_http_url(u))
                        .map(str::to_string);
                    if let Some(u) = remote_url {
                        if let Some((mime, b64)) = fetch(u).await {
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

    // OpenAI Responses `input[]` (`input_image` top-level items or nested in `content[]`)
    if let Some(input) = body.get_mut("input").and_then(Value::as_array_mut) {
        for item in input {
            let itype = item.get("type").and_then(Value::as_str).unwrap_or("");
            if itype == "input_image" || itype == "image_url" {
                rewrite_image_url_block(item, &fetch).await;
            }
            if let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks {
                    let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                    if btype == "input_image" || btype == "image_url" {
                        rewrite_image_url_block(block, &fetch).await;
                    }
                }
            }
        }
    }

    // Gemini / GeminiCli / Vertex `contents[].parts[].fileData.fileUri`
    if let Some(contents) = body.get_mut("contents").and_then(Value::as_array_mut) {
        rewrite_gemini_contents(contents, &fetch).await;
    }

    // Antigravity `request.contents[].parts[].fileData.fileUri`
    if let Some(contents) = body
        .get_mut("request")
        .and_then(|r| r.get_mut("contents"))
        .and_then(Value::as_array_mut)
    {
        rewrite_gemini_contents(contents, &fetch).await;
    }
}

/// Convert any remote `http(s)://` image URLs in an OpenAI/Claude/Responses/Gemini/Antigravity
/// body into inline base64 data.
pub async fn prefetch_remote_images(
    clients: &HttpClients,
    body: &mut Value,
    target_format: Format,
) {
    if !target_needs_inline_images(target_format) {
        return;
    }
    prefetch_remote_images_with(body, |url| async move {
        fetch_image_as_base64(clients, &url).await
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_magic_bytes_strict_rejects_non_images() {
        assert_eq!(
            sniff_image_mime(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(&[0xff, 0xd8, 0xff, 0xe0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime(b"GIF89a..."), Some("image/gif"));
        assert_eq!(
            sniff_image_mime(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime(b"RIFF\x00\x00\x00\x00AVI "), None);
        assert_eq!(sniff_image_mime(b"BM\x00\x00"), Some("image/bmp"));
        // HTML / JSON / SVG disguised payloads must be rejected
        assert_eq!(sniff_image_mime(b"<html><body>secret</body></html>"), None);
        assert_eq!(
            sniff_image_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
        assert_eq!(sniff_image_mime(b"{\"secret\":true}"), None);
    }

    #[test]
    fn ssrf_blocks_private_ips_and_metadata_hosts() {
        assert!(is_blocked_host("localhost"));
        assert!(is_blocked_host("foo.localhost"));
        assert!(is_blocked_host("127.0.0.1"));
        assert!(is_blocked_host("169.254.169.254"));
        assert!(is_blocked_host("metadata.google.internal"));
        assert!(is_blocked_host("[::1]"));
        assert!(is_blocked_host("10.0.0.1"));
        assert!(is_blocked_host("100.64.0.1"));
        assert!(!is_blocked_host("example.com"));
        assert!(is_private_ip("::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_private_ip("::ffff:169.254.169.254".parse().unwrap()));
        assert!(!is_private_ip("93.184.216.34".parse().unwrap()));
    }

    #[tokio::test]
    async fn prefetch_traverses_responses_gemini_and_antigravity() {
        let fake_fetch =
            |_url: String| async { Some(("image/png".to_string(), "QUJD".to_string())) };

        // OpenAI Responses API `input[].content[].input_image`
        let mut responses_body = json!({
            "input": [
                {
                    "type": "message",
                    "role": "user",
                    "content": [
                        { "type": "input_image", "image_url": "https://cdn.example.com/a.png" }
                    ]
                },
                { "type": "input_image", "image_url": { "url": "https://cdn.example.com/b.png" } }
            ]
        });
        prefetch_remote_images_with(&mut responses_body, fake_fetch).await;
        assert_eq!(
            responses_body["input"][0]["content"][0]["image_url"],
            "data:image/png;base64,QUJD"
        );
        assert_eq!(
            responses_body["input"][1]["image_url"]["url"],
            "data:image/png;base64,QUJD"
        );

        // Gemini `contents[].parts[].fileData.fileUri`
        let mut gemini_body = json!({
            "contents": [{
                "role": "user",
                "parts": [{ "fileData": { "fileUri": "https://cdn.example.com/g.png", "mimeType": "image/png" } }]
            }]
        });
        prefetch_remote_images_with(&mut gemini_body, fake_fetch).await;
        assert!(gemini_body["contents"][0]["parts"][0]
            .get("fileData")
            .is_none());
        assert_eq!(
            gemini_body["contents"][0]["parts"][0]["inlineData"],
            json!({ "mimeType": "image/png", "data": "QUJD" })
        );

        // Antigravity `request.contents[].parts[].fileData.fileUri`
        let mut ag_body = json!({
            "request": {
                "contents": [{
                    "role": "user",
                    "parts": [{ "fileData": { "fileUri": "https://cdn.example.com/ag.png" } }]
                }]
            }
        });
        prefetch_remote_images_with(&mut ag_body, fake_fetch).await;
        assert!(ag_body["request"]["contents"][0]["parts"][0]
            .get("fileData")
            .is_none());
        assert_eq!(
            ag_body["request"]["contents"][0]["parts"][0]["inlineData"],
            json!({ "mimeType": "image/png", "data": "QUJD" })
        );
    }
}

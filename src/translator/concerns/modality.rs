//! Strip multimodal content blocks a target model does not support, BEFORE translation
//! (reference: `open-sse/translator/concerns/modality.js`).

use crate::formats::Format;
use crate::registry::capabilities::Capabilities;
use serde_json::{json, Value};
use std::collections::HashSet;

fn placeholder(cap: &str, is_last: bool) -> &'static str {
    match (cap, is_last) {
        ("vision", true) => "[image omitted: model has no vision support]",
        ("audioInput", true) => "[audio omitted: model has no audio support]",
        ("pdf", true) => "[file omitted: model has no document support]",
        ("vision", false) => "[Previous image omitted from context.]",
        ("audioInput", false) => "[Previous audio omitted from context.]",
        ("pdf", false) => "[Previous file omitted from context.]",
        _ => "[media omitted]",
    }
}

fn cap_supported(caps: &Capabilities, cap: &str) -> bool {
    match cap {
        "vision" => caps.vision,
        "audioInput" => caps.audio_input,
        "pdf" => caps.pdf,
        _ => true,
    }
}

fn cap_for_mime(mime: Option<&str>) -> Option<&'static str> {
    let m = mime?;
    if m.starts_with("image/") {
        Some("vision")
    } else if m.starts_with("audio/") {
        Some("audioInput")
    } else if m == "application/pdf" {
        Some("pdf")
    } else {
        None
    }
}

fn cap_for_openai_block(block: &Value) -> Option<&'static str> {
    match block.get("type").and_then(Value::as_str)? {
        "image_url" | "image" => Some("vision"),
        "input_audio" | "audio_url" => Some("audioInput"),
        "file" => Some("pdf"),
        _ => None,
    }
}

fn cap_for_claude_block(block: &Value) -> Option<&'static str> {
    match block.get("type").and_then(Value::as_str)? {
        "image" => Some("vision"),
        "document" => Some("pdf"),
        _ => None,
    }
}

fn strip_openai(body: &mut Value, caps: &Capabilities) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let last_idx = msgs.len().saturating_sub(1);
    for (idx, msg) in msgs.iter_mut().enumerate() {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if !caps.vision {
            obj.remove("images");
            for key in ["experimental_attachments", "attachments"] {
                if let Some(arr) = obj.get_mut(key).and_then(Value::as_array_mut) {
                    arr.retain(|a| {
                        let is_img_ct = a
                            .get("contentType")
                            .and_then(Value::as_str)
                            .is_some_and(|ct| ct.starts_with("image/"));
                        let is_img_url = a
                            .get("url")
                            .and_then(Value::as_str)
                            .is_some_and(|u| u.starts_with("data:image/"));
                        !(is_img_ct || is_img_url)
                    });
                }
            }
        }
        let Some(blocks) = obj.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut removed: HashSet<&'static str> = HashSet::new();
        blocks.retain(|b| {
            if let Some(cap) = cap_for_openai_block(b) {
                if !cap_supported(caps, cap) {
                    removed.insert(cap);
                    return false;
                }
            }
            true
        });
        let is_last = idx == last_idx;
        for cap in removed {
            blocks.push(json!({ "type": "text", "text": placeholder(cap, is_last) }));
        }
    }
}

fn strip_claude(body: &mut Value, caps: &Capabilities) {
    let Some(msgs) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };
    let last_idx = msgs.len().saturating_sub(1);
    for (idx, msg) in msgs.iter_mut().enumerate() {
        let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut removed: HashSet<&'static str> = HashSet::new();
        blocks.retain(|b| {
            if let Some(cap) = cap_for_claude_block(b) {
                if !cap_supported(caps, cap) {
                    removed.insert(cap);
                    return false;
                }
            }
            true
        });
        let is_last = idx == last_idx;
        for cap in removed {
            blocks.push(json!({ "type": "text", "text": placeholder(cap, is_last) }));
        }
    }
}

fn strip_responses(body: &mut Value, caps: &Capabilities) {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return;
    };
    let last_idx = items.len().saturating_sub(1);
    for (idx, item) in items.iter_mut().enumerate() {
        let Some(blocks) = item.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut removed: HashSet<&'static str> = HashSet::new();
        blocks.retain(|b| {
            let cap = match b.get("type").and_then(Value::as_str) {
                Some("input_image") => Some("vision"),
                Some("input_file") => Some("pdf"),
                _ => None,
            };
            if let Some(c) = cap {
                if !cap_supported(caps, c) {
                    removed.insert(c);
                    return false;
                }
            }
            true
        });
        let is_last = idx == last_idx;
        for cap in removed {
            blocks.push(json!({ "type": "input_text", "text": placeholder(cap, is_last) }));
        }
    }
}

fn strip_gemini_contents(contents: Option<&mut Vec<Value>>, caps: &Capabilities) {
    let Some(contents) = contents else { return };
    let last_idx = contents.len().saturating_sub(1);
    for (idx, c) in contents.iter_mut().enumerate() {
        let Some(parts) = c.get_mut("parts").and_then(Value::as_array_mut) else {
            continue;
        };
        let mut removed: HashSet<&'static str> = HashSet::new();
        parts.retain(|p| {
            let mime = p
                .get("inlineData")
                .and_then(|d| d.get("mimeType"))
                .or_else(|| p.get("fileData").and_then(|d| d.get("mimeType")))
                .and_then(Value::as_str);
            if let Some(cap) = cap_for_mime(mime) {
                if !cap_supported(caps, cap) {
                    removed.insert(cap);
                    return false;
                }
            }
            true
        });
        let is_last = idx == last_idx;
        for cap in removed {
            parts.push(json!({ "text": placeholder(cap, is_last) }));
        }
    }
}

/// Remove media blocks the target model cannot read in-place on the source-format body.
pub fn strip_unsupported_modalities(
    body: &mut Value,
    source_format: Format,
    caps: &Capabilities,
) -> bool {
    if caps.vision && caps.audio_input && caps.pdf {
        return false;
    }
    match source_format {
        Format::Claude => strip_claude(body, caps),
        Format::OpenAiResponses | Format::OpenAiResponse | Format::Codex => {
            strip_responses(body, caps)
        }
        Format::Gemini | Format::GeminiCli | Format::Vertex => {
            strip_gemini_contents(body.get_mut("contents").and_then(Value::as_array_mut), caps);
        }
        Format::Antigravity => {
            let contents = body
                .get_mut("request")
                .and_then(|r| r.get_mut("contents"))
                .and_then(Value::as_array_mut);
            strip_gemini_contents(contents, caps);
        }
        _ => strip_openai(body, caps),
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::capabilities::default_capabilities;

    #[test]
    fn strips_images_for_non_vision_model_with_placeholder() {
        let mut body = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "describe this" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAA" } }
                    ]
                }
            ]
        });
        let mut caps = default_capabilities();
        caps.vision = false;
        assert!(strip_unsupported_modalities(
            &mut body,
            Format::OpenAi,
            &caps
        ));
        let blocks = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[1]["type"], json!("text"));
        assert!(blocks[1]["text"]
            .as_str()
            .unwrap()
            .contains("no vision support"));
    }
}

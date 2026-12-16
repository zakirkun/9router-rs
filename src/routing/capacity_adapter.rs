//! Capacity Adapter: capability detection, capability-aware model reordering,
//! multimodal fallback pool injection, and context-window history trimming
//! (reference: `open-sse/services/capacityAdapter.js`, `open-sse/services/combo.js`).

use crate::db::Settings;
use crate::registry;
use crate::registry::capabilities::get_capabilities_for_model;
use serde_json::{json, Value};
use std::collections::HashSet;

pub const DEFAULT_ADAPTER_MODEL: &str = "oc/mimo-v2.6-flash-free";
const LEGACY_ADAPTER_MODEL: &str = "oc/mimo-v2.5-free";
const HEAD_KEEP_TURNS: usize = 6;
const CONTEXT_BUDGET_RATIO: f64 = 0.80;
const CHARS_PER_TOKEN: usize = 4;

/// Hard input modalities: missing one drops request data and requires a capable model.
pub fn is_hard_capability(cap: &str) -> bool {
    matches!(cap, "vision" | "pdf" | "audioInput" | "videoInput")
}

/// Trailing run of items after the last assistant/model turn (= current user turn).
fn trailing_user_items(arr: &[Value]) -> &[Value] {
    if arr.is_empty() {
        return &[];
    }
    let mut i = arr.len();
    while i > 0 {
        let role = arr[i - 1].get("role").and_then(Value::as_str);
        if matches!(role, Some("assistant" | "model")) {
            break;
        }
        i -= 1;
    }
    &arr[i..]
}

fn add_by_mime(mime: &str, out: &mut HashSet<String>) {
    let lower = mime.trim().to_ascii_lowercase();
    if lower.starts_with("image/") {
        out.insert("vision".into());
    } else if lower == "application/pdf" {
        out.insert("pdf".into());
    } else if lower.starts_with("audio/") {
        out.insert("audioInput".into());
    } else if lower.starts_with("video/") {
        out.insert("videoInput".into());
    }
}

fn extract_data_uri_mime(s: &str) -> Option<&str> {
    let rest = s.strip_prefix("data:")?;
    let end = rest.find([';', ','])?;
    let mime = &rest[..end];
    if mime.is_empty() {
        None
    } else {
        Some(mime)
    }
}

fn scan_block(b: &Value, out: &mut HashSet<String>) {
    let Some(obj) = b.as_object() else {
        return;
    };
    let btype = obj.get("type").and_then(Value::as_str).unwrap_or("");
    match btype {
        "image_url" | "image" | "input_image" => {
            out.insert("vision".into());
        }
        "input_audio" | "audio_url" | "audio" => {
            out.insert("audioInput".into());
        }
        "input_video" | "video_url" | "video" => {
            out.insert("videoInput".into());
        }
        "file" | "document" | "input_file" => {
            let mime = obj
                .get("input_audio")
                .and_then(|v| v.get("format"))
                .and_then(Value::as_str)
                .map(|fmt| format!("audio/{fmt}"))
                .or_else(|| {
                    obj.get("file")
                        .and_then(|v| v.get("file_data"))
                        .and_then(Value::as_str)
                        .and_then(extract_data_uri_mime)
                        .map(str::to_string)
                })
                .or_else(|| {
                    obj.get("source")
                        .and_then(|v| v.get("media_type"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .or_else(|| {
                    obj.get("source")
                        .and_then(|v| v.get("data"))
                        .and_then(Value::as_str)
                        .and_then(extract_data_uri_mime)
                        .map(str::to_string)
                });
            if let Some(m) = mime {
                add_by_mime(&m, out);
            } else {
                out.insert("pdf".into());
            }
        }
        _ => {}
    }

    if let Some(mime) = obj
        .get("inlineData")
        .and_then(|v| v.get("mimeType"))
        .or_else(|| obj.get("fileData").and_then(|v| v.get("mimeType")))
        .and_then(Value::as_str)
    {
        add_by_mime(mime, out);
    }
}

fn scan_content(content: Option<&Value>, out: &mut HashSet<String>) {
    if let Some(Value::Array(arr)) = content {
        for b in arr {
            scan_block(b, out);
        }
    }
}

fn scan_message(m: &Value, out: &mut HashSet<String>) {
    let Some(obj) = m.as_object() else {
        return;
    };
    if obj
        .get("images")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        out.insert("vision".into());
    }
    if let Some(atts) = obj
        .get("experimental_attachments")
        .or_else(|| obj.get("attachments"))
        .and_then(Value::as_array)
    {
        for att in atts {
            let mime = att
                .get("contentType")
                .or_else(|| att.get("mediaType"))
                .and_then(Value::as_str)
                .or_else(|| {
                    att.get("url")
                        .and_then(Value::as_str)
                        .and_then(extract_data_uri_mime)
                });
            if let Some(m) = mime {
                add_by_mime(m, out);
            } else if att.get("url").is_some() || att.get("data").is_some() {
                out.insert("vision".into());
            }
        }
    }
    if obj.get("image_url").is_some() || obj.get("image").is_some() {
        out.insert("vision".into());
    }
    if obj.get("audio_url").is_some() || obj.get("audio").is_some() {
        out.insert("audioInput".into());
    }
    scan_content(obj.get("content"), out);
    if let Some(s) = obj.get("content").and_then(Value::as_str) {
        if s.contains("data:image/") {
            out.insert("vision".into());
        } else if s.contains("data:audio/") {
            out.insert("audioInput".into());
        } else if s.contains("data:application/pdf") {
            out.insert("pdf".into());
        }
    }
}

/// Detect required hard capabilities (`vision`, `pdf`, `audioInput`, `videoInput`)
/// from the trailing user turn of `body` (`detectRequiredCapabilities`).
pub fn detect_required_capabilities(body: &Value) -> HashSet<String> {
    let mut required = HashSet::new();
    let Some(obj) = body.as_object() else {
        return required;
    };
    if let Some(Value::Array(msgs)) = obj.get("messages") {
        for m in trailing_user_items(msgs) {
            scan_message(m, &mut required);
        }
    }
    if let Some(Value::Array(inputs)) = obj.get("input") {
        for it in trailing_user_items(inputs) {
            scan_content(it.get("content"), &mut required);
        }
    }
    let contents = obj
        .get("contents")
        .or_else(|| obj.get("request").and_then(|r| r.get("contents")));
    if let Some(Value::Array(arr)) = contents {
        for c in trailing_user_items(arr) {
            scan_content(c.get("parts"), &mut required);
        }
    }
    required
}

fn split_provider_model(model_str: &str) -> (String, &str) {
    match model_str.split_once('/') {
        Some((p, m)) => (registry::resolve_provider_alias(p), m),
        None => (String::new(), model_str),
    }
}

fn model_has_capability(model_str: &str, cap: &str) -> bool {
    let (provider, model) = split_provider_model(model_str);
    let caps = get_capabilities_for_model(&provider, model);
    match cap {
        "vision" => caps.vision,
        "pdf" => caps.pdf,
        "audioInput" => caps.audio_input,
        "videoInput" => caps.video_input,
        "tools" => caps.tools,
        "reasoning" => caps.reasoning,
        _ => false,
    }
}

/// Reorder combo models so models satisfying all hard (and soft) capabilities float first.
/// Stable sort; never drops a model (`reorderByCapabilities`).
pub fn reorder_by_capabilities(models: &[String], required: &HashSet<String>) -> Vec<String> {
    if required.is_empty() || models.len() <= 1 {
        return models.to_vec();
    }
    let hard: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|c| is_hard_capability(c))
        .collect();
    let soft: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|c| !is_hard_capability(c))
        .collect();

    let tier_of = |m: &str| -> u8 {
        if !hard.iter().all(|c| model_has_capability(m, c)) {
            return 2;
        }
        if soft.iter().all(|c| model_has_capability(m, c)) {
            0
        } else {
            1
        }
    };

    let mut indexed: Vec<(u8, usize, &String)> = models
        .iter()
        .enumerate()
        .map(|(i, m)| (tier_of(m), i, m))
        .collect();
    indexed.sort_by_key(|(t, i, _)| (*t, *i));
    indexed.into_iter().map(|(_, _, m)| m.clone()).collect()
}

/// Parsed `settings.capacityAdapter` configuration.
#[derive(Debug, Clone)]
pub struct CapacityAdapterConfig {
    pub enabled: bool,
    pub strategy: String,
    pub vision: Vec<String>,
    pub pdf: Vec<String>,
    pub audio_input: Vec<String>,
    pub video_input: Vec<String>,
}

fn migrate_model_list(val: Option<&Value>, default_model: &str) -> Vec<String> {
    match val.and_then(Value::as_array) {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s == LEGACY_ADAPTER_MODEL {
                    DEFAULT_ADAPTER_MODEL.to_string()
                } else {
                    s.to_string()
                }
            })
            .collect(),
        None => vec![default_model.to_string()],
    }
}

/// Parse `settings.capacityAdapter` with defaults matching `capacityAdapter.js`.
pub fn get_capacity_adapter_config(settings: &Settings) -> CapacityAdapterConfig {
    let raw = settings.get("capacityAdapter").and_then(Value::as_object);
    let enabled = raw
        .and_then(|o| o.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let strategy = raw
        .and_then(|o| o.get("strategy"))
        .and_then(Value::as_str)
        .unwrap_or("fallback")
        .to_string();
    CapacityAdapterConfig {
        enabled,
        strategy,
        vision: migrate_model_list(raw.and_then(|o| o.get("vision")), DEFAULT_ADAPTER_MODEL),
        pdf: migrate_model_list(raw.and_then(|o| o.get("pdf")), DEFAULT_ADAPTER_MODEL),
        audio_input: migrate_model_list(
            raw.and_then(|o| o.get("audioInput")),
            DEFAULT_ADAPTER_MODEL,
        ),
        video_input: migrate_model_list(
            raw.and_then(|o| o.get("videoInput")),
            DEFAULT_ADAPTER_MODEL,
        ),
    }
}

/// Augment `models` with capacity-adapter pool entries when NONE of `models` satisfy
/// all required hard capabilities. Returns `(augmented_models, added_adapter_models)`.
pub fn augment_models_with_capacity_adapter(
    models: &[String],
    required: &HashSet<String>,
    settings: &Settings,
) -> (Vec<String>, Vec<String>) {
    let cfg = get_capacity_adapter_config(settings);
    if !cfg.enabled || required.is_empty() {
        return (models.to_vec(), Vec::new());
    }
    let hard: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|c| is_hard_capability(c))
        .collect();
    if hard.is_empty() {
        return (models.to_vec(), Vec::new());
    }
    let any_capable = models
        .iter()
        .any(|m| hard.iter().all(|c| model_has_capability(m, c)));
    if any_capable {
        return (models.to_vec(), Vec::new());
    }

    let mut candidates: Vec<String> = Vec::new();
    for cap in &hard {
        let pool = match *cap {
            "vision" => &cfg.vision,
            "pdf" => &cfg.pdf,
            "audioInput" => &cfg.audio_input,
            "videoInput" => &cfg.video_input,
            _ => continue,
        };
        for m in pool {
            if !candidates.contains(m) && !models.contains(m) {
                candidates.push(m.clone());
            }
        }
    }
    if candidates.is_empty() {
        return (models.to_vec(), Vec::new());
    }

    let mut augmented = candidates.clone();
    augmented.extend(models.iter().cloned());
    (augmented, candidates)
}

fn value_char_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.len(),
        Value::Array(arr) => arr.iter().map(value_char_len).sum(),
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str) {
                t.len()
            } else {
                serde_json::to_string(v).map(|s| s.len()).unwrap_or(0)
            }
        }
        _ => 0,
    }
}

/// Trim middle conversation turns when routing to a smaller capacity-adapter model
/// (`stripHistoryForContext`). Preserves system messages, up to 6 head turns, and the trailing user turn.
pub fn strip_history_for_context(body: Value, context_window: Option<u64>) -> Value {
    let Some(ctx_tokens) = context_window.filter(|&c| c > 0) else {
        return body;
    };
    let budget_chars = ((ctx_tokens as f64) * CONTEXT_BUDGET_RATIO) as usize * CHARS_PER_TOKEN;

    let key = if body.get("messages").and_then(Value::as_array).is_some() {
        "messages"
    } else if body.get("input").and_then(Value::as_array).is_some() {
        "input"
    } else if body.get("contents").and_then(Value::as_array).is_some() {
        "contents"
    } else {
        return body;
    };

    let Some(items) = body.get(key).and_then(Value::as_array) else {
        return body;
    };
    if items.len() <= 2 {
        return body;
    }

    let mut system_msgs: Vec<Value> = Vec::new();
    let mut non_system: Vec<Value> = Vec::new();
    for item in items {
        let role = item.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" || role == "developer" {
            system_msgs.push(item.clone());
        } else {
            non_system.push(item.clone());
        }
    }

    let tail_len = trailing_user_items(&non_system).len().max(1);
    let split_at = non_system.len().saturating_sub(tail_len);
    let older = &non_system[..split_at];
    let tail = &non_system[split_at..];

    let msg_len = |m: &Value| -> usize {
        m.get("content")
            .or_else(|| m.get("parts"))
            .map(value_char_len)
            .unwrap_or(0)
    };

    let mut total: usize =
        system_msgs.iter().map(msg_len).sum::<usize>() + tail.iter().map(msg_len).sum::<usize>();
    let full_total = total + older.iter().map(msg_len).sum::<usize>();
    if full_total <= budget_chars {
        return body;
    }

    let head_keep = older.len().min(HEAD_KEEP_TURNS);
    let mut head: Vec<Value> = older[..head_keep].to_vec();
    total += head.iter().map(msg_len).sum::<usize>();

    while total > budget_chars && !head.is_empty() {
        if let Some(dropped) = head.pop() {
            total = total.saturating_sub(msg_len(&dropped));
        }
    }

    if head.len() == older.len() {
        return body;
    }
    let mut next_arr = Vec::with_capacity(system_msgs.len() + head.len() + tail.len());
    next_arr.extend(system_msgs);
    next_arr.extend(head);
    next_arr.extend_from_slice(tail);

    let mut next_body = body;
    if let Some(obj) = next_body.as_object_mut() {
        obj.insert(key.to_string(), json!(next_arr));
    }
    next_body
}

/// Apply context stripping if `model_str` belongs to `adapter_models`.
pub fn maybe_strip_for_adapter(body: Value, model_str: &str, adapter_models: &[String]) -> Value {
    if !adapter_models.iter().any(|m| m == model_str) {
        return body;
    }
    let (provider, model) = split_provider_model(model_str);
    let caps = get_capabilities_for_model(&provider, model);
    strip_history_for_context(
        body,
        caps.context_length.and_then(|v| u64::try_from(v).ok()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    #[test]
    fn detects_trailing_turn_modalities_only() {
        let body = json!({
            "messages": [
                { "role": "user", "content": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,abc" } }] },
                { "role": "assistant", "content": "I see a cat" },
                { "role": "user", "content": "Now summarize in plain text" }
            ]
        });
        assert!(detect_required_capabilities(&body).is_empty());

        let body2 = json!({
            "messages": [
                { "role": "user", "content": [
                    { "type": "image_url", "image_url": { "url": "https://example.com/a.png" } },
                    { "type": "file", "source": { "media_type": "application/pdf" } }
                ]}
            ]
        });
        let caps = detect_required_capabilities(&body2);
        assert!(caps.contains("vision"));
        assert!(caps.contains("pdf"));
    }

    #[test]
    fn augments_when_no_model_capable_and_strips_long_history() {
        let mut s = Map::new();
        s.insert(
            "capacityAdapter".into(),
            json!({ "enabled": true, "vision": ["oc/mimo-v2.5-free"] }),
        );
        let settings = Settings(s);
        let mut req = HashSet::new();
        req.insert("vision".to_string());
        let (aug, added) = augment_models_with_capacity_adapter(
            &["deepseek/deepseek-reasoner".into()],
            &req,
            &settings,
        );
        assert_eq!(added, vec![DEFAULT_ADAPTER_MODEL.to_string()]);
        assert_eq!(aug[0], DEFAULT_ADAPTER_MODEL);

        let big = "x".repeat(4000);
        let body = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": big },
                { "role": "assistant", "content": big },
                { "role": "user", "content": big },
                { "role": "assistant", "content": big },
                { "role": "user", "content": "latest question" }
            ]
        });
        // 500 tokens * 0.8 * 4 = 1600 chars budget
        let trimmed = strip_history_for_context(body, Some(500));
        let msgs = trimmed["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], json!("system"));
        assert_eq!(msgs[1]["content"], json!("latest question"));
    }
}

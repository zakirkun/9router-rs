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

/// Per-modality capacity adapter rule (reference: `settings.capacityAdapter[modality]`).
#[derive(Debug, Clone)]
pub struct ModalityAdapterRule {
    pub enabled: bool,
    pub round_robin: bool,
    pub models: Vec<String>,
}

/// Parsed `settings.capacityAdapter` configuration.
#[derive(Debug, Clone)]
pub struct CapacityAdapterConfig {
    pub enabled: bool,
    pub strategy: String,
    pub vision: ModalityAdapterRule,
    pub pdf: ModalityAdapterRule,
    pub audio_input: ModalityAdapterRule,
    pub video_input: ModalityAdapterRule,
}

fn upgrade_legacy_model(s: &str) -> String {
    if s == LEGACY_ADAPTER_MODEL {
        DEFAULT_ADAPTER_MODEL.to_string()
    } else {
        s.to_string()
    }
}

fn migrate_model_list(val: Option<&Value>) -> Vec<String> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            item.as_str()
                .or_else(|| item.get("model").and_then(Value::as_str))
        })
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(upgrade_legacy_model)
        .collect()
}

/// Normalize one capability entry (`normalizeCapEntry` + `getCapacityAdapterConfig` in `capacityAdapter.js`).
/// Enabled pools with no models fall back to `[DEFAULT_ADAPTER_MODEL]` so the toggle is never a no-op.
fn parse_modality_rule(
    raw_field: Option<&Value>,
    top_enabled: Option<bool>,
    top_round_robin: bool,
    default_model: &str,
) -> ModalityAdapterRule {
    let mut rule = if let Some(arr) = raw_field.and_then(Value::as_array) {
        ModalityAdapterRule {
            enabled: top_enabled.unwrap_or(true),
            round_robin: top_round_robin,
            models: migrate_model_list(Some(&Value::Array(arr.clone()))),
        }
    } else if let Some(obj) = raw_field.and_then(Value::as_object) {
        let enabled = obj
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| top_enabled.unwrap_or(true));
        let round_robin = obj
            .get("roundRobin")
            .and_then(Value::as_bool)
            .unwrap_or(top_round_robin);
        let models = migrate_model_list(obj.get("models"));
        ModalityAdapterRule {
            enabled,
            round_robin,
            models,
        }
    } else {
        ModalityAdapterRule {
            enabled: false,
            round_robin: top_round_robin,
            models: Vec::new(),
        }
    };

    if rule.enabled && rule.models.is_empty() {
        rule.models.push(default_model.to_string());
    }
    rule
}

/// Parse `settings.capacityAdapter` supporting BOTH reference nested per-modality objects
/// (`{ vision: { enabled, roundRobin, models }, pdf: {...}, ... }`) and legacy flat schemas.
pub fn get_capacity_adapter_config(settings: &Settings) -> CapacityAdapterConfig {
    let raw = settings.get("capacityAdapter").and_then(Value::as_object);
    let top_enabled = raw.and_then(|o| o.get("enabled")).and_then(Value::as_bool);
    let strategy = raw
        .and_then(|o| o.get("strategy"))
        .and_then(Value::as_str)
        .unwrap_or("fallback")
        .to_string();
    let top_rr = strategy == "round-robin";

    let vision = parse_modality_rule(
        raw.and_then(|o| o.get("vision")),
        top_enabled,
        top_rr,
        DEFAULT_ADAPTER_MODEL,
    );
    let pdf = parse_modality_rule(
        raw.and_then(|o| o.get("pdf")),
        top_enabled,
        top_rr,
        DEFAULT_ADAPTER_MODEL,
    );
    let audio_input = parse_modality_rule(
        raw.and_then(|o| o.get("audioInput")),
        top_enabled,
        top_rr,
        DEFAULT_ADAPTER_MODEL,
    );
    let video_input = parse_modality_rule(
        raw.and_then(|o| o.get("videoInput")),
        top_enabled,
        top_rr,
        DEFAULT_ADAPTER_MODEL,
    );
    let any_enabled = top_enabled.unwrap_or(false)
        || vision.enabled
        || pdf.enabled
        || audio_input.enabled
        || video_input.enabled;

    CapacityAdapterConfig {
        enabled: any_enabled,
        strategy,
        vision,
        pdf,
        audio_input,
        video_input,
    }
}

/// Outcome of capacity adapter augmentation.
#[derive(Debug, Clone)]
pub struct CapacityAugmentation {
    pub models: Vec<String>,
    pub adapter_models: Vec<String>,
    pub use_round_robin: bool,
}

/// Augment `models` with capacity-adapter pool entries when NONE of `models` satisfy
/// all required hard capabilities.
pub fn augment_models_with_capacity_adapter_detailed(
    models: &[String],
    required: &HashSet<String>,
    settings: &Settings,
) -> CapacityAugmentation {
    let cfg = get_capacity_adapter_config(settings);
    if !cfg.enabled || required.is_empty() {
        return CapacityAugmentation {
            models: models.to_vec(),
            adapter_models: Vec::new(),
            use_round_robin: false,
        };
    }
    let hard: Vec<&str> = required
        .iter()
        .map(String::as_str)
        .filter(|c| is_hard_capability(c))
        .collect();
    if hard.is_empty() {
        return CapacityAugmentation {
            models: models.to_vec(),
            adapter_models: Vec::new(),
            use_round_robin: false,
        };
    }
    let any_capable = models
        .iter()
        .any(|m| hard.iter().all(|c| model_has_capability(m, c)));
    if any_capable {
        return CapacityAugmentation {
            models: models.to_vec(),
            adapter_models: Vec::new(),
            use_round_robin: false,
        };
    }

    // Flatten enabled models across all capability pools in priority order, deduped
    // (`getCapacityAdapterModels` in `capacityAdapter.js:46-60`).
    let mut candidates: Vec<String> = Vec::new();
    for rule in [&cfg.vision, &cfg.pdf, &cfg.audio_input, &cfg.video_input] {
        if !rule.enabled {
            continue;
        }
        for m in &rule.models {
            if hard.iter().all(|c| model_has_capability(m, c))
                && !candidates.contains(m)
                && !models.contains(m)
            {
                candidates.push(m.clone());
            }
        }
    }
    // Strategy from the first required hard capability whose pool is enabled and non-empty
    // (`getActiveAdapterStrategy` in `capacityAdapter.js:70-78`).
    let mut use_round_robin = cfg.strategy == "round-robin";
    for cap in ["vision", "pdf", "audioInput", "videoInput"] {
        if !hard.contains(&cap) {
            continue;
        }
        let rule = match cap {
            "vision" => &cfg.vision,
            "pdf" => &cfg.pdf,
            "audioInput" => &cfg.audio_input,
            "videoInput" => &cfg.video_input,
            _ => continue,
        };
        if !rule.enabled || rule.models.is_empty() {
            continue;
        }
        use_round_robin = rule.round_robin || cfg.strategy == "round-robin";
        break;
    }
    if candidates.is_empty() {
        return CapacityAugmentation {
            models: models.to_vec(),
            adapter_models: Vec::new(),
            use_round_robin: false,
        };
    }

    let mut augmented = candidates.clone();
    augmented.extend(models.iter().cloned());
    CapacityAugmentation {
        models: augmented,
        adapter_models: candidates,
        use_round_robin,
    }
}

/// Augment `models` with capacity-adapter pool entries when NONE of `models` satisfy
/// all required hard capabilities. Returns `(augmented_models, added_adapter_models)`.
pub fn augment_models_with_capacity_adapter(
    models: &[String],
    required: &HashSet<String>,
    settings: &Settings,
) -> (Vec<String>, Vec<String>) {
    let res = augment_models_with_capacity_adapter_detailed(models, required, settings);
    (res.models, res.adapter_models)
}

/// `valueLength(val)` — characters of a string, block length of an array, serialized length of an
/// object.
fn value_char_len(v: &Value) -> usize {
    match v {
        Value::String(s) => s.chars().count(),
        Value::Array(_) => block_char_len(v),
        Value::Object(_) => serde_json::to_string(v)
            .map(|s| s.chars().count())
            .unwrap_or(50),
        _ => 0,
    }
}

/// `blockLength(content)` — text counts by characters, tool payloads by their arguments, and
/// non-text blocks (e.g. base64 images) as 50 chars so media does not blow away history.
fn block_char_len(content: &Value) -> usize {
    match content {
        Value::String(s) => s.chars().count(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| {
                let Some(obj) = b.as_object() else {
                    return 0;
                };
                if let Some(text) = obj.get("text").and_then(Value::as_str) {
                    return text.chars().count();
                }
                let name_len = |k: &str| {
                    obj.get(k)
                        .and_then(Value::as_str)
                        .map(|s| s.chars().count())
                        .unwrap_or(0)
                };
                match obj.get("type").and_then(Value::as_str) {
                    Some("tool_use") => name_len("name") + value_char_len(&obj["input"]),
                    Some("tool_result") => value_char_len(&obj["content"]),
                    _ => {
                        if let Some(fc) = obj.get("functionCall") {
                            name_len("functionCall")
                                + fc.get("name")
                                    .and_then(Value::as_str)
                                    .map_or(0, |s| s.chars().count())
                                + value_char_len(fc.get("args").unwrap_or(&Value::Null))
                        } else if let Some(fr) = obj.get("functionResponse") {
                            name_len("functionResponse")
                                + fr.get("name")
                                    .and_then(Value::as_str)
                                    .map_or(0, |s| s.chars().count())
                                + value_char_len(fr.get("response").unwrap_or(&Value::Null))
                        } else {
                            50
                        }
                    }
                }
            })
            .sum(),
        _ => 0,
    }
}

/// `itemLength(m)` — content/parts plus tool-call, Responses and reasoning-summary payloads.
fn item_char_len(m: &Value) -> usize {
    let Some(obj) = m.as_object() else {
        return 0;
    };
    let mut len = block_char_len(
        obj.get("content")
            .or_else(|| obj.get("parts"))
            .unwrap_or(&Value::Null),
    );
    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
        for tc in calls {
            let Some(f) = tc.get("function") else {
                continue;
            };
            len += f
                .get("name")
                .and_then(Value::as_str)
                .map_or(0, |s| s.chars().count());
            len += value_char_len(f.get("arguments").unwrap_or(&Value::Null));
        }
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("function_call" | "custom_tool_call") => {
            len += obj
                .get("name")
                .and_then(Value::as_str)
                .map_or(0, |s| s.chars().count());
            len += value_char_len(
                obj.get("arguments")
                    .or_else(|| obj.get("input"))
                    .unwrap_or(&Value::Null),
            );
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            len += value_char_len(obj.get("output").unwrap_or(&Value::Null));
        }
        Some("reasoning") => {
            len += block_char_len(obj.get("summary").unwrap_or(&Value::Null));
        }
        _ => {}
    }
    len
}

fn is_system_item(m: &Value) -> bool {
    matches!(
        m.get("role").and_then(Value::as_str),
        Some("system" | "developer")
    )
}

fn is_assistant_item(m: &Value) -> bool {
    matches!(
        m.get("role").and_then(Value::as_str),
        Some("assistant" | "model")
    ) || matches!(
        m.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call" | "reasoning")
    )
}

fn is_tool_call_item(m: &Value) -> bool {
    let Some(obj) = m.as_object() else {
        return false;
    };
    let is_assistant = obj.get("role").and_then(Value::as_str) == Some("assistant");
    if is_assistant
        && obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    if matches!(
        obj.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    ) {
        return true;
    }
    if is_assistant
        && obj
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|a| {
                a.iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            })
    {
        return true;
    }
    obj.get("role").and_then(Value::as_str) == Some("model")
        && obj
            .get("parts")
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(|p| p.get("functionCall").is_some()))
}

fn is_tool_result_item(m: &Value) -> bool {
    let Some(obj) = m.as_object() else {
        return false;
    };
    if matches!(
        obj.get("role").and_then(Value::as_str),
        Some("tool" | "function")
    ) {
        return true;
    }
    if matches!(
        obj.get("type").and_then(Value::as_str),
        Some("function_call_output" | "custom_tool_call_output")
    ) {
        return true;
    }
    let has_block = |key: &str, pred: &dyn Fn(&Value) -> bool| {
        obj.get(key)
            .and_then(Value::as_array)
            .is_some_and(|a| a.iter().any(pred))
    };
    if obj.get("role").and_then(Value::as_str) == Some("user")
        && has_block("content", &|b| {
            b.get("type").and_then(Value::as_str) == Some("tool_result")
        })
    {
        return true;
    }
    obj.get("role").and_then(Value::as_str) == Some("user")
        && has_block("parts", &|p| p.get("functionResponse").is_some())
}

fn tool_call_ids(m: &Value) -> Vec<String> {
    let Some(obj) = m.as_object() else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    let push = |v: &Value, ids: &mut Vec<String>| {
        if let Some(s) = v.as_str().filter(|s| !s.is_empty()) {
            ids.push(s.to_string());
        }
    };
    if obj.get("role").and_then(Value::as_str) == Some("assistant") {
        if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
            for tc in calls {
                push(tc.get("id").unwrap_or(&Value::Null), &mut ids);
            }
        }
        if let Some(blocks) = obj.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                    push(b.get("id").unwrap_or(&Value::Null), &mut ids);
                }
            }
        }
    }
    if matches!(
        obj.get("type").and_then(Value::as_str),
        Some("function_call" | "custom_tool_call")
    ) {
        push(obj.get("call_id").unwrap_or(&Value::Null), &mut ids);
    }
    ids
}

fn tool_result_ids(m: &Value) -> Vec<String> {
    let Some(obj) = m.as_object() else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    if obj.get("role").and_then(Value::as_str) == Some("tool") {
        if let Some(s) = obj.get("tool_call_id").and_then(Value::as_str) {
            ids.push(s.to_string());
        }
    }
    if matches!(
        obj.get("type").and_then(Value::as_str),
        Some("function_call_output" | "custom_tool_call_output")
    ) {
        if let Some(s) = obj.get("call_id").and_then(Value::as_str) {
            ids.push(s.to_string());
        }
    }
    if obj.get("role").and_then(Value::as_str) == Some("user") {
        if let Some(blocks) = obj.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("tool_result") {
                    if let Some(s) = b.get("tool_use_id").and_then(Value::as_str) {
                        ids.push(s.to_string());
                    }
                }
            }
        }
    }
    ids
}

/// Trim history to fit a smaller context window by dropping the MIDDLE
/// (`stripHistoryForContext`). Keeps system messages, the trailing user run that carries the
/// media the switch happened for, and the tool calls that run answers, so upstreams never see
/// orphaned tool results.
pub fn strip_history_for_context(body: Value, context_window: Option<u64>) -> Value {
    let ctx_tokens = context_window.filter(|&c| c > 0).unwrap_or(200_000);
    let budget_chars = (ctx_tokens as f64 * CONTEXT_BUDGET_RATIO) as usize * CHARS_PER_TOKEN;

    let key = ["messages", "input", "contents"]
        .into_iter()
        .find(|k| body.get(k).and_then(Value::as_array).is_some());
    let Some(key) = key else {
        return body;
    };
    let Some(items) = body
        .get(key)
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return body;
    };

    let (system_msgs, rest): (Vec<Value>, Vec<Value>) =
        items.iter().cloned().partition(is_system_item);
    if rest.is_empty() {
        return body;
    }

    let base_chars = value_char_len(body.get("instructions").unwrap_or(&Value::Null))
        + value_char_len(body.get("system").unwrap_or(&Value::Null));
    let sum_len = |it: &[Value]| it.iter().map(item_char_len).sum::<usize>();
    let system_chars = sum_len(&system_msgs);
    if base_chars + system_chars + sum_len(&rest) <= budget_chars {
        return body;
    }

    // Trailing run after the last assistant turn is the current user turn.
    let mut tail_start = rest.len() - 1;
    while !is_assistant_item(&rest[tail_start]) {
        if tail_start == 0 {
            break;
        }
        tail_start -= 1;
    }
    tail_start += 1;

    // Keep the tool calls the trailing run answers so no tool output is orphaned.
    if rest[tail_start..].iter().any(is_tool_result_item) {
        let mut needed: HashSet<String> = HashSet::new();
        let mut idless_result = false;
        for item in &rest[tail_start..] {
            if !is_tool_result_item(item) {
                continue;
            }
            let ids = tool_result_ids(item);
            if ids.is_empty() {
                idless_result = true;
            }
            needed.extend(ids);
        }
        let mut satisfied: HashSet<String> = HashSet::new();
        let mut absorbed_call = false;
        let absorb = |item: &Value,
                      needed: &mut HashSet<String>,
                      satisfied: &mut HashSet<String>,
                      absorbed_call: &mut bool| {
            if is_tool_call_item(item) {
                *absorbed_call = true;
            }
            for id in tool_call_ids(item) {
                satisfied.insert(id.clone());
                needed.remove(&id);
            }
            for id in tool_result_ids(item) {
                if !satisfied.contains(&id) {
                    needed.insert(id);
                }
            }
        };
        while tail_start > 0 && is_assistant_item(&rest[tail_start - 1]) {
            tail_start -= 1;
            absorb(
                &rest[tail_start],
                &mut needed,
                &mut satisfied,
                &mut absorbed_call,
            );
        }
        while tail_start > 0 && (!needed.is_empty() || (idless_result && !absorbed_call)) {
            tail_start -= 1;
            absorb(
                &rest[tail_start],
                &mut needed,
                &mut satisfied,
                &mut absorbed_call,
            );
        }
        while tail_start > 0
            && rest[tail_start - 1].get("type").and_then(Value::as_str) == Some("reasoning")
        {
            tail_start -= 1;
        }
    }

    let tail = &rest[tail_start..];
    let older = &rest[..tail_start];
    if older.is_empty() {
        return body;
    }

    // Group older items into atomic units so tool calls stay paired with their results.
    let mut units: Vec<Vec<Value>> = Vec::new();
    let mut idx = 0;
    while idx < older.len() {
        if is_assistant_item(&older[idx]) {
            let mut unit = Vec::new();
            let mut has_tool_call = false;
            while idx < older.len() && is_assistant_item(&older[idx]) {
                has_tool_call |= is_tool_call_item(&older[idx]);
                unit.push(older[idx].clone());
                idx += 1;
            }
            if has_tool_call {
                while idx < older.len() && is_tool_result_item(&older[idx]) {
                    unit.push(older[idx].clone());
                    idx += 1;
                }
            }
            units.push(unit);
        } else {
            units.push(vec![older[idx].clone()]);
            idx += 1;
        }
    }

    // Keep the first HEAD_KEEP messages verbatim, trimming further only if that still overflows.
    let mut head_units: Vec<Vec<Value>> = Vec::new();
    let mut head_count = 0;
    for unit in units {
        if head_count >= HEAD_KEEP_TURNS {
            break;
        }
        head_count += unit.len();
        head_units.push(unit);
    }

    let mut total = base_chars + system_chars + sum_len(tail);
    total += head_units.iter().map(|u| sum_len(u)).sum::<usize>();
    while total > budget_chars && !head_units.is_empty() {
        if let Some(dropped) = head_units.pop() {
            total = total.saturating_sub(sum_len(&dropped));
        }
    }

    let head: Vec<Value> = head_units.into_iter().flatten().collect();
    if head.len() == older.len() {
        return body;
    }
    let mut next: Vec<Value> = system_msgs;
    next.extend(head);
    next.extend_from_slice(tail);

    let mut next_body = body;
    if let Some(obj) = next_body.as_object_mut() {
        obj.insert(key.to_string(), json!(next));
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

    #[test]
    fn strip_history_keeps_tool_calls_paired_with_their_results() {
        let big = "x".repeat(2000);
        // OpenAI: trailing tool result must keep its assistant tool_calls message.
        let body = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": big },
                { "role": "assistant", "content": big },
                { "role": "user", "content": big },
                { "role": "assistant", "content": null, "tool_calls": [
                    { "id": "call_1", "type": "function",
                      "function": { "name": "view_image", "arguments": "{}" } }
                ]},
                { "role": "tool", "tool_call_id": "call_1", "content": "img" }
            ]
        });
        // 500 tokens * 0.8 * 4 = 1600 chars: the whole older prefix must go, tail stays paired.
        let trimmed = strip_history_for_context(body, Some(500));
        let msgs = trimmed["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3, "{msgs:?}");
        assert_eq!(msgs[0]["role"], json!("system"));
        assert_eq!(msgs[1]["tool_calls"][0]["id"], json!("call_1"));
        assert_eq!(msgs[2]["role"], json!("tool"));

        // Responses API: head units are dropped from the end (closest to the middle) first, so
        // only the trailing user message survives this budget.
        let responses = json!({
            "input": [
                { "type": "message", "role": "user", "content": big },
                { "type": "message", "role": "assistant", "content": big },
                { "type": "reasoning", "summary": [{ "text": big }] },
                { "type": "message", "role": "user", "content": "now?" }
            ]
        });
        let trimmed = strip_history_for_context(responses, Some(500));
        let items = trimmed["input"].as_array().unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["content"], json!("now?"));
    }

    #[test]
    fn default_settings_fall_back_to_default_adapter_model_and_base64_counts_as_50_chars() {
        let settings = Settings::default();
        let mut req = HashSet::new();
        req.insert("vision".to_string());
        let (aug, added) = augment_models_with_capacity_adapter(
            &["deepseek/deepseek-reasoner".into()],
            &req,
            &settings,
        );
        assert_eq!(added, vec![DEFAULT_ADAPTER_MODEL.to_string()]);
        assert_eq!(aug[0], DEFAULT_ADAPTER_MODEL);

        // Large base64 image in trailing turn counts as 50 chars, so prior turns stay intact.
        let huge_b64 = format!("data:image/png;base64,{}", "A".repeat(20_000));
        let body = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "turn 1" },
                { "role": "assistant", "content": "reply 1" },
                { "role": "user", "content": [
                    { "type": "text", "text": "describe" },
                    { "type": "image_url", "image_url": { "url": huge_b64 } }
                ]}
            ]
        });
        // 500 tokens * 0.8 * 4 = 1600 chars budget: total counted chars < 100
        let trimmed = strip_history_for_context(body, Some(500));
        let msgs = trimmed["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
    }
}

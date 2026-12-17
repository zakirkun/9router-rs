//! Token usage extraction, merging, canonicalization, buffering and estimation
//! (reference: `open-sse/utils/usageTracking.js`, `open-sse/handlers/chatCore/requestDetail.js`).

use crate::formats::Format;
use serde_json::{json, Map, Value};

/// Buffer tokens added to client-visible usage to prevent context errors (`BUFFER_TOKENS`).
pub const BUFFER_TOKENS: i64 = 2000;

fn as_num(v: Option<&Value>) -> Option<i64> {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .map(|f| f as i64)
}

fn num_or_zero(v: Option<&Value>) -> i64 {
    as_num(v).unwrap_or(0)
}

/// `addBufferToUsage(usage)`.
pub fn add_buffer_to_usage(usage: &Value) -> Value {
    let Some(obj) = usage.as_object() else {
        return usage.clone();
    };
    let mut out = obj.clone();
    if let Some(n) = as_num(out.get("input_tokens")) {
        out.insert("input_tokens".into(), json!(n + BUFFER_TOKENS));
    }
    if let Some(n) = as_num(out.get("prompt_tokens")) {
        out.insert("prompt_tokens".into(), json!(n + BUFFER_TOKENS));
    }
    if let Some(n) = as_num(out.get("total_tokens")) {
        out.insert("total_tokens".into(), json!(n + BUFFER_TOKENS));
    } else if let (Some(p), Some(c)) = (
        as_num(out.get("prompt_tokens")),
        as_num(out.get("completion_tokens")),
    ) {
        out.insert("total_tokens".into(), json!(p + c));
    }
    Value::Object(out)
}

/// `filterUsageForFormat(usage, targetFormat)`.
pub fn filter_usage_for_format(usage: &Value, format: Format) -> Value {
    let Some(obj) = usage.as_object() else {
        return usage.clone();
    };
    let fields: &[&str] = match format {
        Format::Claude => &[
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "estimated",
        ],
        Format::Gemini | Format::GeminiCli | Format::Antigravity => &[
            "promptTokenCount",
            "candidatesTokenCount",
            "totalTokenCount",
            "cachedContentTokenCount",
            "thoughtsTokenCount",
            "estimated",
        ],
        Format::OpenAiResponses | Format::OpenAiResponse => &[
            "input_tokens",
            "output_tokens",
            "input_tokens_details",
            "output_tokens_details",
            "estimated",
        ],
        _ => &[
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
            "cached_tokens",
            "reasoning_tokens",
            "prompt_tokens_details",
            "completion_tokens_details",
            "estimated",
        ],
    };
    let mut out = Map::new();
    for f in fields {
        if let Some(v) = obj.get(*f) {
            out.insert((*f).to_string(), v.clone());
        }
    }
    Value::Object(out)
}

/// `normalizeUsage(usage)`.
pub fn normalize_usage(usage: &Map<String, Value>) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    let mut put_num = |key: &str, val: Option<&Value>| {
        if let Some(n) = as_num(val) {
            out.insert(key.to_string(), json!(n));
        }
    };
    put_num("prompt_tokens", usage.get("prompt_tokens"));
    put_num("completion_tokens", usage.get("completion_tokens"));
    put_num("total_tokens", usage.get("total_tokens"));
    put_num(
        "cache_read_input_tokens",
        usage.get("cache_read_input_tokens"),
    );
    put_num(
        "cache_creation_input_tokens",
        usage.get("cache_creation_input_tokens"),
    );
    let c1h = usage.get("cache_creation_1h_input_tokens").or_else(|| {
        usage
            .get("cache_creation")
            .and_then(|c| c.get("ephemeral_1h_input_tokens"))
    });
    put_num("cache_creation_1h_input_tokens", c1h);
    put_num("cached_tokens", usage.get("cached_tokens"));
    put_num("reasoning_tokens", usage.get("reasoning_tokens"));

    if let Some(d) = usage.get("prompt_tokens_details").filter(|v| v.is_object()) {
        out.insert("prompt_tokens_details".into(), d.clone());
    }
    if let Some(d) = usage
        .get("completion_tokens_details")
        .filter(|v| v.is_object())
    {
        out.insert("completion_tokens_details".into(), d.clone());
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// `canonicalizeUsage(usage)`: fold Claude cache tokens into `prompt_tokens` (idempotent).
pub fn canonicalize_usage(usage: &Map<String, Value>) -> Map<String, Value> {
    let completion = num_or_zero(
        usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens")),
    );
    let reasoning = num_or_zero(usage.get("reasoning_tokens"));
    let cache_creation = num_or_zero(usage.get("cache_creation_input_tokens").or_else(|| {
        usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cache_creation_tokens"))
    }));
    let mut prompt = num_or_zero(
        usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens")),
    );
    let has_cached_key = usage.get("cached_tokens").is_some_and(|v| !v.is_null());
    let has_claude_cache = usage
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || usage
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null());
    let cached = if !has_cached_key && has_claude_cache {
        let c = num_or_zero(usage.get("cache_read_input_tokens"));
        prompt += c + cache_creation;
        c
    } else {
        num_or_zero(usage.get("cached_tokens").or_else(|| {
            usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
        }))
    };

    let mut out = Map::new();
    out.insert("prompt_tokens".into(), json!(prompt));
    out.insert("completion_tokens".into(), json!(completion));
    out.insert("total_tokens".into(), json!(prompt + completion));
    out.insert("cached_tokens".into(), json!(cached));
    out.insert("cache_creation_input_tokens".into(), json!(cache_creation));
    let c1h = cache_creation.min(num_or_zero(
        usage.get("cache_creation_1h_input_tokens").or_else(|| {
            usage
                .get("cache_creation")
                .and_then(|c| c.get("ephemeral_1h_input_tokens"))
        }),
    ));
    if c1h > 0 {
        out.insert("cache_creation_1h_input_tokens".into(), json!(c1h));
    }
    if reasoning > 0 {
        out.insert("reasoning_tokens".into(), json!(reasoning));
    }
    out
}

/// `hasValidUsage(usage)`: true if at least one known token counter is > 0.
pub fn has_valid_usage(usage: Option<&Value>) -> bool {
    let Some(obj) = usage.and_then(Value::as_object) else {
        return false;
    };
    const FIELDS: &[&str] = &[
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "input_tokens",
        "output_tokens",
        "promptTokenCount",
        "candidatesTokenCount",
    ];
    FIELDS
        .iter()
        .any(|f| obj.get(*f).and_then(Value::as_f64).is_some_and(|n| n > 0.0))
}

/// `extractUsage(chunk)` for streaming chunks (Claude, OpenAI, Responses, Gemini, Ollama).
pub fn extract_usage(chunk: &Value) -> Option<Map<String, Value>> {
    let obj = chunk.as_object()?;
    let event_type = obj.get("type").and_then(Value::as_str);

    // Claude message_start
    if event_type == Some("message_start") {
        if let Some(u) = obj
            .get("message")
            .and_then(|m| m.get("usage"))
            .and_then(Value::as_object)
        {
            return normalize_usage(&claude_usage_map(u));
        }
    }
    // Claude message_delta
    if event_type == Some("message_delta") {
        if let Some(u) = obj.get("usage").and_then(Value::as_object) {
            return normalize_usage(&claude_usage_map(u));
        }
    }
    // OpenAI Responses response.completed / response.done
    if matches!(event_type, Some("response.completed" | "response.done")) {
        if let Some(u) = obj
            .get("response")
            .and_then(|r| r.get("usage"))
            .and_then(Value::as_object)
        {
            let mut m = Map::new();
            m.insert(
                "prompt_tokens".into(),
                json!(num_or_zero(
                    u.get("input_tokens").or_else(|| u.get("prompt_tokens"))
                )),
            );
            m.insert(
                "completion_tokens".into(),
                json!(num_or_zero(
                    u.get("output_tokens")
                        .or_else(|| u.get("completion_tokens"))
                )),
            );
            if let Some(cached) = u
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
            {
                m.insert("cached_tokens".into(), cached.clone());
                if as_num(Some(cached)).is_some_and(|n| n > 0) {
                    m.insert(
                        "prompt_tokens_details".into(),
                        json!({ "cached_tokens": cached }),
                    );
                }
            }
            if let Some(r) = u
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
            {
                m.insert("reasoning_tokens".into(), r.clone());
            }
            return normalize_usage(&m);
        }
    }
    // OpenAI chat
    if let Some(u) = obj.get("usage").and_then(Value::as_object) {
        if u.contains_key("prompt_tokens") {
            let mut m = Map::new();
            m.insert("prompt_tokens".into(), u["prompt_tokens"].clone());
            m.insert(
                "completion_tokens".into(),
                json!(num_or_zero(u.get("completion_tokens"))),
            );
            let details_cached = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"));
            let cached = details_cached
                .filter(|v| as_num(Some(v)).is_some_and(|n| n > 0))
                .or_else(|| {
                    u.get("prompt_cache_hit_tokens")
                        .filter(|v| as_num(Some(v)).is_some_and(|n| n > 0))
                })
                .or(details_cached)
                .or_else(|| u.get("prompt_cache_hit_tokens"));
            if let Some(c) = cached {
                m.insert("cached_tokens".into(), c.clone());
            }
            if let Some(r) = u
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
            {
                m.insert("reasoning_tokens".into(), r.clone());
            }
            if let Some(d) = u.get("prompt_tokens_details") {
                m.insert("prompt_tokens_details".into(), d.clone());
            }
            if let Some(d) = u.get("completion_tokens_details") {
                m.insert("completion_tokens_details".into(), d.clone());
            }
            return normalize_usage(&m);
        }
    }
    // Gemini / Antigravity
    let usage_meta = obj
        .get("usageMetadata")
        .or_else(|| obj.get("response").and_then(|r| r.get("usageMetadata")))
        .and_then(Value::as_object);
    if let Some(u) = usage_meta {
        let mut m = Map::new();
        m.insert(
            "prompt_tokens".into(),
            json!(num_or_zero(u.get("promptTokenCount"))),
        );
        m.insert(
            "completion_tokens".into(),
            json!(num_or_zero(u.get("candidatesTokenCount"))),
        );
        if let Some(t) = u.get("totalTokenCount") {
            m.insert("total_tokens".into(), t.clone());
        }
        if let Some(c) = u.get("cachedContentTokenCount") {
            m.insert("cached_tokens".into(), c.clone());
        }
        if let Some(r) = u.get("thoughtsTokenCount") {
            m.insert("reasoning_tokens".into(), r.clone());
        }
        return normalize_usage(&m);
    }
    // Ollama NDJSON
    if obj.get("done") == Some(&Value::Bool(true))
        && obj
            .get("prompt_eval_count")
            .and_then(Value::as_f64)
            .is_some()
    {
        let p = num_or_zero(obj.get("prompt_eval_count"));
        let c = num_or_zero(obj.get("eval_count"));
        let mut m = Map::new();
        m.insert("prompt_tokens".into(), json!(p));
        m.insert("completion_tokens".into(), json!(c));
        m.insert("total_tokens".into(), json!(p + c));
        m.insert(
            "cached_tokens".into(),
            json!(num_or_zero(obj.get("prompt_eval_cached_count"))),
        );
        return normalize_usage(&m);
    }
    None
}

/// `extractUsageFromResponse(responseBody)` for non-streaming bodies.
pub fn extract_usage_from_response(body: &Value) -> Option<Map<String, Value>> {
    let obj = body.as_object()?;
    if let Some(u) = obj.get("usage").and_then(Value::as_object) {
        if u.contains_key("input_tokens") {
            let mut m = claude_usage_map(u);
            if let Some(c) = u.get("cached_tokens").or_else(|| {
                u.get("input_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
            }) {
                m.insert("cached_tokens".into(), c.clone());
                if as_num(Some(c)).is_some_and(|n| n > 0) {
                    m.insert(
                        "prompt_tokens_details".into(),
                        json!({ "cached_tokens": c }),
                    );
                }
            }
            if let Some(r) = u
                .get("output_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
            {
                m.insert("reasoning_tokens".into(), r.clone());
            }
            return normalize_usage(&m);
        }
        if u.contains_key("prompt_tokens") {
            return extract_usage(body);
        }
    }
    extract_usage(body)
}

fn claude_usage_map(u: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert(
        "prompt_tokens".into(),
        json!(num_or_zero(u.get("input_tokens"))),
    );
    m.insert(
        "completion_tokens".into(),
        json!(num_or_zero(u.get("output_tokens"))),
    );
    if let Some(v) = u.get("cache_read_input_tokens") {
        m.insert("cache_read_input_tokens".into(), v.clone());
    }
    if let Some(v) = u.get("cache_creation_input_tokens") {
        m.insert("cache_creation_input_tokens".into(), v.clone());
    }
    if let Some(v) = u
        .get("cache_creation")
        .and_then(|c| c.get("ephemeral_1h_input_tokens"))
    {
        m.insert("cache_creation_1h_input_tokens".into(), v.clone());
    }
    m
}

/// `mergeUsage(prev, next)`: field-wise max-merge with Alibaba cache-split rule.
pub fn merge_usage(
    prev: Option<Map<String, Value>>,
    next: Map<String, Value>,
) -> Map<String, Value> {
    let Some(prev) = prev else {
        return next;
    };
    let mut merged = prev.clone();
    let next_has_cache = next
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || next
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null());
    let prev_has_cache = prev
        .get("cache_read_input_tokens")
        .is_some_and(|v| !v.is_null())
        || prev
            .get("cache_creation_input_tokens")
            .is_some_and(|v| !v.is_null());
    let prefer_next_input = next_has_cache
        && !prev_has_cache
        && next.get("prompt_tokens").is_some_and(|v| !v.is_null());

    for (k, v) in next {
        if let Some(n) = as_num(Some(&v)) {
            if k == "prompt_tokens" && prefer_next_input {
                merged.insert(k, json!(n));
            } else {
                let prev_n = as_num(merged.get(&k)).unwrap_or(0);
                merged.insert(k, json!(prev_n.max(n)));
            }
        } else if v.is_object() {
            merged.insert(k, v);
        }
    }
    merged
}

/// `estimateInputTokens(body)` (~4 chars/token).
pub fn estimate_input_tokens(body: &Value) -> i64 {
    if !body.is_object() {
        return 0;
    }
    let chars = serde_json::to_string(body)
        .map(|s| s.chars().count())
        .unwrap_or(0);
    ((chars as f64) / 4.0).ceil() as i64
}

/// `estimateOutputTokens(contentLength)`.
pub fn estimate_output_tokens(content_chars: usize) -> i64 {
    if content_chars == 0 {
        return 0;
    }
    ((content_chars / 4) as i64).max(1)
}

/// `estimateUsage(body, contentLength, targetFormat)`.
pub fn estimate_usage(body: &Value, content_chars: usize, format: Format) -> Value {
    let input = estimate_input_tokens(body);
    let output = estimate_output_tokens(content_chars);
    let raw = if format == Format::Claude {
        json!({ "input_tokens": input, "output_tokens": output, "estimated": true })
    } else {
        json!({
            "prompt_tokens": input,
            "completion_tokens": output,
            "total_tokens": input + output,
            "estimated": true
        })
    };
    add_buffer_to_usage(&raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalizes_claude_and_openai_idempotently() {
        let claude: Map<String, Value> = json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "cache_read_input_tokens": 50,
            "cache_creation_input_tokens": 10
        })
        .as_object()
        .cloned()
        .unwrap();
        let c1 = canonicalize_usage(&claude);
        assert_eq!(c1["prompt_tokens"], json!(160));
        assert_eq!(c1["cached_tokens"], json!(50));
        assert_eq!(c1["total_tokens"], json!(180));
        // Idempotent
        let c2 = canonicalize_usage(&c1);
        assert_eq!(c1, c2);
    }

    #[test]
    fn merges_claude_start_and_delta() {
        let start = extract_usage(&json!({
            "type": "message_start",
            "message": { "usage": { "input_tokens": 10, "output_tokens": 1, "cache_read_input_tokens": 5 } }
        }))
        .unwrap();
        let delta = extract_usage(&json!({
            "type": "message_delta",
            "usage": { "output_tokens": 42 }
        }))
        .unwrap();
        let merged = merge_usage(Some(start), delta);
        assert_eq!(merged["prompt_tokens"], json!(10));
        assert_eq!(merged["completion_tokens"], json!(42));
        assert_eq!(merged["cache_read_input_tokens"], json!(5));
    }

    #[test]
    fn buffers_and_filters() {
        let est = estimate_usage(
            &json!({"messages":[{"role":"user","content":"hello"}]}),
            40,
            Format::OpenAi,
        );
        assert!(est["prompt_tokens"].as_i64().unwrap() > BUFFER_TOKENS);
        let filtered = filter_usage_for_format(&est, Format::OpenAi);
        assert!(filtered.get("prompt_tokens").is_some());
    }
}

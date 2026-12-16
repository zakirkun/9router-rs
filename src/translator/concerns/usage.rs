//! OpenAI usage builders (reference: `concerns/usage.js`).

use serde_json::{json, Map, Value};

/// Arguments for [`build_usage`].
#[derive(Debug, Clone, Copy, Default)]
pub struct UsageArgs {
    pub prompt_tokens: i64,
    pub completion_tokens: i64,
    pub total_tokens: i64,
    pub cached_tokens: i64,
    pub cache_creation_tokens: i64,
    pub reasoning_tokens: i64,
}

/// `buildUsage(...)`: details objects are only added when > 0.
pub fn build_usage(a: UsageArgs) -> Value {
    let mut usage = Map::new();
    usage.insert("prompt_tokens".into(), json!(a.prompt_tokens));
    usage.insert("completion_tokens".into(), json!(a.completion_tokens));
    usage.insert("total_tokens".into(), json!(a.total_tokens));
    if a.cached_tokens > 0 || a.cache_creation_tokens > 0 {
        let mut details = Map::new();
        if a.cached_tokens > 0 {
            details.insert("cached_tokens".into(), json!(a.cached_tokens));
        }
        if a.cache_creation_tokens > 0 {
            details.insert(
                "cache_creation_tokens".into(),
                json!(a.cache_creation_tokens),
            );
        }
        usage.insert("prompt_tokens_details".into(), Value::Object(details));
    }
    if a.reasoning_tokens > 0 {
        usage.insert(
            "completion_tokens_details".into(),
            json!({ "reasoning_tokens": a.reasoning_tokens }),
        );
    }
    Value::Object(usage)
}

fn n(raw: &Value, key: &str) -> i64 {
    raw.get(key)
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or(0)
}

/// `toOpenAIUsage(raw, kind)`; `None` when there is no extractor or raw is not an object.
pub fn to_openai_usage(raw: &Value, kind: &str) -> Option<Value> {
    if !raw.is_object() {
        return None;
    }
    let args = match kind {
        "claude" => {
            let input = n(raw, "input_tokens");
            let output = n(raw, "output_tokens");
            let cache_read = n(raw, "cache_read_input_tokens");
            let cache_create = n(raw, "cache_creation_input_tokens");
            let prompt = input + cache_read + cache_create;
            UsageArgs {
                prompt_tokens: prompt,
                completion_tokens: output,
                total_tokens: prompt + output,
                cached_tokens: cache_read,
                cache_creation_tokens: cache_create,
                reasoning_tokens: 0,
            }
        }
        "gemini" => {
            let cached = n(raw, "cachedContentTokenCount");
            let prompt = n(raw, "promptTokenCount");
            let thoughts = n(raw, "thoughtsTokenCount");
            let total = n(raw, "totalTokenCount");
            let mut candidates = n(raw, "candidatesTokenCount");
            if candidates == 0 && total > 0 {
                candidates = (total - prompt - thoughts).max(0);
            }
            UsageArgs {
                prompt_tokens: prompt,
                completion_tokens: candidates + thoughts,
                total_tokens: total,
                cached_tokens: cached,
                cache_creation_tokens: 0,
                reasoning_tokens: thoughts,
            }
        }
        "kiro" => {
            let input = n(raw, "inputTokens");
            let output = n(raw, "outputTokens");
            let mut cached = n(raw, "cache_read_input_tokens");
            if cached == 0 {
                cached = n(raw, "cachedTokens");
            }
            if cached == 0 {
                cached = n(raw, "cached_tokens");
            }
            UsageArgs {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: input + output,
                cached_tokens: cached.max(0),
                cache_creation_tokens: n(raw, "cache_creation_input_tokens").max(0),
                reasoning_tokens: 0,
            }
        }
        "ollama" => {
            let input = n(raw, "prompt_eval_count");
            let output = n(raw, "eval_count");
            UsageArgs {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: input + output,
                cached_tokens: n(raw, "prompt_eval_cached_count"),
                cache_creation_tokens: 0,
                reasoning_tokens: 0,
            }
        }
        "commandcode" => {
            let input = n(raw, "inputTokens");
            let output = n(raw, "outputTokens");
            let total = raw
                .get("totalTokens")
                .and_then(Value::as_f64)
                .map(|f| f as i64)
                .unwrap_or(input + output);
            let details = raw.get("inputTokenDetails").cloned().unwrap_or(Value::Null);
            UsageArgs {
                prompt_tokens: input,
                completion_tokens: output,
                total_tokens: total,
                cached_tokens: n(&details, "cacheReadTokens"),
                cache_creation_tokens: n(&details, "cacheWriteTokens"),
                reasoning_tokens: 0,
            }
        }
        _ => return None,
    };
    Some(build_usage(args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_usage_folds_cache() {
        let u = to_openai_usage(
            &json!({"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":3}),
            "claude",
        )
        .unwrap();
        assert_eq!(
            u,
            json!({"prompt_tokens":13,"completion_tokens":5,"total_tokens":18,"prompt_tokens_details":{"cached_tokens":3}})
        );
    }

    #[test]
    fn gemini_usage_derives_candidates() {
        let u = to_openai_usage(
            &json!({"promptTokenCount":10,"totalTokenCount":20,"thoughtsTokenCount":4}),
            "gemini",
        )
        .unwrap();
        assert_eq!(u["completion_tokens"], json!(10));
        assert_eq!(u["completion_tokens_details"]["reasoning_tokens"], json!(4));
    }
}

//! Model pricing rates ($/1M tokens) and cost calculation
//! (reference: `open-sse/providers/pricing.js`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::LazyLock;

const PRICING_SNAPSHOT: &str = include_str!("../assets/pricing.json");

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct LongContextTier {
    pub threshold: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_1h: Option<f64>,
}

/// Pricing rates per 1M tokens in USD.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ModelPricing {
    #[serde(default)]
    pub input: f64,
    #[serde(default)]
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_1h: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub long_context: Option<LongContextTier>,
}

impl ModelPricing {
    pub fn zero() -> Self {
        Self {
            input: 0.0,
            output: 0.0,
            cached: Some(0.0),
            reasoning: Some(0.0),
            cache_creation: Some(0.0),
            cache_creation_1h: None,
            long_context: None,
        }
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        serde_json::from_value(v.clone()).ok()
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatternEntry {
    pattern: String,
    pricing: ModelPricing,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PricingTable {
    free_model_namespaces: Vec<String>,
    model_pricing: HashMap<String, ModelPricing>,
    provider_pricing: HashMap<String, HashMap<String, ModelPricing>>,
    pattern_pricing: Vec<PatternEntry>,
}

static TABLE: LazyLock<PricingTable> = LazyLock::new(|| {
    serde_json::from_str(PRICING_SNAPSHOT).unwrap_or_else(|e| {
        tracing::error!(error = %e, "failed to parse embedded assets/pricing.json");
        PricingTable::default()
    })
});

/// Default provider-specific pricing table (`PROVIDER_PRICING`).
pub fn default_provider_pricing() -> &'static HashMap<String, HashMap<String, ModelPricing>> {
    &TABLE.provider_pricing
}

/// True when the model sits in a free namespace (`FREE_MODEL_NAMESPACES`).
pub fn is_free_model(model: &str) -> bool {
    if model.is_empty() {
        return false;
    }
    let lower = model.to_ascii_lowercase();
    TABLE
        .free_model_namespaces
        .iter()
        .any(|ns| lower.starts_with(ns.as_str()))
}

/// Case-insensitive wildcard glob matching (`*` matches any sequence).
pub fn match_pattern(pattern: &str, model: &str) -> bool {
    let p = pattern.to_ascii_lowercase();
    let m = model.to_ascii_lowercase();
    let parts: Vec<&str> = p.split('*').collect();
    if parts.len() == 1 {
        return p == m;
    }
    let mut rest = m.as_str();
    for (idx, part) in parts.iter().enumerate() {
        if idx == 0 {
            let Some(after) = rest.strip_prefix(part) else {
                return false;
            };
            rest = after;
        } else if idx == parts.len() - 1 {
            return rest.ends_with(part);
        } else if !part.is_empty() {
            let Some(pos) = rest.find(part) else {
                return false;
            };
            rest = &rest[pos + part.len()..];
        }
    }
    true
}

/// Resolve pricing via the reference fallback chain
/// (`open-sse/providers/pricing.js` + `src/lib/db/repos/pricingRepo.js`):
/// 1. `PROVIDER_PRICING[provider][model]` (authoritative hand-written gateway price)
/// 2. Free namespace (`ZERO_PRICING`)
/// 3. Synced `model-catalog.json` price (`catalog::get_catalog_pricing`)
/// 4. `MODEL_PRICING[base_model]` / `MODEL_PRICING[model]`
/// 5. `PATTERN_PRICING` glob match
pub fn resolve_default_pricing(provider: Option<&str>, model: &str) -> Option<ModelPricing> {
    if model.is_empty() {
        return None;
    }
    if let Some(p) = provider {
        if let Some(m) = TABLE.provider_pricing.get(p).and_then(|pm| pm.get(model)) {
            return Some(m.clone());
        }
    }
    if is_free_model(model) {
        return Some(ModelPricing::zero());
    }
    if let Some(p) = provider.filter(|s| !s.is_empty()) {
        if let Some(synced) = crate::catalog::get_catalog_pricing(p, model) {
            return Some(synced);
        }
    }
    let base_model = model.rsplit('/').next().unwrap_or(model);
    if let Some(m) = TABLE.model_pricing.get(base_model) {
        return Some(m.clone());
    }
    if let Some(m) = TABLE.model_pricing.get(model) {
        return Some(m.clone());
    }
    for entry in &TABLE.pattern_pricing {
        if match_pattern(&entry.pattern, base_model) || match_pattern(&entry.pattern, model) {
            return Some(entry.pricing.clone());
        }
    }
    None
}

/// Alias for [`resolve_default_pricing`] matching `getPricingForModel` / `get_model_pricing`.
pub fn get_model_pricing(provider: Option<&str>, model: &str) -> Option<ModelPricing> {
    resolve_default_pricing(provider, model)
}

fn tok_f(tokens: &Map<String, Value>, a: &str, b: Option<&str>) -> f64 {
    let get = |k: &str| tokens.get(k).and_then(Value::as_f64).filter(|f| *f != 0.0);
    get(a).or_else(|| b.and_then(get)).unwrap_or(0.0)
}

/// Calculate USD cost from canonical token map and pricing rates
/// (`calculateCostFromTokens`).
pub fn calculate_cost_from_tokens(tokens: &Map<String, Value>, pricing: &ModelPricing) -> f64 {
    let input_tokens = tok_f(tokens, "prompt_tokens", Some("input_tokens"));
    let cached_tokens = tok_f(tokens, "cached_tokens", Some("cache_read_input_tokens"));
    let cache_creation_tokens = tok_f(tokens, "cache_creation_input_tokens", None);
    let non_cached_input = (input_tokens - cached_tokens - cache_creation_tokens).max(0.0);

    let (input_rate, output_rate, cached_rate, reasoning_rate, cache_create_rate, cache_create_1h) =
        if let Some(lc) = &pricing.long_context {
            if input_tokens > lc.threshold {
                (
                    lc.input.unwrap_or(pricing.input),
                    lc.output.unwrap_or(pricing.output),
                    lc.cached.or(pricing.cached),
                    lc.reasoning.or(pricing.reasoning),
                    lc.cache_creation.or(pricing.cache_creation),
                    lc.cache_creation_1h.or(pricing.cache_creation_1h),
                )
            } else {
                (
                    pricing.input,
                    pricing.output,
                    pricing.cached,
                    pricing.reasoning,
                    pricing.cache_creation,
                    pricing.cache_creation_1h,
                )
            }
        } else {
            (
                pricing.input,
                pricing.output,
                pricing.cached,
                pricing.reasoning,
                pricing.cache_creation,
                pricing.cache_creation_1h,
            )
        };

    let mut cost = non_cached_input * (input_rate / 1_000_000.0);

    if cached_tokens > 0.0 {
        let rate = cached_rate.filter(|r| *r != 0.0).unwrap_or(input_rate);
        cost += cached_tokens * (rate / 1_000_000.0);
    }

    let output_tokens = tok_f(tokens, "completion_tokens", Some("output_tokens"));
    cost += output_tokens * (output_rate / 1_000_000.0);

    let reasoning_tokens = tok_f(tokens, "reasoning_tokens", None);
    if reasoning_tokens > 0.0 {
        let rate = reasoning_rate.filter(|r| *r != 0.0).unwrap_or(output_rate);
        cost += reasoning_tokens * (rate / 1_000_000.0);
    }

    if cache_creation_tokens > 0.0 {
        let one_hour_raw = tok_f(tokens, "cache_creation_1h_input_tokens", None);
        let one_hour = cache_creation_tokens.min(one_hour_raw);
        let five_min = cache_creation_tokens - one_hour;
        let rate_5m = cache_create_rate
            .filter(|r| *r != 0.0)
            .unwrap_or(input_rate);
        let rate_1h = cache_create_1h
            .filter(|r| *r != 0.0)
            .unwrap_or(input_rate * 2.0);
        cost += five_min * (rate_5m / 1_000_000.0);
        cost += one_hour * (rate_1h / 1_000_000.0);
    }

    if cost.is_finite() {
        cost
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolves_builtin_and_pattern_and_free_models() {
        let p = resolve_default_pricing(Some("openai"), "gpt-4o").unwrap();
        assert!((p.input - 2.5).abs() < 1e-9);
        assert!((p.output - 10.0).abs() < 1e-9);

        let free = resolve_default_pricing(Some("cline"), "cline-free/deepseek-chat").unwrap();
        assert_eq!(free.input, 0.0);
        assert_eq!(free.output, 0.0);

        let pat = resolve_default_pricing(Some("xai"), "grok-99-beta").unwrap();
        assert!(pat.input > 0.0);
    }

    #[test]
    fn calculates_cost_with_cache_and_long_context() {
        let pricing = resolve_default_pricing(Some("anthropic"), "claude-sonnet-4-6").unwrap();
        let mut tokens = Map::new();
        tokens.insert("prompt_tokens".into(), json!(1_000_000));
        tokens.insert("cached_tokens".into(), json!(500_000));
        tokens.insert("completion_tokens".into(), json!(100_000));
        // 500k * $3/1M ($1.50) + 500k * $0.30/1M ($0.15) + 100k * $15/1M ($1.50) = $3.15
        let cost = calculate_cost_from_tokens(&tokens, &pricing);
        assert!((cost - 3.15).abs() < 1e-6, "got {cost}");

        // Long context tier on claude-haiku-5-5 (>100K input bills 5x)
        let haiku = resolve_default_pricing(Some("anthropic"), "claude-haiku-5-5").unwrap();
        let mut lc_toks = Map::new();
        lc_toks.insert("prompt_tokens".into(), json!(200_000));
        lc_toks.insert("completion_tokens".into(), json!(100_000));
        // 0.2M * 0.50 ($0.10) + 0.1M * 2.50 ($0.25) = $0.35
        let lc_cost = calculate_cost_from_tokens(&lc_toks, &haiku);
        assert!((lc_cost - 0.35).abs() < 1e-6, "got {lc_cost}");
    }

    #[test]
    fn catalog_pricing_override_respects_precedence() {
        let _lock = crate::catalog::GLOBAL_CATALOG_TEST_LOCK.blocking_lock();
        let mut prices = indexmap::IndexMap::new();
        prices.insert(
            "openai:gpt-4o".to_string(),
            ModelPricing {
                input: 1.99,
                output: 7.99,
                cached: Some(0.5),
                reasoning: Some(7.99),
                cache_creation: None,
                cache_creation_1h: None,
                long_context: None,
            },
        );
        prices.insert(
            "minimax:minimax-m4".to_string(),
            ModelPricing {
                input: 99.0,
                output: 99.0,
                ..ModelPricing::default()
            },
        );
        prices.insert(
            "cline:deepseek-chat".to_string(),
            ModelPricing {
                input: 5.0,
                output: 10.0,
                ..ModelPricing::default()
            },
        );
        crate::catalog::set_catalog_data(crate::catalog::CatalogData {
            models: indexmap::IndexMap::new(),
            providers: indexmap::IndexMap::new(),
            prices,
        });

        // Synced catalog overrides static MODEL_PRICING
        let synced = get_model_pricing(Some("openai"), "gpt-4o").unwrap();
        assert!((synced.input - 1.99).abs() < 1e-9);
        assert!((synced.output - 7.99).abs() < 1e-9);

        // Hand-written PROVIDER_PRICING stays authoritative over synced catalog
        let prov = get_model_pricing(Some("minimax"), "MiniMax-M4").unwrap();
        assert!((prov.input - 0.80).abs() < 1e-9);

        // Free model namespaces stay $0 even if catalog has an entry for base id
        let free = get_model_pricing(Some("cline"), "cline-free/deepseek-chat").unwrap();
        assert_eq!(free.input, 0.0);
        assert_eq!(free.output, 0.0);

        crate::catalog::set_catalog_data(crate::catalog::CatalogData::default());
    }
}

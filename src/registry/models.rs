//! Model-table helpers (reference: `open-sse/config/providerModels.js`,
//! `open-sse/providers/models/{schema,helpers}.js`).

use crate::formats::Format;
use crate::registry::REGISTRY;
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// One model entry of `PROVIDER_MODELS[alias]`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ModelEntry {
    pub id: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    #[serde(rename = "type")]
    pub model_type: Option<String>,
    pub upstream_model_id: Option<String>,
    pub target_format: Option<String>,
    pub supported_formats: Option<Vec<String>>,
    pub strip: Option<Vec<String>>,
    pub params: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ModelEntry {
    /// `kind || type || "llm"`.
    pub fn kind_or_default(&self) -> &str {
        self.kind
            .as_deref()
            .or(self.model_type.as_deref())
            .unwrap_or("llm")
    }
}

static SUFFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\([^()]+\)\s*$").ok());
static DIGIT_DASH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(\d)-(\d)").ok());

/// Split a trailing `(level)` suffix: returns (base, suffix_including_parens).
pub fn split_level_suffix(model: &str) -> (&str, &str) {
    if let Some(re) = SUFFIX_RE.as_ref() {
        if let Some(m) = re.find(model) {
            return (model[..m.start()].trim(), &model[m.start()..]);
        }
    }
    (model, "")
}

/// `normalizeModelId`: digit-hyphen-digit → digit.digit (applied repeatedly like a global regex).
pub fn normalize_model_id(model: &str) -> String {
    match DIGIT_DASH_RE.as_ref() {
        Some(re) => re.replace_all(model, "$1.$2").into_owned(),
        None => model.to_string(),
    }
}

const DOT_VERSION_PROVIDERS: &[&str] = &["kr", "kiro"];

/// `PROVIDER_MODELS[alias]` slice (empty if unknown).
pub fn models_for_provider(alias: &str) -> &'static [ModelEntry] {
    REGISTRY
        .provider_models
        .get(alias)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// `findModel(models, modelId, aliasOrId)`.
pub fn find_model<'a>(alias: &str, model_id: &str) -> Option<&'a ModelEntry> {
    let models = REGISTRY.provider_models.get(alias)?;
    let (base, _) = split_level_suffix(model_id);
    if let Some(found) = models.iter().find(|m| m.id == model_id || m.id == base) {
        return Some(found);
    }
    if !DOT_VERSION_PROVIDERS.contains(&alias) {
        return None;
    }
    let normalized = normalize_model_id(base);
    if normalized == base {
        return None;
    }
    models.iter().find(|m| m.id == normalized)
}

fn is_opencode_alias(alias: &str) -> bool {
    matches!(
        alias,
        "" | "oc" | "opencode" | "ocg" | "opencode-go" | "ocz" | "opencode-zen"
    )
}

fn is_muse_spark_model(model_id: &str) -> bool {
    let (clean, _) = split_level_suffix(model_id);
    let base = clean.rsplit('/').next().unwrap_or(clean);
    static RE: LazyLock<Option<Regex>> =
        LazyLock::new(|| Regex::new(r"(?i)^muse[-_]?spark(?:$|[-_:.\s])").ok());
    RE.as_ref().is_some_and(|re| re.is_match(base))
}

struct OpencodeFamily {
    supported: &'static [Format],
    target: Option<Format>,
}

struct OpencodeFamilyRule {
    re: Option<Regex>,
    supported: &'static [Format],
    target: Option<Format>,
}

fn opencode_family_formats(model_id: &str) -> Option<OpencodeFamily> {
    let (base, _) = split_level_suffix(model_id);
    static FAMILIES: LazyLock<Vec<OpencodeFamilyRule>> = LazyLock::new(|| {
        vec![
            OpencodeFamilyRule {
                re: Regex::new(r"(?i)^(grok|gpt|muse[-_]?spark)").ok(),
                supported: &[Format::OpenAiResponses][..],
                target: Some(Format::OpenAiResponses),
            },
            OpencodeFamilyRule {
                re: Regex::new(r"^deepseek-v4-(pro|flash)").ok(),
                supported: &[Format::OpenAi, Format::Claude, Format::OpenAiResponses][..],
                target: None,
            },
            OpencodeFamilyRule {
                re: Regex::new(r"^(minimax|qwen)").ok(),
                supported: &[Format::OpenAi, Format::Claude][..],
                target: None,
            },
            OpencodeFamilyRule {
                re: Regex::new(r"(?i)^claude-").ok(),
                supported: &[Format::Claude][..],
                target: None,
            },
        ]
    });
    FAMILIES.iter().find_map(|rule| {
        rule.re
            .as_ref()
            .filter(|r| r.is_match(base))
            .map(|_| OpencodeFamily {
                supported: rule.supported,
                target: rule.target,
            })
    })
}

/// `getModelTargetFormat(aliasOrId, modelId)`.
pub fn get_model_target_format(alias: &str, model_id: &str) -> Option<Format> {
    if is_opencode_alias(alias) && is_muse_spark_model(model_id) {
        return Some(Format::OpenAiResponses);
    }
    REGISTRY.provider_models.get(alias)?;
    if let Some(found) = find_model(alias, model_id) {
        return found.target_format.as_deref().and_then(|f| f.parse().ok());
    }
    if is_opencode_alias(alias) {
        return opencode_family_formats(model_id).and_then(|f| f.target);
    }
    None
}

/// `getModelSupportedFormats(aliasOrId, modelId)`.
pub fn get_model_supported_formats(alias: &str, model_id: &str) -> Option<Vec<Format>> {
    REGISTRY.provider_models.get(alias)?;
    if let Some(found) = find_model(alias, model_id) {
        return found
            .supported_formats
            .as_ref()
            .map(|v| v.iter().filter_map(|f| f.parse().ok()).collect());
    }
    if is_opencode_alias(alias) {
        return Some(
            opencode_family_formats(model_id)
                .map(|f| f.supported.to_vec())
                .unwrap_or_else(|| vec![Format::OpenAi]),
        );
    }
    None
}

/// `getModelType(aliasOrId, modelId)` → `kind || type`.
pub fn get_model_type(alias: &str, model_id: &str) -> Option<String> {
    let found = find_model(alias, model_id)?;
    found.kind.clone().or_else(|| found.model_type.clone())
}

/// `getModelStrip(alias, modelId)`.
pub fn get_model_strip(alias: &str, model_id: &str) -> Vec<String> {
    find_model(alias, model_id)
        .and_then(|m| m.strip.clone())
        .unwrap_or_default()
}

const CODEX_REVIEW_SUFFIX: &str = "-review";

fn tier_fallbacks(level: &str) -> Vec<String> {
    match level {
        "xhigh" => vec!["xhigh".into(), "high".into()],
        "max" => vec!["max".into(), "xhigh".into(), "high".into()],
        "minimal" => vec!["low".into()],
        other => vec![other.to_string()],
    }
}

/// `getModelUpstreamId(aliasOrId, modelId, clientBody)`.
pub fn get_model_upstream_id(alias: &str, model_id: &str, client_body: Option<&Value>) -> String {
    let (base_id, suffix) = split_level_suffix(model_id);
    let mut level = if suffix.is_empty() {
        String::new()
    } else {
        suffix.trim_end()[1..suffix.trim_end().len() - 1]
            .trim()
            .to_lowercase()
    };
    if level.is_empty() {
        if let Some(body) = client_body.filter(|b| b.is_object()) {
            let raw_effort = body
                .get("reasoning_effort")
                .filter(|v| crate::translator::concerns::truthy(Some(v)))
                .or_else(|| body.get("output_config").and_then(|o| o.get("effort")))
                .filter(|v| crate::translator::concerns::truthy(Some(v)))
                .or_else(|| {
                    body.get("reasoning")
                        .filter(|r| r.is_object())
                        .and_then(|r| r.get("effort"))
                });
            if let Some(Value::String(e)) = raw_effort {
                if !e.is_empty() {
                    level = e.to_lowercase().trim().to_string();
                }
            } else if let Some(thinking) = body.get("thinking").filter(|t| t.is_object()) {
                if let Some(b) = thinking.get("budget_tokens").and_then(Value::as_f64) {
                    if b.is_finite() && b > 0.0 {
                        level = if b > 16384.0 {
                            "high"
                        } else if b <= 4096.0 {
                            "low"
                        } else {
                            "medium"
                        }
                        .to_string();
                    }
                }
            }
        }
    }

    let mut tier_hit: Option<(&ModelEntry, String)> = None;
    if !level.is_empty() {
        let tiers = tier_fallbacks(&level);
        for (i, tier) in tiers.iter().enumerate() {
            let Some(entry) = find_model(alias, &format!("{base_id}-{tier}")) else {
                continue;
            };
            let promoted = i < tiers.len() - 1;
            if promoted
                && !entry
                    .upstream_model_id
                    .as_deref()
                    .unwrap_or("")
                    .ends_with(&format!("({tier})"))
            {
                continue;
            }
            tier_hit = Some((entry, tier.clone()));
            break;
        }
    }
    let tier = match &tier_hit {
        Some((_, t)) => t.clone(),
        None => tier_fallbacks(&level).last().cloned().unwrap_or_default(),
    };
    let found = tier_hit
        .map(|(e, _)| e)
        .or_else(|| find_model(alias, base_id));
    let resolved = found.map(|f| f.upstream_model_id.clone().unwrap_or_else(|| f.id.clone()));
    if let Some(resolved_id) = resolved.filter(|r| !r.is_empty()) {
        let (resolved_base, preset_suffix) = split_level_suffix(&resolved_id);
        let tail = if !suffix.is_empty() {
            suffix.to_string()
        } else if !preset_suffix.is_empty() && !tier.is_empty() {
            format!("({tier})")
        } else {
            preset_suffix.to_string()
        };
        return format!("{resolved_base}{tail}");
    }
    if alias == "cx" && base_id.ends_with(CODEX_REVIEW_SUFFIX) {
        return format!(
            "{}{}",
            &base_id[..base_id.len() - CODEX_REVIEW_SUFFIX.len()],
            suffix
        );
    }
    format!("{base_id}{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn suffix_split() {
        assert_eq!(split_level_suffix("gpt-5(high)"), ("gpt-5", "(high)"));
        assert_eq!(split_level_suffix("gpt-5"), ("gpt-5", ""));
    }

    #[test]
    fn upstream_id_passthrough() {
        assert_eq!(get_model_upstream_id("openai", "gpt-4o", None), "gpt-4o");
        assert_eq!(
            get_model_upstream_id("nope", "foo(high)", None),
            "foo(high)"
        );
        assert_eq!(
            get_model_upstream_id("nope", "foo", Some(&json!({"reasoning_effort":"high"}))),
            "foo"
        );
    }

    #[test]
    fn normalize() {
        assert_eq!(normalize_model_id("claude-sonnet-4-5"), "claude-sonnet-4.5");
    }
}

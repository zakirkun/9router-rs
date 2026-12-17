//! Model string parsing, alias resolution, provider-node lookup and provider inference
//! (reference: `open-sse/services/model.js`, `src/sse/services/model.js`).

use crate::db::{ConnectionFilter, Db, DbError};
use crate::registry::{self, LOCAL_PROVIDER_ALIASES};
use crate::types::ModelInfo;
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

/// Result of parsing `provider/model` or bare alias (`parseModel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedModel {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub is_alias: bool,
    pub provider_alias: Option<String>,
}

/// Built-in model aliases (`BUILTIN_MODEL_ALIASES`).
const BUILTIN_MODEL_ALIASES: &[(&str, &str)] = &[("grok-build", "gcli/grok-build")];

fn resolve_provider_with_local(alias_or_id: &str) -> String {
    LOCAL_PROVIDER_ALIASES
        .iter()
        .find(|(a, _)| *a == alias_or_id)
        .map(|(_, id)| (*id).to_string())
        .unwrap_or_else(|| registry::resolve_provider_alias(alias_or_id))
}

/// `parseModel(modelStr)` combining core + `LOCAL_PROVIDER_ALIASES`.
pub fn parse_model(model_str: &str) -> ParsedModel {
    if model_str.is_empty() {
        return ParsedModel {
            provider: None,
            model: None,
            is_alias: false,
            provider_alias: None,
        };
    }
    if let Some((provider_or_alias, model)) = model_str.split_once('/') {
        let provider = resolve_provider_with_local(provider_or_alias);
        return ParsedModel {
            provider: Some(provider),
            model: Some(model.to_string()),
            is_alias: false,
            provider_alias: Some(provider_or_alias.to_string()),
        };
    }
    ParsedModel {
        provider: None,
        model: Some(model_str.to_string()),
        is_alias: true,
        provider_alias: None,
    }
}

/// `resolveModelAliasFromMap(alias, aliases)` supporting `"provider/model"` or `{ provider, model }`.
pub fn resolve_model_alias_from_map(
    alias: &str,
    aliases: &Map<String, Value>,
) -> Option<ModelInfo> {
    let resolved = aliases.get(alias)?;
    if let Some(s) = resolved.as_str() {
        if let Some((prov, model)) = s.split_once('/') {
            let p = resolve_provider_with_local(prov);
            return Some(ModelInfo {
                provider: Some(p),
                model: model.to_string(),
            });
        }
    }
    if let Some(obj) = resolved.as_object() {
        let p = obj
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        let m = obj
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())?;
        return Some(ModelInfo {
            provider: Some(resolve_provider_with_local(p)),
            model: m.to_string(),
        });
    }
    None
}

/// `inferProviderFromModelName(modelName)` (first match wins, fallback `"openai"`).
pub fn infer_provider_from_model_name(model_name: &str) -> &'static str {
    if model_name.is_empty() {
        return "openai";
    }
    let m = model_name.to_ascii_lowercase();
    static RULES: LazyLock<Vec<(Option<Regex>, &'static str)>> = LazyLock::new(|| {
        vec![
            (Regex::new(r"^codex-auto-review$").ok(), "codex"),
            (Regex::new(r"^gpt-[56]\.").ok(), "codex"),
            (Regex::new(r"^gpt-6-").ok(), "codex"),
            (Regex::new(r"^gpt-daybreak-").ok(), "codex"),
            (Regex::new(r"^gpt-reserve").ok(), "codex"),
            (Regex::new(r"^claude-").ok(), "anthropic"),
            (
                Regex::new(r"^(us|eu|ap|global)\.(anthropic|meta|amazon|mistral|xai)\.").ok(),
                "bedrock",
            ),
            (Regex::new(r"^gemini-").ok(), "gemini"),
            (Regex::new(r"^gpt-").ok(), "openai"),
            (Regex::new(r"^o[134]").ok(), "openai"),
            (Regex::new(r"^deepseek-").ok(), "openrouter"),
        ]
    });
    for (re, provider) in RULES.iter() {
        if re.as_ref().is_some_and(|r| r.is_match(&m)) {
            return provider;
        }
    }
    "openai"
}

async fn resolve_node_prefix(db: &Db, prefix: &str) -> Result<Option<String>, DbError> {
    if registry::is_reserved_prefix(prefix) {
        return Ok(None);
    }
    for node_type in [
        "openai-compatible",
        "anthropic-compatible",
        "custom-embedding",
    ] {
        let nodes = db.get_provider_nodes(Some(node_type)).await?;
        if let Some(matched) = nodes
            .into_iter()
            .find(|n| n.get("prefix").and_then(Value::as_str) == Some(prefix))
        {
            if let Some(id) = matched.get("id").and_then(Value::as_str) {
                return Ok(Some(id.to_string()));
            }
        }
    }
    Ok(None)
}

/// `getModelInfo(modelStr)` (src/sse/services/model.js).
pub async fn get_model_info(db: &Db, model_str: &str) -> Result<ModelInfo, DbError> {
    let parsed = parse_model(model_str);

    if !parsed.is_alias {
        let model = parsed.model.unwrap_or_default();
        if let Some(prefix) = parsed.provider_alias.as_deref() {
            if let Some(node_id) = resolve_node_prefix(db, prefix).await? {
                return Ok(ModelInfo {
                    provider: Some(node_id),
                    model,
                });
            }
        }
        return Ok(ModelInfo {
            provider: parsed.provider,
            model,
        });
    }

    let alias_name = parsed.model.unwrap_or_default();
    if db.get_combo_by_name(&alias_name).await?.is_some() {
        // `provider: None` signals a combo name to the caller.
        return Ok(ModelInfo {
            provider: None,
            model: alias_name,
        });
    }

    let aliases = db.get_model_aliases().await?;
    let mut info = resolve_model_alias_from_map(&alias_name, &aliases)
        .or_else(|| {
            BUILTIN_MODEL_ALIASES
                .iter()
                .find(|(k, _)| *k == alias_name)
                .map(|(_, target)| {
                    let p = parse_model(target);
                    ModelInfo {
                        provider: p.provider,
                        model: p.model.unwrap_or_default(),
                    }
                })
        })
        .unwrap_or_else(|| ModelInfo {
            provider: Some(infer_provider_from_model_name(&alias_name).to_string()),
            model: alias_name,
        });

    if let Some(ref prov) = info.provider {
        if let Some(node_id) = resolve_node_prefix(db, prov).await? {
            info.provider = Some(node_id);
        }
    }

    fallback_to_claude_oauth(db, info).await
}

/// Bare `claude-*` infers `"anthropic"`. If no active `anthropic` connection exists
/// but an active `claude` OAuth connection does, route to `"claude"`.
async fn fallback_to_claude_oauth(db: &Db, mut info: ModelInfo) -> Result<ModelInfo, DbError> {
    if info.provider.as_deref() != Some("anthropic") {
        return Ok(info);
    }
    let has_anthropic = !db
        .get_provider_connections(ConnectionFilter {
            provider: Some("anthropic".into()),
            is_active: Some(true),
        })
        .await?
        .is_empty();
    if has_anthropic {
        return Ok(info);
    }
    let has_claude = !db
        .get_provider_connections(ConnectionFilter {
            provider: Some("claude".into()),
            is_active: Some(true),
        })
        .await?
        .is_empty();
    if has_claude {
        info.provider = Some("claude".to_string());
    }
    Ok(info)
}

/// `getComboModels(modelStr)`: only matches strings without `/`.
pub async fn get_combo_models(db: &Db, model_str: &str) -> Result<Option<Vec<String>>, DbError> {
    if model_str.contains('/') {
        return Ok(None);
    }
    Ok(db
        .get_combo_by_name(model_str)
        .await?
        .filter(|c| !c.models.is_empty())
        .map(|c| c.models))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_and_infers() {
        let p = parse_model("openai/gpt-4o");
        assert!(!p.is_alias);
        assert_eq!(p.provider.as_deref(), Some("openai"));
        assert_eq!(p.model.as_deref(), Some("gpt-4o"));

        let x = parse_model("xmtp/mimo");
        assert_eq!(x.provider.as_deref(), Some("xiaomi-tokenplan"));

        assert_eq!(infer_provider_from_model_name("gpt-5.4"), "codex");
        assert_eq!(infer_provider_from_model_name("gpt-4o"), "openai");
        assert_eq!(
            infer_provider_from_model_name("claude-sonnet-4"),
            "anthropic"
        );
        assert_eq!(
            infer_provider_from_model_name("us.anthropic.claude-sonnet-4-6"),
            "bedrock"
        );
        assert_eq!(infer_provider_from_model_name("gemini-2.5-flash"), "gemini");
        assert_eq!(
            infer_provider_from_model_name("deepseek-chat"),
            "openrouter"
        );
        assert_eq!(infer_provider_from_model_name("o3-mini"), "openai");
    }

    #[tokio::test]
    async fn resolves_nodes_combos_aliases_and_claude_fallback() {
        let db = Db::open_in_memory().unwrap();
        let node = db
            .create_provider_node(
                json!({"id":"openai-compatible-chat-1","type":"openai-compatible","name":"Local","prefix":"loc","apiType":"chat","baseUrl":"http://localhost:9000/v1"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            )
            .await
            .unwrap();
        let info = get_model_info(&db, "loc/llama3").await.unwrap();
        assert_eq!(info.provider.as_deref(), node["id"].as_str());
        assert_eq!(info.model, "llama3");

        // Combo returns provider=None
        db.create_combo("smart", vec!["openai/gpt-4o".into()], None)
            .await
            .unwrap();
        let cinfo = get_model_info(&db, "smart").await.unwrap();
        assert_eq!(cinfo.provider, None);
        assert_eq!(
            get_combo_models(&db, "smart").await.unwrap(),
            Some(vec!["openai/gpt-4o".into()])
        );

        // Alias
        db.kv_set(
            crate::db::kv::scope::MODEL_ALIASES,
            "quick",
            json!("openai/gpt-4o-mini"),
        )
        .await
        .unwrap();
        let ainfo = get_model_info(&db, "quick").await.unwrap();
        assert_eq!(ainfo.provider.as_deref(), Some("openai"));
        assert_eq!(ainfo.model, "gpt-4o-mini");

        // Bare claude-* falls back to claude OAuth when only claude connection is active
        db.create_provider_connection(
            json!({"provider":"claude","authType":"oauth","accessToken":"sk-ant-oat-1"})
                .as_object()
                .cloned()
                .unwrap(),
        )
        .await
        .unwrap();
        let claude_info = get_model_info(&db, "claude-sonnet-4").await.unwrap();
        assert_eq!(claude_info.provider.as_deref(), Some("claude"));
    }
}

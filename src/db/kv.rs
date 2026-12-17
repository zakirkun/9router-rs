//! Key/value scopes: model aliases, custom models, pricing, disabled models
//! (reference: `src/lib/db/helpers/kvStore.js`, `repos/aliasRepo.js`,
//! `repos/disabledModelsRepo.js`, `repos/pricingRepo.js`).

use crate::db::{parse_json, Db, DbError};
use rusqlite::{params, OptionalExtension};
use serde_json::{Map, Value};

/// Well-known kv scopes.
pub mod scope {
    pub const MODEL_ALIASES: &str = "modelAliases";
    pub const CUSTOM_MODELS: &str = "customModels";
    pub const MITM_ALIAS: &str = "mitmAlias";
    pub const PRICING: &str = "pricing";
    pub const DISABLED_MODELS: &str = "disabledModels";
    pub const SETTINGS_META: &str = "settingsMeta";
}

impl Db {
    /// All entries of a scope as an object (`makeKv(scope).getAll()`).
    pub async fn kv_get_all(&self, scope: &str) -> Result<Map<String, Value>, DbError> {
        let scope = scope.to_string();
        self.call(move |c| {
            let mut stmt = c.prepare("SELECT key, value FROM kv WHERE scope = ?1")?;
            let rows = stmt.query_map([&scope], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut out = Map::new();
            for r in rows {
                let (k, v) = r?;
                out.insert(k, parse_json(Some(v), Value::Null));
            }
            Ok(out)
        })
        .await
    }

    /// One entry (`makeKv(scope).get(key)`).
    pub async fn kv_get(&self, scope: &str, key: &str) -> Result<Option<Value>, DbError> {
        let (scope, key) = (scope.to_string(), key.to_string());
        self.call(move |c| {
            let v: Option<String> = c
                .query_row(
                    "SELECT value FROM kv WHERE scope = ?1 AND key = ?2",
                    params![scope, key],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(v.map(|s| parse_json(Some(s), Value::Null)))
        })
        .await
    }

    /// Upsert (`makeKv(scope).set(key, value)`).
    pub async fn kv_set(&self, scope: &str, key: &str, value: Value) -> Result<(), DbError> {
        let (scope, key) = (scope.to_string(), key.to_string());
        self.call(move |c| {
            c.execute(
                "INSERT INTO kv(scope, key, value) VALUES(?1, ?2, ?3) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                params![scope, key, serde_json::to_string(&value)?],
            )?;
            Ok(())
        })
        .await
    }

    /// Delete (`makeKv(scope).remove(key)`).
    pub async fn kv_remove(&self, scope: &str, key: &str) -> Result<(), DbError> {
        let (scope, key) = (scope.to_string(), key.to_string());
        self.call(move |c| {
            c.execute(
                "DELETE FROM kv WHERE scope = ?1 AND key = ?2",
                params![scope, key],
            )?;
            Ok(())
        })
        .await
    }

    /// `getModelAliases()` → `{ alias: "provider/model" | {provider, model} }`.
    pub async fn get_model_aliases(&self) -> Result<Map<String, Value>, DbError> {
        self.kv_get_all(scope::MODEL_ALIASES).await
    }

    /// `getCustomModels()` → list of custom model objects.
    pub async fn get_custom_models(&self) -> Result<Vec<Value>, DbError> {
        Ok(self
            .kv_get_all(scope::CUSTOM_MODELS)
            .await?
            .into_iter()
            .map(|(_, v)| v)
            .collect())
    }

    /// `getMitmAliases()` → `{ tool: { sourceModel: targetModel } }`.
    pub async fn get_mitm_aliases(&self) -> Result<Map<String, Value>, DbError> {
        self.kv_get_all(scope::MITM_ALIAS).await
    }

    /// `setMitmAlias(tool, aliases)` (`kv` scope `mitmAlias`).
    pub async fn set_mitm_alias(&self, tool: &str, value: Value) -> Result<(), DbError> {
        self.kv_set(scope::MITM_ALIAS, tool, value).await
    }

    /// `getDisabledModels()` → `{ providerAlias: [ids] }`.
    pub async fn get_disabled_models(&self) -> Result<Map<String, Value>, DbError> {
        self.kv_get_all(scope::DISABLED_MODELS).await
    }

    /// `addCustomModel(entry)` (`kv` scope `customModels`, key = `providerAlias|id|type`),
    /// merging over existing entry fields transactionally.
    pub async fn add_custom_model(&self, entry: Value) -> Result<Value, DbError> {
        let pa = entry
            .get("providerAlias")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let ty = entry
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("llm")
            .to_string();
        if pa.is_empty() || id.is_empty() {
            return Err(DbError::Invalid("providerAlias and id required".into()));
        }
        let key = format!("{pa}|{id}|{ty}");
        let merged = if let Some(Value::Object(mut existing)) =
            self.kv_get(scope::CUSTOM_MODELS, &key).await?
        {
            if let Value::Object(new_map) = entry {
                for (k, v) in new_map {
                    existing.insert(k, v);
                }
            }
            Value::Object(existing)
        } else {
            entry
        };
        self.kv_set(scope::CUSTOM_MODELS, &key, merged.clone())
            .await?;
        Ok(merged)
    }

    /// `deleteCustomModel({ providerAlias, id, type })`.
    pub async fn delete_custom_model(
        &self,
        provider_alias: &str,
        id: &str,
        model_type: &str,
    ) -> Result<(), DbError> {
        let key = format!("{provider_alias}|{id}|{model_type}");
        self.kv_remove(scope::CUSTOM_MODELS, &key).await
    }

    /// `disableModels(providerAlias, ids)` — unions into existing disabled list.
    pub async fn disable_models(
        &self,
        provider_alias: &str,
        ids: Vec<String>,
    ) -> Result<Vec<String>, DbError> {
        let pa = provider_alias.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE scope = 'disabledModels' AND key = ?1",
                    [&pa],
                    |r| r.get(0),
                )
                .optional()?;
            let mut list: Vec<String> = parse_json(existing, Value::Array(Vec::new()))
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            for id in ids {
                if !id.is_empty() && !list.contains(&id) {
                    list.push(id);
                }
            }
            tx.execute(
                "INSERT INTO kv(scope, key, value) VALUES('disabledModels', ?1, ?2) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                params![pa, serde_json::to_string(&list)?],
            )?;
            tx.commit()?;
            Ok(list)
        })
        .await
    }

    /// `enableModels(providerAlias, ids)` — if `ids` is empty, clears all disabled for that provider.
    pub async fn enable_models(
        &self,
        provider_alias: &str,
        ids: Vec<String>,
    ) -> Result<(), DbError> {
        let pa = provider_alias.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            if ids.is_empty() {
                tx.execute(
                    "DELETE FROM kv WHERE scope = 'disabledModels' AND key = ?1",
                    [&pa],
                )?;
            } else {
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT value FROM kv WHERE scope = 'disabledModels' AND key = ?1",
                        [&pa],
                        |r| r.get(0),
                    )
                    .optional()?;
                let mut list: Vec<String> = parse_json(existing, Value::Array(Vec::new()))
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                list.retain(|x| !ids.contains(x));
                if list.is_empty() {
                    tx.execute(
                        "DELETE FROM kv WHERE scope = 'disabledModels' AND key = ?1",
                        [&pa],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO kv(scope, key, value) VALUES('disabledModels', ?1, ?2) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                        params![pa, serde_json::to_string(&list)?],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn kv_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        db.kv_set(scope::MODEL_ALIASES, "fast", json!("openai/gpt-4o-mini"))
            .await
            .unwrap();
        assert_eq!(
            db.get_model_aliases().await.unwrap()["fast"],
            json!("openai/gpt-4o-mini")
        );
        assert_eq!(
            db.kv_get(scope::MODEL_ALIASES, "fast").await.unwrap(),
            Some(json!("openai/gpt-4o-mini"))
        );
        db.kv_remove(scope::MODEL_ALIASES, "fast").await.unwrap();
        assert!(db.get_model_aliases().await.unwrap().is_empty());
    }
}

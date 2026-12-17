//! Key/value scopes: model aliases, custom models, pricing, disabled models
//! (reference: `src/lib/db/helpers/kvStore.js`, `repos/aliasRepo.js`,
//! `repos/disabledModelsRepo.js`, `repos/pricingRepo.js`).

use crate::db::{parse_json, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};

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
        let (scope, key) = (strip_nul(scope), strip_nul(key));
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
        let (scope, key) = (strip_nul(scope), strip_nul(key));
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
        let (scope, key) = (strip_nul(scope), strip_nul(key));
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

    /// `getDisabledByProvider(providerAlias)` → list of disabled model ids.
    pub async fn get_disabled_by_provider(
        &self,
        provider_alias: &str,
    ) -> Result<Vec<String>, DbError> {
        let val = self.kv_get(scope::DISABLED_MODELS, provider_alias).await?;
        Ok(val
            .and_then(|v| v.as_array().cloned())
            .map(|a| {
                a.into_iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// `addCustomModel(entry)` (`kv` scope `customModels`, key = `providerAlias|id|type`),
    /// atomically merging over existing entry fields inside a single transaction
    /// (reference: `aliasRepo.js:34-68`).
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
            .filter(|s| !s.is_empty())
            .unwrap_or("llm")
            .to_string();
        if pa.is_empty() || id.is_empty() {
            return Err(DbError::Invalid("providerAlias and id required".into()));
        }
        let key = strip_nul(&format!("{pa}|{id}|{ty}"));
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let caps = entry
            .get("caps")
            .filter(|v| crate::translator::concerns::truthy(Some(v)))
            .cloned();
        let transport = entry
            .get("transport")
            .filter(|v| crate::translator::concerns::truthy(Some(v)))
            .cloned();
        let clean_upstream = entry
            .get("upstreamModelId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let extra_fields: Vec<(String, Value)> = entry
            .as_object()
            .map(|m| {
                m.iter()
                    .filter(|(k, v)| {
                        !matches!(
                            k.as_str(),
                            "providerAlias"
                                | "id"
                                | "type"
                                | "name"
                                | "caps"
                                | "transport"
                                | "upstreamModelId"
                        ) && !v.is_null()
                    })
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();

        self.call(move |c| {
            let tx = c.transaction()?;
            let existing_raw: Option<String> = tx
                .query_row(
                    "SELECT value FROM kv WHERE scope = 'customModels' AND key = ?1",
                    [&key],
                    |r| r.get(0),
                )
                .optional()?;

            let result = if let Some(raw) = existing_raw {
                let mut next = match parse_json(Some(raw), json!({})) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                if let Some(n) = name {
                    next.insert("name".into(), json!(n));
                }
                if let Some(cval) = caps {
                    next.insert("caps".into(), cval);
                }
                if let Some(tr) = transport {
                    next.insert("transport".into(), tr);
                }
                if let Some(up) = clean_upstream {
                    next.insert("upstreamModelId".into(), json!(up));
                }
                for (k, v) in extra_fields {
                    next.insert(k, v);
                }
                let val = Value::Object(next);
                tx.execute(
                    "UPDATE kv SET value = ?1 WHERE scope = 'customModels' AND key = ?2",
                    params![serde_json::to_string(&val)?, key],
                )?;
                val
            } else {
                let mut next = Map::new();
                next.insert("providerAlias".into(), json!(pa));
                next.insert("id".into(), json!(id));
                next.insert("type".into(), json!(ty));
                next.insert("name".into(), json!(name.unwrap_or(id)));
                if let Some(cval) = caps {
                    next.insert("caps".into(), cval);
                }
                if let Some(tr) = transport {
                    next.insert("transport".into(), tr);
                }
                if let Some(up) = clean_upstream {
                    next.insert("upstreamModelId".into(), json!(up));
                }
                for (k, v) in extra_fields {
                    next.insert(k, v);
                }
                let val = Value::Object(next);
                tx.execute(
                    "INSERT INTO kv(scope, key, value) VALUES('customModels', ?1, ?2)",
                    params![key, serde_json::to_string(&val)?],
                )?;
                val
            };
            tx.commit()?;
            Ok(result)
        })
        .await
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
        let pa = strip_nul(provider_alias);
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
        let pa = strip_nul(provider_alias);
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

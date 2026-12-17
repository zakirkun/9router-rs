//! Pricing overrides repository (`kv` scope `pricing`)
//! (reference: `src/lib/db/repos/pricingRepo.js`).

use crate::db::kv::scope;
use crate::db::{parse_json, strip_nul, Db, DbError};
use crate::pricing::{
    calculate_cost_from_tokens, default_provider_pricing, resolve_default_pricing, ModelPricing,
};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};

impl Db {
    /// Raw user pricing overrides stored in `kv` scope `pricing`.
    pub async fn get_user_pricing(&self) -> Result<Map<String, Value>, DbError> {
        self.kv_get_all(scope::PRICING).await
    }

    /// Merged pricing table (`PROVIDER_PRICING` + SQLite overrides) matching `getPricing()`.
    pub async fn get_pricing(&self) -> Result<Value, DbError> {
        let user = self.get_user_pricing().await?;
        let mut merged = Map::new();

        for (provider, models) in default_provider_pricing() {
            let mut prov_map = Map::new();
            for (model, rate) in models {
                prov_map.insert(model.clone(), serde_json::to_value(rate)?);
            }
            if let Some(Value::Object(u_models)) = user.get(provider) {
                for (model, u_rate) in u_models {
                    if let (Some(Value::Object(existing)), Some(u_obj)) =
                        (prov_map.get_mut(model), u_rate.as_object())
                    {
                        for (k, v) in u_obj {
                            existing.insert(k.clone(), v.clone());
                        }
                    } else {
                        prov_map.insert(model.clone(), u_rate.clone());
                    }
                }
            }
            merged.insert(provider.clone(), Value::Object(prov_map));
        }

        for (provider, u_val) in user {
            if let Value::Object(u_models) = u_val {
                if let Some(Value::Object(prov_map)) = merged.get_mut(&provider) {
                    for (model, u_rate) in u_models {
                        prov_map.entry(model).or_insert(u_rate);
                    }
                } else {
                    merged.insert(provider, Value::Object(u_models));
                }
            }
        }

        Ok(Value::Object(merged))
    }

    /// Resolve effective pricing for `(provider, model)` checking user SQLite overrides first.
    pub async fn get_pricing_for_model(
        &self,
        provider: Option<&str>,
        model: &str,
    ) -> Result<Option<ModelPricing>, DbError> {
        if model.is_empty() {
            return Ok(None);
        }
        if let Some(prov) = provider {
            if let Some(Value::Object(models)) = self.kv_get(scope::PRICING, prov).await? {
                if let Some(val) = models.get(model) {
                    if let Some(p) = ModelPricing::from_value(val) {
                        return Ok(Some(p));
                    }
                }
            }
        }
        Ok(resolve_default_pricing(provider, model))
    }

    /// Synchronous helper usable inside an existing SQLite transaction (`save_request_usage`).
    pub(crate) fn calculate_cost_sync(
        conn: &rusqlite::Connection,
        provider: Option<&str>,
        model: Option<&str>,
        tokens: &Map<String, Value>,
    ) -> f64 {
        let Some(model_str) = model.filter(|m| !m.is_empty()) else {
            return 0.0;
        };
        if tokens.is_empty() {
            return 0.0;
        }
        if let Some(prov) = provider.filter(|p| !p.is_empty()) {
            let row: Option<String> = conn
                .query_row(
                    "SELECT value FROM kv WHERE scope = 'pricing' AND key = ?1",
                    [prov],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(Value::Object(models)) = row.map(|s| parse_json(Some(s), json!({}))) {
                if let Some(val) = models.get(model_str) {
                    if let Some(p) = ModelPricing::from_value(val) {
                        return calculate_cost_from_tokens(tokens, &p);
                    }
                }
            }
        }
        let Some(p) = resolve_default_pricing(provider, model_str) else {
            return 0.0;
        };
        calculate_cost_from_tokens(tokens, &p)
    }

    /// Atomic per-provider merge (`updatePricing`).
    pub async fn update_pricing(
        &self,
        pricing_data: Map<String, Value>,
    ) -> Result<Map<String, Value>, DbError> {
        self.call(move |c| {
            let tx = c.transaction()?;
            for (provider, models_val) in pricing_data {
                let Some(models_obj) = models_val.as_object() else {
                    continue;
                };
                let row: Option<String> = tx
                    .query_row(
                        "SELECT value FROM kv WHERE scope = 'pricing' AND key = ?1",
                        [&provider],
                        |r| r.get(0),
                    )
                    .optional()?;
                let mut current = match parse_json(row, json!({})) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                };
                for (model, rate) in models_obj {
                    current.insert(model.clone(), rate.clone());
                }
                tx.execute(
                    "INSERT INTO kv(scope, key, value) VALUES('pricing', ?1, ?2) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                    params![strip_nul(&provider), serde_json::to_string(&Value::Object(current))?],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.get_user_pricing().await
    }

    /// Reset pricing for one model or an entire provider (`resetPricing`).
    pub async fn reset_pricing(
        &self,
        provider: &str,
        model: Option<&str>,
    ) -> Result<Map<String, Value>, DbError> {
        let provider = provider.to_string();
        let model = model.map(str::to_string);
        self.call(move |c| {
            let tx = c.transaction()?;
            match model {
                None => {
                    tx.execute(
                        "DELETE FROM kv WHERE scope = 'pricing' AND key = ?1",
                        [&provider],
                    )?;
                }
                Some(m) => {
                    let row: Option<String> = tx
                        .query_row(
                            "SELECT value FROM kv WHERE scope = 'pricing' AND key = ?1",
                            [&provider],
                            |r| r.get(0),
                        )
                        .optional()?;
                    let mut current = match parse_json(row, json!({})) {
                        Value::Object(map) => map,
                        _ => Map::new(),
                    };
                    current.remove(&m);
                    if current.is_empty() {
                        tx.execute(
                            "DELETE FROM kv WHERE scope = 'pricing' AND key = ?1",
                            [&provider],
                        )?;
                    } else {
                        tx.execute(
                            "INSERT INTO kv(scope, key, value) VALUES('pricing', ?1, ?2) ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![provider, serde_json::to_string(&Value::Object(current))?],
                        )?;
                    }
                }
            }
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.get_user_pricing().await
    }

    /// Clear all user pricing overrides (`resetAllPricing`).
    pub async fn reset_all_pricing(&self) -> Result<(), DbError> {
        self.call(|c| {
            c.execute("DELETE FROM kv WHERE scope = 'pricing'", [])?;
            Ok(())
        })
        .await
    }
}

//! Per-API-key access control and usage limits for `/v1/*`
//! (reference: `src/sse/services/keyAccess.js`).

use crate::auth::api_key::{
    extract_client_api_key, key_access_denied_message, limit_period_bounds,
};
use crate::db::api_keys::{is_expired, ApiKey};
use crate::db::{Db, DbError};
use crate::error::{error_response, json_response};
use crate::registry;
use crate::routing::model::{get_combo_models, get_model_info};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Value};
use std::collections::HashSet;

#[derive(Debug, Clone)]
struct AllowSets {
    combos: HashSet<String>,
    models: HashSet<String>,
    providers: HashSet<String>,
}

/// Access/limit context for a single request (`getKeyAccessContext`).
pub struct KeyAccessContext {
    pub key_name: String,
    pub restricted: bool,
    pub denied: Option<Response>,
    allow: Vec<String>,
    sets: Option<AllowSets>,
}

fn canonical_model(provider: &str, model: &str) -> String {
    format!("{provider}/{model}").to_ascii_lowercase()
}

fn key_limit_response(
    status: u16,
    err_type: &str,
    code: &str,
    message: &str,
    retry_after_secs: Option<i64>,
) -> Response {
    let mut headers = vec![
        ("access-control-allow-origin".to_string(), "*".to_string()),
        ("x-should-retry".to_string(), "false".to_string()),
    ];
    if let Some(secs) = retry_after_secs {
        headers.push(("retry-after".to_string(), secs.to_string()));
    }
    json_response(
        status,
        &json!({ "type": "error", "error": { "type": err_type, "code": code, "message": message } }),
        &headers,
    )
}

/// `formatLimitAmount(type, n)` (`src/shared/utils/keyLimits.js:54-61`):
/// `"$3.20"` for USD cost limits, `"1.2M tokens"` for token limits.
fn format_limit_amount(limit_type: &str, value: f64) -> String {
    let v = if value.is_finite() { value } else { 0.0 };
    if limit_type == "tokens" {
        let abs = v.abs();
        let compact = if abs >= 1_000_000_000.0 {
            format_compact(v / 1_000_000_000.0, "B")
        } else if abs >= 1_000_000.0 {
            format_compact(v / 1_000_000.0, "M")
        } else if abs >= 1_000.0 {
            format_compact(v / 1_000.0, "K")
        } else {
            format!("{}", v.round() as i64)
        };
        return format!("{compact} tokens");
    }
    let rounded = (v * 100.0).round() / 100.0;
    if rounded < 0.0 {
        format!("-${:.2}", rounded.abs())
    } else {
        format!("${rounded:.2}")
    }
}

fn format_compact(scaled: f64, suffix: &str) -> String {
    let one_dec = (scaled * 10.0).round() / 10.0;
    if (one_dec.fract()).abs() < 1e-9 {
        format!("{}{suffix}", one_dec as i64)
    } else {
        format!("{one_dec:.1}{suffix}")
    }
}

async fn check_key_limits(db: &Db, record: &ApiKey) -> Result<Option<Response>, DbError> {
    let name = record.name.as_deref().unwrap_or(&record.id);
    if is_expired(record.expires_at.as_deref()) {
        let exp = record.expires_at.as_deref().unwrap_or("");
        return Ok(Some(key_limit_response(
            401,
            "authentication_error",
            "key_expired",
            &format!("API key \"{name}\" expired at {exp}."),
            None,
        )));
    }
    let Some(limit) = &record.limit else {
        return Ok(None);
    };
    let (start_iso, end_iso) = limit_period_bounds(&limit.reset);
    let (cost, tokens) = db.get_api_key_period_usage(&record.key, start_iso).await?;
    let used = if limit.limit_type == "tokens" {
        tokens as f64
    } else {
        cost
    };
    if used < limit.value {
        return Ok(None);
    }
    let period = if limit.reset == "never" {
        "total"
    } else {
        limit.reset.as_str()
    };
    let tail = match &end_iso {
        Some(ts) => format!(" Resets at {ts}."),
        None => " Raise the limit in the dashboard to continue.".to_string(),
    };
    let retry_after = end_iso
        .as_deref()
        .and_then(crate::util::parse_iso_ms)
        .map(|end_ms| {
            let now_ms = chrono::Utc::now().timestamp_millis();
            ((end_ms - now_ms) as f64 / 1000.0).ceil().max(1.0) as i64
        });
    let limit_fmt = format_limit_amount(&limit.limit_type, limit.value);
    let used_fmt = format_limit_amount(&limit.limit_type, used);
    let msg = format!(
        "API key \"{name}\" reached its {period} limit of {limit_fmt} ({used_fmt} used).{tail}"
    );
    Ok(Some(key_limit_response(
        429,
        "rate_limit_error",
        "quota_exceeded",
        &msg,
        retry_after,
    )))
}

/// Resolve the key access/limit context for a request; `None` if unrestricted & within limits.
pub async fn get_key_access_context(
    db: &Db,
    headers: &HeaderMap,
    query: Option<&str>,
) -> Result<Option<KeyAccessContext>, DbError> {
    let Some(api_key) = extract_client_api_key(headers, query) else {
        return Ok(None);
    };
    let Some(record) = db.get_api_key_by_key(&api_key).await? else {
        return Ok(None);
    };
    let org_denied = match record.organization_id.as_deref() {
        Some(org_id) if !org_id.is_empty() => {
            if db.is_organization_active(org_id).await? {
                None
            } else {
                let name = record.name.as_deref().unwrap_or(&record.id);
                Some(key_limit_response(
                    401,
                    "authentication_error",
                    "org_disabled",
                    &format!("API key \"{name}\" belongs to a disabled organization."),
                    None,
                ))
            }
        }
        _ => None,
    };
    let denied = match org_denied {
        Some(resp) => Some(resp),
        None => check_key_limits(db, &record).await?,
    };
    let restricted = record.access.restricted;
    if !restricted && denied.is_none() {
        return Ok(None);
    }
    Ok(Some(KeyAccessContext {
        key_name: record.name.unwrap_or(record.id),
        restricted,
        denied,
        allow: record.access.allow,
        sets: None,
    }))
}

impl KeyAccessContext {
    async fn allow_sets(&mut self, db: &Db) -> Result<&AllowSets, DbError> {
        if self.sets.is_none() {
            let combo_names: HashSet<String> = db
                .get_combos()
                .await?
                .into_iter()
                .map(|c| c.name.to_ascii_lowercase())
                .collect();
            let mut combos = HashSet::new();
            let mut models = HashSet::new();
            let mut providers = HashSet::new();
            for entry in &self.allow {
                let lower = entry.to_ascii_lowercase();
                if combo_names.contains(&lower) {
                    combos.insert(lower);
                    continue;
                }
                let info = get_model_info(db, entry).await?;
                if let Some(p) = info.provider {
                    if !info.model.is_empty() {
                        models.insert(canonical_model(&p, &info.model));
                    }
                }
                if !entry.contains('/') {
                    providers.insert(registry::resolve_provider_alias(entry).to_ascii_lowercase());
                }
            }
            self.sets = Some(AllowSets {
                combos,
                models,
                providers,
            });
        }
        Ok(match self.sets.as_ref() {
            Some(s) => s,
            None => return Err(DbError::Invalid("allow sets missing".into())),
        })
    }

    /// `enforceKeyAccess(ctx, requested)` for chat/combo endpoints.
    pub async fn enforce(&mut self, db: &Db, requested: &str) -> Result<Option<Response>, DbError> {
        if let Some(resp) = self.denied.take() {
            return Ok(Some(resp));
        }
        if !self.restricted {
            return Ok(None);
        }
        let is_combo = get_combo_models(db, requested).await?.is_some();
        let allowed = if is_combo {
            let sets = self.allow_sets(db).await?;
            sets.combos.contains(&requested.to_ascii_lowercase())
        } else {
            let info = get_model_info(db, requested).await?;
            let sets = self.allow_sets(db).await?;
            match info.provider {
                None => sets.combos.contains(&requested.to_ascii_lowercase()),
                Some(p) => sets.models.contains(&canonical_model(&p, &info.model)),
            }
        };
        if allowed {
            Ok(None)
        } else {
            Ok(Some(error_response(
                403,
                &key_access_denied_message(requested),
                &[],
            )))
        }
    }

    /// `enforceKeyAccessResolved(ctx, requested, provider, model)` for single-model endpoints.
    pub async fn enforce_resolved(
        &mut self,
        db: &Db,
        requested: &str,
        provider: &str,
        model: &str,
    ) -> Result<Option<Response>, DbError> {
        if let Some(resp) = self.denied.take() {
            return Ok(Some(resp));
        }
        if !self.restricted {
            return Ok(None);
        }
        let label = if !requested.is_empty() {
            requested.to_string()
        } else if !provider.is_empty() {
            format!("{provider}/{model}")
        } else {
            String::new()
        };
        if provider.is_empty() || model.is_empty() {
            return Ok(Some(error_response(
                403,
                &key_access_denied_message(&label),
                &[],
            )));
        }
        let sets = self.allow_sets(db).await?;
        if sets.models.contains(&canonical_model(provider, model)) {
            Ok(None)
        } else {
            Ok(Some(error_response(
                403,
                &key_access_denied_message(&label),
                &[],
            )))
        }
    }

    /// `enforceKeyAccessProvider(ctx, provider)` for search/fetch/media endpoints.
    pub async fn enforce_provider(
        &mut self,
        db: &Db,
        provider: &str,
    ) -> Result<Option<Response>, DbError> {
        if let Some(resp) = self.denied.take() {
            return Ok(Some(resp));
        }
        if !self.restricted {
            return Ok(None);
        }
        if provider.is_empty() {
            return Ok(Some(error_response(
                403,
                &key_access_denied_message(provider),
                &[],
            )));
        }
        let is_combo = get_combo_models(db, provider).await?.is_some();
        let canonical = registry::resolve_provider_alias(provider).to_ascii_lowercase();
        let sets = self.allow_sets(db).await?;
        let allowed = if is_combo {
            sets.combos.contains(&provider.to_ascii_lowercase())
        } else {
            sets.providers.contains(&canonical)
                || sets
                    .models
                    .iter()
                    .any(|m| m.starts_with(&format!("{canonical}/")))
        };
        if allowed {
            Ok(None)
        } else {
            Ok(Some(error_response(
                403,
                &key_access_denied_message(provider),
                &[],
            )))
        }
    }

    /// `filterAdapterModels(ctx, models)` so restricted API keys never silently route
    /// to disallowed capacity-adapter fallback models (matches `isModelStringAllowed`).
    pub async fn filter_adapter_models(
        &mut self,
        db: &Db,
        models: Vec<String>,
    ) -> Result<Vec<String>, DbError> {
        if !self.restricted {
            return Ok(models);
        }
        let sets = self.allow_sets(db).await?.clone();
        let mut out = Vec::new();
        for m in models {
            let info = get_model_info(db, &m).await?;
            let ok = match info.provider {
                None => sets.combos.contains(&m.to_ascii_lowercase()),
                Some(p) => sets.models.contains(&canonical_model(&p, &info.model)),
            };
            if ok {
                out.push(m);
            }
        }
        Ok(out)
    }

    /// `filterModelsListForKey(ctx, list)` for `GET /v1/models`.
    pub async fn filter_models(
        &mut self,
        db: &Db,
        list: Vec<Value>,
    ) -> Result<Vec<Value>, DbError> {
        if !self.restricted {
            return Ok(list);
        }
        let sets = self.allow_sets(db).await?.clone();
        let mut out = Vec::new();
        for entry in list {
            let Some(id) = entry.get("id").and_then(Value::as_str) else {
                continue;
            };
            if entry.get("owned_by").and_then(Value::as_str) == Some("combo") {
                if sets.combos.contains(&id.to_ascii_lowercase()) {
                    out.push(entry);
                }
                continue;
            }
            let info = get_model_info(db, id).await?;
            let Some(p) = info.provider else { continue };
            let kind = entry.get("kind").and_then(Value::as_str).unwrap_or("");
            if matches!(kind, "webSearch" | "webFetch") {
                if sets.providers.contains(&p.to_ascii_lowercase()) {
                    out.push(entry);
                }
                continue;
            }
            if sets.models.contains(&canonical_model(&p, &info.model)) {
                out.push(entry);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::api_keys::KeyAccess;

    #[tokio::test]
    async fn restricted_key_allows_only_listed_model() {
        let db = Db::open_in_memory().unwrap();
        let mut k = db
            .insert_api_key("r", "sk-test-1", "m", None, None)
            .await
            .unwrap();
        k.access = KeyAccess {
            restricted: true,
            allow: vec!["openai/gpt-4o".into()],
        };
        db.update_api_key(k).await.unwrap();

        let mut h = HeaderMap::new();
        h.insert("authorization", "Bearer sk-test-1".parse().unwrap());
        let mut ctx = get_key_access_context(&db, &h, None)
            .await
            .unwrap()
            .unwrap();
        assert!(ctx.enforce(&db, "openai/gpt-4o").await.unwrap().is_none());
        let denied = ctx
            .enforce(&db, "openai/gpt-4o-mini")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(denied.status(), 403);
    }
}

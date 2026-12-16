//! Usage history persistence (reference: `saveRequestUsage` in `src/lib/db/repos/usageRepo.js`).

use crate::db::{now_iso, parse_json, Db, DbError};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};

/// One usage record (`saveRequestUsage(entry)`).
#[derive(Debug, Clone, Default)]
pub struct UsageEntry {
    pub timestamp: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub connection_id: Option<String>,
    pub api_key: Option<String>,
    pub endpoint: Option<String>,
    pub tokens: Map<String, Value>,
    pub cost: f64,
    pub status: Option<String>,
}

fn tok(tokens: &Map<String, Value>, a: &str, b: &str) -> i64 {
    let get = |k: &str| tokens.get(k).and_then(Value::as_f64).filter(|f| *f != 0.0);
    get(a).or_else(|| get(b)).map(|f| f as i64).unwrap_or(0)
}

/// Local-time `YYYY-MM-DD` of an ISO timestamp (`getLocalDateKey`).
fn local_date_key(ts: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .map(|d| {
            d.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|_| chrono::Local::now().format("%Y-%m-%d").to_string())
}

fn add_counter(
    target: &mut Map<String, Value>,
    key: &str,
    prompt: i64,
    completion: i64,
    cached: i64,
    cost: f64,
    meta: Option<Map<String, Value>>,
) {
    let slot = target.entry(key.to_string()).or_insert_with(|| {
        json!({ "requests": 0, "promptTokens": 0, "completionTokens": 0, "cachedTokens": 0, "cost": 0 })
    });
    if let Some(obj) = slot.as_object_mut() {
        let add_i = |o: &mut Map<String, Value>, k: &str, n: i64| {
            let cur = o.get(k).and_then(Value::as_i64).unwrap_or(0);
            o.insert(k.into(), json!(cur + n));
        };
        add_i(obj, "requests", 1);
        add_i(obj, "promptTokens", prompt);
        add_i(obj, "completionTokens", completion);
        add_i(obj, "cachedTokens", cached);
        let c = obj.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
        obj.insert("cost".into(), json!(c + cost));
        if let Some(m) = meta {
            for (k, v) in m {
                obj.insert(k, v);
            }
        }
    }
}

fn sub_map<'a>(day: &'a mut Map<String, Value>, key: &str) -> Option<&'a mut Map<String, Value>> {
    if !day.get(key).is_some_and(Value::is_object) {
        day.insert(key.into(), json!({}));
    }
    day.get_mut(key).and_then(Value::as_object_mut)
}

/// `aggregateEntryToDay(day, entry)`.
fn aggregate(day: &mut Map<String, Value>, e: &UsageEntry) {
    let prompt = tok(&e.tokens, "prompt_tokens", "input_tokens");
    let completion = tok(&e.tokens, "completion_tokens", "output_tokens");
    let cached = tok(&e.tokens, "cached_tokens", "cache_read_input_tokens");
    let bump = |day: &mut Map<String, Value>, k: &str, n: f64| {
        let cur = day.get(k).and_then(Value::as_f64).unwrap_or(0.0);
        let v = cur + n;
        day.insert(
            k.into(),
            if v.fract() == 0.0 {
                json!(v as i64)
            } else {
                json!(v)
            },
        );
    };
    bump(day, "requests", 1.0);
    bump(day, "promptTokens", prompt as f64);
    bump(day, "completionTokens", completion as f64);
    bump(day, "cachedTokens", cached as f64);
    bump(day, "cost", e.cost);

    let model = e.model.clone().unwrap_or_default();
    let provider_meta = |extra: &[(&str, Value)]| {
        let mut m = Map::new();
        m.insert("rawModel".into(), json!(e.model));
        m.insert("provider".into(), json!(e.provider));
        for (k, v) in extra {
            m.insert((*k).to_string(), v.clone());
        }
        m
    };
    if let Some(p) = e.provider.as_deref().filter(|p| !p.is_empty()) {
        if let Some(t) = sub_map(day, "byProvider") {
            add_counter(t, p, prompt, completion, cached, e.cost, None);
        }
    }
    let model_key = match e.provider.as_deref().filter(|p| !p.is_empty()) {
        Some(p) => format!("{model}|{p}"),
        None => model.clone(),
    };
    if let Some(t) = sub_map(day, "byModel") {
        add_counter(
            t,
            &model_key,
            prompt,
            completion,
            cached,
            e.cost,
            Some(provider_meta(&[])),
        );
    }
    if let Some(conn) = e.connection_id.as_deref().filter(|c| !c.is_empty()) {
        if let Some(t) = sub_map(day, "byAccount") {
            add_counter(
                t,
                conn,
                prompt,
                completion,
                cached,
                e.cost,
                Some(provider_meta(&[])),
            );
        }
    }
    let provider = e
        .provider
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let ak = e
        .api_key
        .clone()
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| "local-no-key".into());
    if let Some(t) = sub_map(day, "byApiKey") {
        add_counter(
            t,
            &format!("{ak}|{model}|{provider}"),
            prompt,
            completion,
            cached,
            e.cost,
            Some(provider_meta(&[("apiKey", json!(e.api_key))])),
        );
    }
    let endpoint = e
        .endpoint
        .clone()
        .filter(|x| !x.is_empty())
        .unwrap_or_else(|| "Unknown".into());
    if let Some(t) = sub_map(day, "byEndpoint") {
        let mut meta = Map::new();
        meta.insert("endpoint".into(), json!(endpoint));
        meta.insert("rawModel".into(), json!(e.model));
        meta.insert("provider".into(), json!(e.provider));
        add_counter(
            t,
            &format!("{endpoint}|{model}|{provider}"),
            prompt,
            completion,
            cached,
            e.cost,
            Some(meta),
        );
    }
}

impl Db {
    /// `saveRequestUsage(entry)`: insert history (deduped) + update the daily rollup.
    pub async fn save_request_usage(&self, mut entry: UsageEntry) -> Result<(), DbError> {
        if entry.timestamp.is_none() {
            entry.timestamp = Some(now_iso());
        }
        self.call(move |c| {
            let ts = entry.timestamp.clone().unwrap_or_default();
            let prompt = tok(&entry.tokens, "prompt_tokens", "input_tokens");
            let completion = tok(&entry.tokens, "completion_tokens", "output_tokens");
            let tx = c.transaction()?;
            let existing: Option<(i64, Option<String>)> = tx
                .query_row(
                    "SELECT id, endpoint FROM usageHistory
                     WHERE timestamp = ?1 AND COALESCE(provider, '') = COALESCE(?2, '') AND COALESCE(model, '') = COALESCE(?3, '')
                       AND COALESCE(connectionId, '') = COALESCE(?4, '') AND COALESCE(apiKey, '') = COALESCE(?5, '')
                       AND promptTokens = ?6 AND completionTokens = ?7 ORDER BY id DESC LIMIT 1",
                    params![ts, entry.provider, entry.model, entry.connection_id, entry.api_key, prompt, completion],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((id, ep)) = existing {
                if ep.is_none() && entry.endpoint.is_some() {
                    tx.execute("UPDATE usageHistory SET endpoint = ?1 WHERE id = ?2", params![entry.endpoint, id])?;
                }
                tx.commit()?;
                return Ok(());
            }
            tx.execute(
                "INSERT INTO usageHistory(timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens, meta) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    ts,
                    entry.provider,
                    entry.model,
                    entry.connection_id,
                    entry.api_key,
                    entry.endpoint,
                    prompt,
                    completion,
                    entry.cost,
                    entry.status.clone().unwrap_or_else(|| "ok".into()),
                    serde_json::to_string(&Value::Object(entry.tokens.clone()))?,
                    "{}"
                ],
            )?;
            let date_key = local_date_key(&ts);
            let row: Option<String> = tx
                .query_row("SELECT data FROM usageDaily WHERE dateKey = ?1", [&date_key], |r| r.get(0))
                .optional()?;
            let mut day = match parse_json(row, Value::Null) {
                Value::Object(m) => m,
                _ => match json!({"requests":0,"promptTokens":0,"completionTokens":0,"cost":0,"byProvider":{},"byModel":{},"byAccount":{},"byApiKey":{},"byEndpoint":{}}) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                },
            };
            aggregate(&mut day, &entry);
            tx.execute(
                "INSERT INTO usageDaily(dateKey, data) VALUES(?1, ?2) ON CONFLICT(dateKey) DO UPDATE SET data = excluded.data",
                params![date_key, serde_json::to_string(&Value::Object(day))?],
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Most recent usage rows (newest first) for `/api/usage/history`.
    pub async fn recent_usage(&self, limit: i64) -> Result<Vec<Value>, DbError> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens FROM usageHistory ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], |r| {
                Ok(json!({
                    "timestamp": r.get::<_, String>(0)?,
                    "provider": r.get::<_, Option<String>>(1)?,
                    "model": r.get::<_, Option<String>>(2)?,
                    "connectionId": r.get::<_, Option<String>>(3)?,
                    "apiKey": r.get::<_, Option<String>>(4)?,
                    "endpoint": r.get::<_, Option<String>>(5)?,
                    "promptTokens": r.get::<_, i64>(6)?,
                    "completionTokens": r.get::<_, i64>(7)?,
                    "cost": r.get::<_, f64>(8)?,
                    "status": r.get::<_, Option<String>>(9)?,
                    "tokens": parse_json(r.get::<_, Option<String>>(10)?, json!({})),
                }))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saves_and_dedupes() {
        let db = Db::open_in_memory().unwrap();
        let mut tokens = Map::new();
        tokens.insert("prompt_tokens".into(), json!(10));
        tokens.insert("completion_tokens".into(), json!(5));
        let e = UsageEntry {
            timestamp: Some("2026-01-01T00:00:00.000Z".into()),
            provider: Some("openai".into()),
            model: Some("gpt-4o".into()),
            tokens,
            ..Default::default()
        };
        db.save_request_usage(e.clone()).await.unwrap();
        db.save_request_usage(e).await.unwrap();
        let rows = db.recent_usage(10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["promptTokens"], json!(10));
        let day: String = db
            .call_blocking(|c| Ok(c.query_row("SELECT data FROM usageDaily", [], |r| r.get(0))?))
            .unwrap();
        let day: Value = serde_json::from_str(&day).unwrap();
        assert_eq!(day["requests"], json!(1));
        assert_eq!(day["byProvider"]["openai"]["promptTokens"], json!(10));
    }
}

//! Usage history persistence, stats aggregation, chart bucketing, and log formatting
//! (reference: `src/lib/db/repos/usageRepo.js`).

use crate::db::{now_iso, parse_json, Db, DbError};
use crate::telemetry::LiveEventHub;
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Timelike, Utc};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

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

/// Mask an API key identically to `maskApiKey` in `usageRepo.js`.
fn mask_api_key(key: Option<&str>) -> Option<String> {
    let trimmed = key?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 12 {
        let first = chars.first().copied().unwrap_or('*');
        Some(format!("{first}***"))
    } else {
        let head: String = chars.iter().take(8).collect();
        let tail: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("{head}***{tail}"))
    }
}

/// Local-time `YYYY-MM-DD` of an ISO timestamp (`getLocalDateKey`).
fn local_date_key(ts: &str) -> String {
    DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&Local).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|_| Local::now().format("%Y-%m-%d").to_string())
}

fn parse_ts_ms(ts: &str) -> Option<i64> {
    if let Ok(dt) = DateTime::parse_from_rfc3339(ts) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(nd) = NaiveDate::parse_from_str(ts, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return Some(Utc.from_utc_datetime(&ndt).timestamp_millis());
        }
    }
    None
}

fn ts_newer(candidate: &str, current: &str) -> bool {
    match (parse_ts_ms(candidate), parse_ts_ms(current)) {
        (Some(a), Some(b)) => a > b,
        _ => candidate > current,
    }
}

fn format_log_date(ts: &str) -> String {
    let dt = DateTime::parse_from_rfc3339(ts)
        .map(|d| d.with_timezone(&Local))
        .unwrap_or_else(|_| Local::now());
    format!(
        "{:02}-{:02}-{:04} {:02}:{:02}:{:02}",
        dt.day(),
        dt.month(),
        dt.year(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn format_month_day(d: NaiveDate) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let m = MONTHS
        .get((d.month().saturating_sub(1)) as usize)
        .copied()
        .unwrap_or("Jan");
    format!("{m} {}", d.day())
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

fn load_connection_map_sync(c: &rusqlite::Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = c.prepare("SELECT id, name, email FROM providerConnections") else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) else {
        return map;
    };
    for r in rows.flatten() {
        let (id, name, email) = r;
        let label = name
            .filter(|s| !s.is_empty())
            .or_else(|| email.filter(|s| !s.is_empty()))
            .unwrap_or_else(|| id.clone());
        map.insert(id, label);
    }
    map
}

fn load_node_name_map_sync(c: &rusqlite::Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = c.prepare("SELECT id, name FROM providerNodes") else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    }) else {
        return map;
    };
    for (id, name) in rows.flatten() {
        if let Some(n) = name.filter(|s| !s.is_empty()) {
            map.insert(id, n);
        }
    }
    map
}

fn load_api_key_map_sync(c: &rusqlite::Connection) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(mut stmt) = c.prepare("SELECT key, name FROM apiKeys") else {
        return map;
    };
    let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
        ))
    }) else {
        return map;
    };
    for (key, name) in rows.flatten() {
        if let (Some(k), Some(n)) = (key, name) {
            let trimmed = k.trim().to_string();
            if !trimmed.is_empty() && !n.is_empty() {
                map.insert(trimmed, n);
            }
        }
    }
    map
}

/// `usageStart(period)` from `usageRepo.js`: `all` is empty, `24h` rolling, other
/// periods local midnight calendar start, ISO-8601 UTC.
pub fn usage_start_iso(period: &str) -> String {
    match period {
        "all" => String::new(),
        "24h" => (Utc::now() - Duration::hours(24))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string(),
        _ => {
            let days = match period {
                "today" => 1,
                "30d" => 30,
                "60d" => 60,
                _ => 7,
            };
            let start_date = Local::now().date_naive() - Duration::days(days - 1);
            start_date
                .and_hms_opt(0, 0, 0)
                .and_then(|ndt| Local.from_local_datetime(&ndt).earliest())
                .map(|dt| {
                    dt.with_timezone(&Utc)
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string()
                })
                .unwrap_or_else(|| Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        }
    }
}

fn build_recent_requests_sync(c: &rusqlite::Connection, key_filter: Option<&str>) -> Vec<Value> {
    let Ok(mut stmt) = c.prepare(
        "SELECT timestamp, provider, model, tokens, status FROM usageHistory WHERE (?1 IS NULL OR apiKey = ?1) ORDER BY id DESC LIMIT 100",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([key_filter], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, Option<String>>(4)?,
        ))
    }) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for r in rows.flatten() {
        let (ts, provider, model, tokens_str, status) = r;
        let tok_map = match parse_json(tokens_str, json!({})) {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        let prompt = tok(&tok_map, "prompt_tokens", "input_tokens");
        let completion = tok(&tok_map, "completion_tokens", "output_tokens");
        let cached = tok(&tok_map, "cached_tokens", "cache_read_input_tokens");
        if prompt == 0 && completion == 0 {
            continue;
        }
        let prov = provider.unwrap_or_default();
        let mdl = model.unwrap_or_default();
        let minute: String = ts.chars().take(16).collect();
        let key = format!("{mdl}|{prov}|{prompt}|{completion}|{minute}");
        if !seen.insert(key) {
            continue;
        }
        out.push(json!({
            "timestamp": ts,
            "model": mdl,
            "provider": prov,
            "promptTokens": prompt,
            "completionTokens": completion,
            "cachedTokens": cached,
            "status": status.unwrap_or_else(|| "ok".into()),
        }));
        if out.len() >= 20 {
            break;
        }
    }
    out
}

fn load_days_in_range_sync(
    c: &rusqlite::Connection,
    max_days: Option<i64>,
) -> Result<Vec<(String, String)>, rusqlite::Error> {
    if let Some(days) = max_days {
        let today = Local::now().date_naive();
        let cutoff = today - Duration::days((days - 1).max(0));
        let cutoff_key = cutoff.format("%Y-%m-%d").to_string();
        let mut stmt = c.prepare(
            "SELECT dateKey, data FROM usageDaily WHERE dateKey >= ?1 ORDER BY dateKey ASC",
        )?;
        let rows = stmt
            .query_map([&cutoff_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    } else {
        let mut stmt = c.prepare("SELECT dateKey, data FROM usageDaily ORDER BY dateKey ASC")?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

fn bump_stat_entry(
    slot: &mut Map<String, Value>,
    requests: i64,
    prompt: i64,
    completion: i64,
    cached: i64,
    cost: f64,
) {
    let add_i = |o: &mut Map<String, Value>, k: &str, n: i64| {
        let cur = o.get(k).and_then(Value::as_i64).unwrap_or(0);
        o.insert(k.into(), json!(cur + n));
    };
    add_i(slot, "requests", requests);
    add_i(slot, "promptTokens", prompt);
    add_i(slot, "completionTokens", completion);
    add_i(slot, "cachedTokens", cached);
    let cur_cost = slot.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
    slot.insert("cost".into(), json!(cur_cost + cost));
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
            if entry.cost == 0.0 && !entry.tokens.is_empty() {
                entry.cost = Db::calculate_cost_sync(
                    &tx,
                    entry.provider.as_deref(),
                    entry.model.as_deref(),
                    &entry.tokens,
                );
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
                _ => match json!({"requests":0,"promptTokens":0,"completionTokens":0,"cachedTokens":0,"cost":0,"byProvider":{},"byModel":{},"byAccount":{},"byApiKey":{},"byEndpoint":{}}) {
                    Value::Object(m) => m,
                    _ => Map::new(),
                },
            };
            aggregate(&mut day, &entry);
            tx.execute(
                "INSERT INTO usageDaily(dateKey, data) VALUES(?1, ?2) ON CONFLICT(dateKey) DO UPDATE SET data = excluded.data",
                params![date_key, serde_json::to_string(&Value::Object(day))?],
            )?;
            let prev_total: i64 = crate::db::migrate::get_meta_sync(&tx, "totalRequestsLifetime")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            crate::db::migrate::set_meta_sync(
                &tx,
                "totalRequestsLifetime",
                &(prev_total + 1).to_string(),
            )?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Raw recent usage rows (newest first), kept for compatibility tests.
    pub async fn recent_usage(&self, limit: i64) -> Result<Vec<Value>, DbError> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens FROM usageHistory ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], |r| {
                let raw_key = r.get::<_, Option<String>>(4)?;
                let masked_key = mask_api_key(raw_key.as_deref());
                Ok(json!({
                    "timestamp": r.get::<_, String>(0)?,
                    "provider": r.get::<_, Option<String>>(1)?,
                    "model": r.get::<_, Option<String>>(2)?,
                    "connectionId": r.get::<_, Option<String>>(3)?,
                    "apiKeyMasked": masked_key,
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

    /// Reference `getRecentLogs(limit = 200)` for `GET /api/usage/logs` and `GET /api/usage/request-logs`.
    pub async fn get_recent_logs(&self, limit: i64) -> Result<Vec<String>, DbError> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT timestamp, provider, model, connectionId, promptTokens, completionTokens, status, tokens FROM usageHistory ORDER BY id DESC LIMIT ?1",
            )?;
            let conn_map = load_connection_map_sync(c);
            let rows = stmt.query_map([limit], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                ))
            })?;
            let mut out = Vec::new();
            for r in rows {
                let (ts_raw, provider, model, conn_id, prompt_col, comp_col, status, tok_str) = r?;
                let ts = format_log_date(&ts_raw);
                let p = provider
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_uppercase())
                    .unwrap_or_else(|| "-".into());
                let m = model
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("-");
                let account = match conn_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(cid) => conn_map.get(cid).cloned().unwrap_or_else(|| {
                        cid.chars().take(8).collect::<String>()
                    }),
                    None => "-".into(),
                };
                let tk = parse_json(tok_str, json!({}));
                let sent = prompt_col
                    .or_else(|| tk.get("prompt_tokens").and_then(Value::as_i64))
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into());
                let received = comp_col
                    .or_else(|| tk.get("completion_tokens").and_then(Value::as_i64))
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "-".into());
                let st = status.as_deref().filter(|s| !s.is_empty()).unwrap_or("-");
                out.push(format!(
                    "{ts} | {m} | {p} | {account} | {sent} | {received} | {st}"
                ));
            }
            Ok(out)
        })
        .await
    }

    /// Reference `getActiveRequests()` helper for lightweight SSE pending refreshes.
    pub async fn get_active_requests_snapshot(
        &self,
        live: &LiveEventHub,
    ) -> Result<(Vec<Value>, Vec<Value>, String), DbError> {
        let (conn_map, recent_requests) = self
            .call(|c| {
                Ok((
                    load_connection_map_sync(c),
                    build_recent_requests_sync(c, None),
                ))
            })
            .await?;
        let active_requests = live.active_requests_summary(&conn_map);
        let error_provider = live.error_provider();
        Ok((active_requests, recent_requests, error_provider))
    }

    /// Reference `getKeyUsage(period = "7d", keyId = null)` for `GET /api/usage/keys`.
    pub async fn get_key_usage(
        &self,
        period: &str,
        key_id: Option<String>,
    ) -> Result<Vec<Value>, DbError> {
        let start = usage_start_iso(period);
        self.call(move |c| {
            let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<Value> {
                Ok(json!({
                    "keyId": r.get::<_, String>(0)?,
                    "keyName": r.get::<_, Option<String>>(1)?,
                    "requests": r.get::<_, i64>(2)?,
                    "promptTokens": r.get::<_, i64>(3)?,
                    "completionTokens": r.get::<_, i64>(4)?,
                    "cost": r.get::<_, f64>(5)?,
                    "lastUsed": r.get::<_, Option<String>>(6)?,
                }))
            };
            let mut out = Vec::new();
            match key_id {
                Some(kid) => {
                    let mut stmt = c.prepare(
                        "SELECT k.id AS keyId, k.name AS keyName, COUNT(h.id) AS requests,
                                COALESCE(SUM(h.promptTokens), 0) AS promptTokens,
                                COALESCE(SUM(h.completionTokens), 0) AS completionTokens,
                                COALESCE(SUM(h.cost), 0) AS cost, MAX(h.timestamp) AS lastUsed
                         FROM apiKeys k
                         LEFT JOIN usageHistory h ON h.apiKey = k.key AND h.timestamp >= ?
                         WHERE k.id = ?
                         GROUP BY k.id, k.name ORDER BY k.createdAt, k.id",
                    )?;
                    for r in stmt.query_map(params![start, kid], map_row)? {
                        out.push(r?);
                    }
                }
                None => {
                    let mut stmt = c.prepare(
                        "SELECT k.id AS keyId, k.name AS keyName, COUNT(h.id) AS requests,
                                COALESCE(SUM(h.promptTokens), 0) AS promptTokens,
                                COALESCE(SUM(h.completionTokens), 0) AS completionTokens,
                                COALESCE(SUM(h.cost), 0) AS cost, MAX(h.timestamp) AS lastUsed
                         FROM apiKeys k
                         LEFT JOIN usageHistory h ON h.apiKey = k.key AND h.timestamp >= ?
                         GROUP BY k.id, k.name ORDER BY k.createdAt, k.id",
                    )?;
                    for r in stmt.query_map([start], map_row)? {
                        out.push(r?);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    /// Public landing page usage aggregate: all-time totals plus the busiest API key
    /// and organization. Aggregates only display names and counters; never returns raw
    /// keys, key IDs, organization IDs, notes, or other credentials.
    pub async fn get_public_usage_summary(&self) -> Result<Value, DbError> {
        self.call(|c| {
            let (total_requests, total_prompt, total_completion, total_cost): (i64, i64, i64, f64) =
                c.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(promptTokens), 0),
                        COALESCE(SUM(completionTokens), 0), COALESCE(SUM(cost), 0)
                 FROM usageHistory",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;

            let top_api_key = c
                .query_row(
                    "SELECT COALESCE(NULLIF(TRIM(k.name), ''), 'Unnamed API Key') AS label,
                            COUNT(*) AS requests,
                            COALESCE(SUM(h.promptTokens), 0),
                            COALESCE(SUM(h.completionTokens), 0),
                            COALESCE(SUM(h.cost), 0)
                     FROM usageHistory h
                     LEFT JOIN apiKeys k ON k.key = h.apiKey
                     WHERE h.apiKey IS NOT NULL AND TRIM(h.apiKey) <> ''
                     GROUP BY h.apiKey, k.name
                     ORDER BY COUNT(*) DESC,
                              SUM(h.promptTokens + h.completionTokens) DESC,
                              h.apiKey ASC
                     LIMIT 1",
                    [],
                    |r| {
                        let prompt_tokens: i64 = r.get(2)?;
                        let completion_tokens: i64 = r.get(3)?;
                        Ok(json!({
                            "label": r.get::<_, String>(0)?,
                            "requests": r.get::<_, i64>(1)?,
                            "promptTokens": prompt_tokens,
                            "completionTokens": completion_tokens,
                            "totalTokens": prompt_tokens + completion_tokens,
                            "cost": r.get::<_, f64>(4)?,
                        }))
                    },
                )
                .optional()?;

            let top_organization = c
                .query_row(
                    "SELECT COALESCE(NULLIF(TRIM(o.name), ''), 'Unnamed Organization') AS label,
                            COUNT(*) AS requests,
                            COALESCE(SUM(h.promptTokens), 0),
                            COALESCE(SUM(h.completionTokens), 0),
                            COALESCE(SUM(h.cost), 0)
                     FROM usageHistory h
                     JOIN apiKeys k ON k.key = h.apiKey
                     JOIN organizations o ON o.id = k.organizationId
                     GROUP BY o.id, o.name
                     ORDER BY COUNT(*) DESC,
                              SUM(h.promptTokens + h.completionTokens) DESC,
                              o.name ASC
                     LIMIT 1",
                    [],
                    |r| {
                        let prompt_tokens: i64 = r.get(2)?;
                        let completion_tokens: i64 = r.get(3)?;
                        Ok(json!({
                            "label": r.get::<_, String>(0)?,
                            "requests": r.get::<_, i64>(1)?,
                            "promptTokens": prompt_tokens,
                            "completionTokens": completion_tokens,
                            "totalTokens": prompt_tokens + completion_tokens,
                            "cost": r.get::<_, f64>(4)?,
                        }))
                    },
                )
                .optional()?;

            Ok(json!({
                "totalRequests": total_requests,
                "totalPromptTokens": total_prompt,
                "totalCompletionTokens": total_completion,
                "totalTokens": total_prompt + total_completion,
                "totalCost": total_cost,
                "topApiKey": top_api_key,
                "topOrganization": top_organization,
            }))
        })
        .await
    }

    /// Reference `getUsageStats(period = "all", keyId = null)` with live pending/active/error fields.
    pub async fn get_usage_stats_with_live(
        &self,
        period: &str,
        key_id: Option<&str>,
        live: Option<&LiveEventHub>,
    ) -> Result<Value, DbError> {
        let period = period.to_string();
        let key_id = key_id.map(str::to_string);
        let pending_val = live
            .map(LiveEventHub::pending_snapshot)
            .unwrap_or_else(|| json!({ "byModel": {}, "byAccount": {} }));
        let error_provider = live.map(LiveEventHub::error_provider).unwrap_or_default();
        let (mut stats, conn_map) = match self
            .call(move |c| {
                let conn_map = load_connection_map_sync(c);
                let node_name_map = load_node_name_map_sync(c);
                let api_key_map = load_api_key_map_sync(c);

                let selected: Option<(String, String)> = match key_id.as_deref() {
                    Some(kid) => {
                        let row: Option<(String, Option<String>)> = c
                            .query_row(
                                "SELECT id, key FROM apiKeys WHERE id = ?1",
                                [kid],
                                |r| Ok((r.get(0)?, r.get(1)?)),
                            )
                            .optional()?;
                        match row {
                            Some((id, Some(key))) if !key.is_empty() => Some((id, key)),
                            _ => return Ok((None, conn_map)),
                        }
                    }
                    None => None,
                };
                let selected_id = selected.as_ref().map(|(id, _)| id.clone());
                let selected_key = selected.as_ref().map(|(_, key)| key.clone());
                let pending_val = if selected.is_some() {
                    json!({ "byModel": {}, "byAccount": {} })
                } else {
                    pending_val
                };
                let error_provider = if selected.is_some() {
                    String::new()
                } else {
                    error_provider
                };
                let recent_requests =
                    build_recent_requests_sync(c, selected_key.as_deref());

                // last10Minutes — 10 one-minute buckets ending at current minute
                let now_utc = Utc::now();
                let current_min_ms = (now_utc.timestamp_millis() / 60_000) * 60_000;
                let ten_min_ago_ms = current_min_ms - 9 * 60_000;
                let ten_min_ago_iso = Utc
                    .timestamp_millis_opt(ten_min_ago_ms)
                    .single()
                    .unwrap_or(now_utc)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string();
                let now_iso_str = now_utc.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();

                let mut buckets_10: Vec<(i64, i64, i64, i64, f64)> = (0..10)
                    .map(|i| (current_min_ms - (9 - i) * 60_000, 0, 0, 0, 0.0))
                    .collect();
                {
                    let recent10 = if let Some(ref sk) = selected_key {
                        let mut stmt = c.prepare(
                            "SELECT timestamp, promptTokens, completionTokens, cost FROM usageHistory WHERE timestamp >= ?1 AND timestamp <= ?2 AND apiKey = ?3",
                        )?;
                        let rows = stmt.query_map(params![ten_min_ago_iso, now_iso_str, sk], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, f64>(3)?,
                            ))
                        })?;
                        rows.collect::<Result<Vec<_>, _>>()?
                    } else {
                        let mut stmt = c.prepare(
                            "SELECT timestamp, promptTokens, completionTokens, cost FROM usageHistory WHERE timestamp >= ?1 AND timestamp <= ?2",
                        )?;
                        let rows = stmt.query_map([&ten_min_ago_iso, &now_iso_str], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, f64>(3)?,
                            ))
                        })?;
                        rows.collect::<Result<Vec<_>, _>>()?
                    };
                    for r in recent10 {
                        if let Some(ms) = parse_ts_ms(&r.0) {
                            let min_start = (ms / 60_000) * 60_000;
                            if let Some(slot) = buckets_10.iter_mut().find(|b| b.0 == min_start) {
                                slot.1 += 1;
                                slot.2 += r.1;
                                slot.3 += r.2;
                                slot.4 += r.3;
                            }
                        }
                    }
                }
                let last_10_minutes: Vec<Value> = buckets_10
                    .into_iter()
                    .map(|(_, reqs, pt, ct, cost)| {
                        json!({
                            "requests": reqs,
                            "promptTokens": pt,
                            "completionTokens": ct,
                            "cost": cost,
                        })
                    })
                    .collect();

                let mut total_prompt: i64 = 0;
                let mut total_completion: i64 = 0;
                let mut total_cached: i64 = 0;
                let mut total_cost: f64 = 0.0;
                let mut by_provider = Map::new();
                let mut by_model = Map::new();
                let mut by_account = Map::new();
                let mut by_api_key = Map::new();
                let mut by_endpoint = Map::new();

                let use_daily =
                    selected_id.is_none() && period != "24h" && period != "today";
                if use_daily {
                    let max_days = match period.as_str() {
                        "7d" => Some(7),
                        "30d" => Some(30),
                        "60d" => Some(60),
                        _ => None,
                    };
                    let day_rows = load_days_in_range_sync(c, max_days)?;
                    for (date_key, data_str) in day_rows {
                        let day = match parse_json(Some(data_str), json!({})) {
                            Value::Object(m) => m,
                            _ => Map::new(),
                        };
                        total_prompt += day.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                        total_completion += day
                            .get("completionTokens")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        total_cached += day.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                        total_cost += day.get("cost").and_then(Value::as_f64).unwrap_or(0.0);

                        if let Some(Value::Object(bp)) = day.get("byProvider") {
                            for (prov, pv) in bp {
                                let reqs = pv.get("requests").and_then(Value::as_i64).unwrap_or(0);
                                let pt = pv.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                                let ct = pv
                                    .get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let cc = pv.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                                let co = pv.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                                let slot = by_provider.entry(prov.clone()).or_insert_with(|| {
                                    json!({ "requests": 0, "promptTokens": 0, "completionTokens": 0, "cachedTokens": 0, "cost": 0 })
                                });
                                if let Some(o) = slot.as_object_mut() {
                                    bump_stat_entry(o, reqs, pt, ct, cc, co);
                                }
                            }
                        }

                        if let Some(Value::Object(bm)) = day.get("byModel") {
                            for (mk, mv) in bm {
                                let mut parts = mk.splitn(2, '|');
                                let mk_model = parts.next().unwrap_or("");
                                let mk_prov = parts.next().unwrap_or("");
                                let raw_model = mv
                                    .get("rawModel")
                                    .and_then(Value::as_str)
                                    .unwrap_or(mk_model);
                                let prov = mv
                                    .get("provider")
                                    .and_then(Value::as_str)
                                    .unwrap_or(mk_prov);
                                let stats_key = if prov.is_empty() {
                                    raw_model.to_string()
                                } else {
                                    format!("{raw_model} ({prov})")
                                };
                                let prov_display =
                                    node_name_map.get(prov).map(String::as_str).unwrap_or(prov);
                                let reqs = mv.get("requests").and_then(Value::as_i64).unwrap_or(0);
                                let pt = mv.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                                let ct = mv
                                    .get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let cc = mv.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                                let co = mv.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                                let slot = by_model.entry(stats_key).or_insert_with(|| {
                                    json!({
                                        "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                        "cachedTokens": 0, "cost": 0,
                                        "rawModel": raw_model, "provider": prov_display,
                                        "lastUsed": date_key,
                                    })
                                });
                                if let Some(o) = slot.as_object_mut() {
                                    bump_stat_entry(o, reqs, pt, ct, cc, co);
                                    let cur_lu =
                                        o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                    if date_key.as_str() > cur_lu {
                                        o.insert("lastUsed".into(), json!(date_key));
                                    }
                                }
                            }
                        }

                        if let Some(Value::Object(ba)) = day.get("byAccount") {
                            for (conn_id, av) in ba {
                                let prefix: String = conn_id.chars().take(8).collect();
                                let account_name = conn_map
                                    .get(conn_id)
                                    .cloned()
                                    .unwrap_or_else(|| format!("Account {prefix}..."));
                                let raw_model =
                                    av.get("rawModel").and_then(Value::as_str).unwrap_or("");
                                let prov =
                                    av.get("provider").and_then(Value::as_str).unwrap_or("");
                                let prov_display =
                                    node_name_map.get(prov).map(String::as_str).unwrap_or(prov);
                                let account_key = format!("{raw_model} ({prov} - {account_name})");
                                let reqs = av.get("requests").and_then(Value::as_i64).unwrap_or(0);
                                let pt = av.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                                let ct = av
                                    .get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let cc = av.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                                let co = av.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                                let slot = by_account.entry(account_key).or_insert_with(|| {
                                    json!({
                                        "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                        "cachedTokens": 0, "cost": 0,
                                        "rawModel": raw_model, "provider": prov_display,
                                        "connectionId": conn_id, "accountName": account_name,
                                        "lastUsed": date_key,
                                    })
                                });
                                if let Some(o) = slot.as_object_mut() {
                                    bump_stat_entry(o, reqs, pt, ct, cc, co);
                                    let cur_lu =
                                        o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                    if date_key.as_str() > cur_lu {
                                        o.insert("lastUsed".into(), json!(date_key));
                                    }
                                }
                            }
                        }

                        if let Some(Value::Object(bak)) = day.get("byApiKey") {
                            for (ak_key, akv) in bak {
                                let raw_model =
                                    akv.get("rawModel").and_then(Value::as_str).unwrap_or("");
                                let prov =
                                    akv.get("provider").and_then(Value::as_str).unwrap_or("");
                                let prov_display =
                                    node_name_map.get(prov).map(String::as_str).unwrap_or(prov);
                                let api_key_val = akv
                                    .get("apiKey")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty());
                                let api_key_masked = mask_api_key(api_key_val);
                                let key_name = match api_key_val {
                                    Some(k) => api_key_map
                                        .get(k)
                                        .cloned()
                                        .or_else(|| api_key_masked.clone())
                                        .unwrap_or_else(|| {
                                            let p: String = k.chars().take(8).collect();
                                            format!("{p}...")
                                        }),
                                    None => "Local (No API Key)".to_string(),
                                };
                                let api_key_key = api_key_masked
                                    .clone()
                                    .unwrap_or_else(|| "local-no-key".to_string());
                                let reqs = akv.get("requests").and_then(Value::as_i64).unwrap_or(0);
                                let pt =
                                    akv.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                                let ct = akv
                                    .get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let cc =
                                    akv.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                                let co = akv.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                                let slot = by_api_key.entry(ak_key.clone()).or_insert_with(|| {
                                    json!({
                                        "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                        "cachedTokens": 0, "cost": 0,
                                        "rawModel": raw_model, "provider": prov_display,
                                        "apiKeyMasked": api_key_masked,
                                        "keyName": key_name,
                                        "apiKeyKey": api_key_key,
                                        "lastUsed": date_key,
                                    })
                                });
                                if let Some(o) = slot.as_object_mut() {
                                    bump_stat_entry(o, reqs, pt, ct, cc, co);
                                    let cur_lu =
                                        o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                    if date_key.as_str() > cur_lu {
                                        o.insert("lastUsed".into(), json!(date_key));
                                    }
                                }
                            }
                        }

                        if let Some(Value::Object(bep)) = day.get("byEndpoint") {
                            for (ep_key, epv) in bep {
                                let fallback_ep = ep_key.split('|').next().unwrap_or("Unknown");
                                let endpoint = epv
                                    .get("endpoint")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(fallback_ep);
                                let raw_model =
                                    epv.get("rawModel").and_then(Value::as_str).unwrap_or("");
                                let prov =
                                    epv.get("provider").and_then(Value::as_str).unwrap_or("");
                                let prov_display =
                                    node_name_map.get(prov).map(String::as_str).unwrap_or(prov);
                                let reqs = epv.get("requests").and_then(Value::as_i64).unwrap_or(0);
                                let pt =
                                    epv.get("promptTokens").and_then(Value::as_i64).unwrap_or(0);
                                let ct = epv
                                    .get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                let cc =
                                    epv.get("cachedTokens").and_then(Value::as_i64).unwrap_or(0);
                                let co = epv.get("cost").and_then(Value::as_f64).unwrap_or(0.0);
                                let slot = by_endpoint.entry(ep_key.clone()).or_insert_with(|| {
                                    json!({
                                        "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                        "cachedTokens": 0, "cost": 0,
                                        "endpoint": endpoint, "rawModel": raw_model,
                                        "provider": prov_display, "lastUsed": date_key,
                                    })
                                });
                                if let Some(o) = slot.as_object_mut() {
                                    bump_stat_entry(o, reqs, pt, ct, cc, co);
                                    let cur_lu =
                                        o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                    if date_key.as_str() > cur_lu {
                                        o.insert("lastUsed".into(), json!(date_key));
                                    }
                                }
                            }
                        }
                    }

                    // Overlay precise lastUsed timestamps from recent 2-day history window
                    let overlay_days = max_days.map(|d| d.min(2)).unwrap_or(2);
                    let overlay_cutoff = (now_utc - Duration::days(overlay_days))
                        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string();
                    let mut stmt = c.prepare(
                        "SELECT timestamp, provider, model, connectionId, apiKey, endpoint FROM usageHistory WHERE timestamp >= ?1",
                    )?;
                    let rows = stmt.query_map([&overlay_cutoff], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    })?;
                    for r in rows.flatten() {
                        let (ts, prov_opt, model_opt, conn_opt, key_opt, ep_opt) = r;
                        let prov = prov_opt.as_deref().unwrap_or("");
                        let mdl = model_opt.as_deref().unwrap_or("");
                        let model_key = if prov.is_empty() {
                            mdl.to_string()
                        } else {
                            format!("{mdl} ({prov})")
                        };
                        if let Some(o) = by_model.get_mut(&model_key).and_then(Value::as_object_mut)
                        {
                            let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                            if ts_newer(&ts, cur) {
                                o.insert("lastUsed".into(), json!(ts));
                            }
                        }
                        if let Some(cid) = conn_opt.as_deref().filter(|s| !s.is_empty()) {
                            let prefix: String = cid.chars().take(8).collect();
                            let account_name = conn_map
                                .get(cid)
                                .cloned()
                                .unwrap_or_else(|| format!("Account {prefix}..."));
                            let account_key = format!("{mdl} ({prov} - {account_name})");
                            if let Some(o) =
                                by_account.get_mut(&account_key).and_then(Value::as_object_mut)
                            {
                                let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                if ts_newer(&ts, cur) {
                                    o.insert("lastUsed".into(), json!(ts));
                                }
                            }
                        }
                        let prov_or_unk = if prov.is_empty() { "unknown" } else { prov };
                        let ak_key = match key_opt.as_deref().filter(|s| !s.is_empty()) {
                            Some(k) => format!("{k}|{mdl}|{prov_or_unk}"),
                            None => "local-no-key".to_string(),
                        };
                        if let Some(o) =
                            by_api_key.get_mut(&ak_key).and_then(Value::as_object_mut)
                        {
                            let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                            if ts_newer(&ts, cur) {
                                o.insert("lastUsed".into(), json!(ts));
                            }
                        }
                        let ep = ep_opt
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Unknown");
                        let ep_key = format!("{ep}|{mdl}|{prov_or_unk}");
                        if let Some(o) =
                            by_endpoint.get_mut(&ep_key).and_then(Value::as_object_mut)
                        {
                            let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                            if ts_newer(&ts, cur) {
                                o.insert("lastUsed".into(), json!(ts));
                            }
                        }
                    }
                } else {
                    // 24h / today / selected key: live usageHistory rows
                    let cutoff = usage_start_iso(&period);

                    let rows = if let Some(ref sk) = selected_key {
                        let mut stmt = c.prepare(
                            "SELECT timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, tokens FROM usageHistory WHERE timestamp >= ?1 AND apiKey = ?2",
                        )?;
                        let mapped = stmt.query_map(params![cutoff, sk], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, Option<String>>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, Option<String>>(5)?,
                                r.get::<_, i64>(6)?,
                                r.get::<_, i64>(7)?,
                                r.get::<_, f64>(8)?,
                                r.get::<_, Option<String>>(9)?,
                            ))
                        })?;
                        mapped.collect::<Result<Vec<_>, _>>()?
                    } else {
                        let mut stmt = c.prepare(
                            "SELECT timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, tokens FROM usageHistory WHERE timestamp >= ?1",
                        )?;
                        let mapped = stmt.query_map([&cutoff], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, Option<String>>(1)?,
                                r.get::<_, Option<String>>(2)?,
                                r.get::<_, Option<String>>(3)?,
                                r.get::<_, Option<String>>(4)?,
                                r.get::<_, Option<String>>(5)?,
                                r.get::<_, i64>(6)?,
                                r.get::<_, i64>(7)?,
                                r.get::<_, f64>(8)?,
                                r.get::<_, Option<String>>(9)?,
                            ))
                        })?;
                        mapped.collect::<Result<Vec<_>, _>>()?
                    };

                    for r in rows {
                        let (
                            ts,
                            prov_opt,
                            model_opt,
                            conn_opt,
                            key_opt,
                            ep_opt,
                            prompt_col,
                            comp_col,
                            entry_cost,
                            tok_str,
                        ) = r;
                        let tok_map = match parse_json(tok_str, json!({})) {
                            Value::Object(m) => m,
                            _ => Map::new(),
                        };
                        let pt_from_json = tok(&tok_map, "prompt_tokens", "input_tokens");
                        let prompt = if pt_from_json != 0 {
                            pt_from_json
                        } else {
                            prompt_col
                        };
                        let ct_from_json = tok(&tok_map, "completion_tokens", "output_tokens");
                        let completion = if ct_from_json != 0 {
                            ct_from_json
                        } else {
                            comp_col
                        };
                        let cached = tok(&tok_map, "cached_tokens", "cache_read_input_tokens");
                        let prov = prov_opt.as_deref().unwrap_or("");
                        let mdl = model_opt.as_deref().unwrap_or("");
                        let prov_display =
                            node_name_map.get(prov).map(String::as_str).unwrap_or(prov);

                        total_prompt += prompt;
                        total_completion += completion;
                        total_cached += cached;
                        total_cost += entry_cost;

                        let pslot = by_provider.entry(prov.to_string()).or_insert_with(|| {
                            json!({ "requests": 0, "promptTokens": 0, "completionTokens": 0, "cachedTokens": 0, "cost": 0 })
                        });
                        if let Some(o) = pslot.as_object_mut() {
                            bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                        }

                        let model_key = if prov.is_empty() {
                            mdl.to_string()
                        } else {
                            format!("{mdl} ({prov})")
                        };
                        let mslot = by_model.entry(model_key).or_insert_with(|| {
                            json!({
                                "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                "cachedTokens": 0, "cost": 0,
                                "rawModel": mdl, "provider": prov_display,
                                "lastUsed": ts,
                            })
                        });
                        if let Some(o) = mslot.as_object_mut() {
                            bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                            let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                            if ts_newer(&ts, cur) {
                                o.insert("lastUsed".into(), json!(ts));
                            }
                        }

                        if let Some(cid) = conn_opt.as_deref().filter(|s| !s.is_empty()) {
                            let prefix: String = cid.chars().take(8).collect();
                            let account_name = conn_map
                                .get(cid)
                                .cloned()
                                .unwrap_or_else(|| format!("Account {prefix}..."));
                            let account_key = format!("{mdl} ({prov} - {account_name})");
                            let aslot = by_account.entry(account_key).or_insert_with(|| {
                                json!({
                                    "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                    "cachedTokens": 0, "cost": 0,
                                    "rawModel": mdl, "provider": prov_display,
                                    "connectionId": cid, "accountName": account_name,
                                    "lastUsed": ts,
                                })
                            });
                            if let Some(o) = aslot.as_object_mut() {
                                bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                                let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                if ts_newer(&ts, cur) {
                                    o.insert("lastUsed".into(), json!(ts));
                                }
                            }
                        }

                        let prov_or_unk = if prov.is_empty() { "unknown" } else { prov };
                        if let Some(raw_key) = key_opt.as_deref().filter(|s| !s.is_empty()) {
                            let trimmed = raw_key.trim();
                            let api_key_masked = mask_api_key(Some(trimmed));
                            let key_name = api_key_map
                                .get(trimmed)
                                .cloned()
                                .or_else(|| api_key_masked.clone())
                                .unwrap_or_else(|| {
                                    let p: String = raw_key.chars().take(8).collect();
                                    format!("{p}...")
                                });
                            let ak_key = match selected_id.as_deref() {
                                Some(id) => format!("{id}|{mdl}|{prov_or_unk}"),
                                None => format!("{raw_key}|{mdl}|{prov_or_unk}"),
                            };
                            let akslot = by_api_key.entry(ak_key).or_insert_with(|| {
                                json!({
                                    "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                    "cachedTokens": 0, "cost": 0,
                                    "rawModel": mdl, "provider": prov_display,
                                    "apiKeyMasked": api_key_masked,
                                    "keyName": key_name,
                                    "apiKeyKey": api_key_masked,
                                    "lastUsed": ts,
                                })
                            });
                            if let Some(o) = akslot.as_object_mut() {
                                bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                                let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                if ts_newer(&ts, cur) {
                                    o.insert("lastUsed".into(), json!(ts));
                                }
                            }
                        } else {
                            let akslot = by_api_key.entry("local-no-key").or_insert_with(|| {
                                json!({
                                    "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                    "cachedTokens": 0, "cost": 0,
                                    "rawModel": mdl, "provider": prov_display,
                                    "apiKeyMasked": Value::Null,
                                    "keyName": "Local (No API Key)",
                                    "apiKeyKey": "local-no-key",
                                    "lastUsed": ts,
                                })
                            });
                            if let Some(o) = akslot.as_object_mut() {
                                bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                                let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                                if ts_newer(&ts, cur) {
                                    o.insert("lastUsed".into(), json!(ts));
                                }
                            }
                        }

                        let ep = ep_opt
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Unknown");
                        let ep_key = format!("{ep}|{mdl}|{prov_or_unk}");
                        let epslot = by_endpoint.entry(ep_key).or_insert_with(|| {
                            json!({
                                "requests": 0, "promptTokens": 0, "completionTokens": 0,
                                "cachedTokens": 0, "cost": 0,
                                "endpoint": ep, "rawModel": mdl,
                                "provider": prov_display, "lastUsed": ts,
                            })
                        });
                        if let Some(o) = epslot.as_object_mut() {
                            bump_stat_entry(o, 1, prompt, completion, cached, entry_cost);
                            let cur = o.get("lastUsed").and_then(Value::as_str).unwrap_or("");
                            if ts_newer(&ts, cur) {
                                o.insert("lastUsed".into(), json!(ts));
                            }
                        }
                    }
                }

                let total_requests: i64 = by_provider
                    .values()
                    .map(|v| v.get("requests").and_then(Value::as_i64).unwrap_or(0))
                    .sum();

                let mut out = Map::new();
                out.insert("totalRequests".into(), json!(total_requests));
                out.insert("totalPromptTokens".into(), json!(total_prompt));
                out.insert("totalCompletionTokens".into(), json!(total_completion));
                out.insert("totalCachedTokens".into(), json!(total_cached));
                out.insert("totalCost".into(), json!(total_cost));
                out.insert("byProvider".into(), Value::Object(by_provider));
                out.insert("byModel".into(), Value::Object(by_model));
                out.insert("byAccount".into(), Value::Object(by_account));
                out.insert("byApiKey".into(), Value::Object(by_api_key));
                out.insert("byEndpoint".into(), Value::Object(by_endpoint));
                out.insert("last10Minutes".into(), Value::Array(last_10_minutes));
                out.insert("pending".into(), pending_val);
                out.insert("activeRequests".into(), Value::Array(Vec::new()));
                out.insert("recentRequests".into(), Value::Array(recent_requests));
                out.insert("errorProvider".into(), json!(error_provider));
                Ok((Some(out), conn_map))
            })
            .await?
        {
            (Some(out), conn_map) => (out, conn_map),
            (None, _) => return Ok(Value::Null),
        };

        if let Some(hub) = live {
            stats.insert(
                "activeRequests".into(),
                Value::Array(hub.active_requests_summary(&conn_map)),
            );
        }
        Ok(Value::Object(stats))
    }

    /// Back-compat wrapper for callers without a live hub.
    pub async fn get_usage_stats(&self, period: &str) -> Result<Value, DbError> {
        self.get_usage_stats_with_live(period, None, None).await
    }

    /// Reference `getChartData(period = "7d")` for `GET /api/usage/chart?period=...`.
    pub async fn get_usage_chart(&self, period: &str) -> Result<Vec<Value>, DbError> {
        let period = period.to_string();
        self.call(move |c| {
            let now_ms = Utc::now().timestamp_millis();

            if period == "today" {
                let bucket_count: usize = 24;
                let bucket_ms: i64 = 3_600_000;
                let start_local = Local::now()
                    .date_naive()
                    .and_hms_opt(0, 0, 0)
                    .and_then(|dt| dt.and_local_timezone(Local).earliest())
                    .unwrap_or_else(Local::now);
                let start_ms = start_local.timestamp_millis();
                let end_ms = start_ms + (bucket_count as i64) * bucket_ms;
                let mut buckets: Vec<(String, i64, f64, i64)> = (0..bucket_count)
                    .map(|i| {
                        let ts_ms = start_ms + (i as i64) * bucket_ms;
                        let lbl = Local
                            .timestamp_millis_opt(ts_ms)
                            .single()
                            .map(|d| format!("{:02}:{:02}", d.hour(), d.minute()))
                            .unwrap_or_else(|| format!("{i:02}:00"));
                        (lbl, 0, 0.0, 0)
                    })
                    .collect();
                let cutoff_iso = start_local
                    .with_timezone(&Utc)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string();
                let mut stmt = c.prepare(
                    "SELECT timestamp, promptTokens, completionTokens, cost FROM usageHistory WHERE timestamp >= ?1",
                )?;
                let rows = stmt.query_map([&cutoff_iso], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, f64>(3)?,
                    ))
                })?;
                for r in rows.flatten() {
                    if let Some(t) = parse_ts_ms(&r.0) {
                        if t < start_ms || t >= end_ms {
                            continue;
                        }
                        let idx = ((t - start_ms) / bucket_ms) as usize;
                        if let Some(b) = buckets.get_mut(idx) {
                            b.1 += r.1 + r.2;
                            b.2 += r.3;
                            b.3 += 1;
                        }
                    }
                }
                return Ok(buckets
                    .into_iter()
                    .map(|(label, tokens, cost, requests)| {
                        json!({ "label": label, "tokens": tokens, "cost": cost, "requests": requests })
                    })
                    .collect());
            }

            if period == "24h" {
                let bucket_count: usize = 24;
                let bucket_ms: i64 = 3_600_000;
                let start_ms = now_ms - (bucket_count as i64) * bucket_ms;
                let mut buckets: Vec<(String, i64, f64, i64)> = (0..bucket_count)
                    .map(|i| {
                        let ts_ms = start_ms + (i as i64) * bucket_ms;
                        let lbl = Local
                            .timestamp_millis_opt(ts_ms)
                            .single()
                            .map(|d| format!("{:02}:{:02}", d.hour(), d.minute()))
                            .unwrap_or_else(|| format!("{i:02}:00"));
                        (lbl, 0, 0.0, 0)
                    })
                    .collect();
                let cutoff_iso = Utc
                    .timestamp_millis_opt(start_ms)
                    .single()
                    .unwrap_or_else(Utc::now)
                    .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                    .to_string();
                let mut stmt = c.prepare(
                    "SELECT timestamp, promptTokens, completionTokens, cost FROM usageHistory WHERE timestamp >= ?1",
                )?;
                let rows = stmt.query_map([&cutoff_iso], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, f64>(3)?,
                    ))
                })?;
                for r in rows.flatten() {
                    if let Some(t) = parse_ts_ms(&r.0) {
                        if t < start_ms || t > now_ms {
                            continue;
                        }
                        let idx = (((t - start_ms) / bucket_ms) as usize).min(bucket_count - 1);
                        if let Some(b) = buckets.get_mut(idx) {
                            b.1 += r.1 + r.2;
                            b.2 += r.3;
                            b.3 += 1;
                        }
                    }
                }
                return Ok(buckets
                    .into_iter()
                    .map(|(label, tokens, cost, requests)| {
                        json!({ "label": label, "tokens": tokens, "cost": cost, "requests": requests })
                    })
                    .collect());
            }

            if period == "all" {
                let day_rows = load_days_in_range_sync(c, None)?;
                if day_rows.is_empty() {
                    return Ok(Vec::new());
                }
                let earliest_key = day_rows[0].0.clone();
                let mut day_map: HashMap<String, Value> = HashMap::new();
                for (dk, data_str) in day_rows {
                    day_map.insert(dk, parse_json(Some(data_str), json!({})));
                }
                let today = Local::now().date_naive();
                let earliest =
                    NaiveDate::parse_from_str(&earliest_key, "%Y-%m-%d").unwrap_or(today);
                let diff_days = (today - earliest).num_days().max(0) + 1;
                let mut out = Vec::with_capacity(diff_days as usize);
                for i in 0..diff_days {
                    let d = earliest + Duration::days(i);
                    let dk = d.format("%Y-%m-%d").to_string();
                    let day_data = day_map.get(&dk);
                    let tokens = day_data
                        .map(|v| {
                            v.get("promptTokens").and_then(Value::as_i64).unwrap_or(0)
                                + v.get("completionTokens")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0)
                        })
                        .unwrap_or(0);
                    let cost = day_data
                        .and_then(|v| v.get("cost").and_then(Value::as_f64))
                        .unwrap_or(0.0);
                    let requests = day_data
                        .and_then(|v| v.get("requests").and_then(Value::as_i64))
                        .unwrap_or(0);
                    out.push(json!({
                        "label": format_month_day(d),
                        "tokens": tokens,
                        "cost": cost,
                        "requests": requests,
                    }));
                }
                return Ok(out);
            }

            let bucket_count: i64 = match period.as_str() {
                "7d" => 7,
                "30d" => 30,
                _ => 60,
            };
            let today = Local::now().date_naive();
            let day_rows = load_days_in_range_sync(c, Some(bucket_count))?;
            let mut day_map: HashMap<String, Value> = HashMap::new();
            for (dk, data_str) in day_rows {
                day_map.insert(dk, parse_json(Some(data_str), json!({})));
            }
            let mut out = Vec::with_capacity(bucket_count as usize);
            for i in 0..bucket_count {
                let d = today - Duration::days(bucket_count - 1 - i);
                let dk = d.format("%Y-%m-%d").to_string();
                let day_data = day_map.get(&dk);
                let tokens = day_data
                    .map(|v| {
                        v.get("promptTokens").and_then(Value::as_i64).unwrap_or(0)
                            + v.get("completionTokens")
                                .and_then(Value::as_i64)
                                .unwrap_or(0)
                    })
                    .unwrap_or(0);
                let cost = day_data
                    .and_then(|v| v.get("cost").and_then(Value::as_f64))
                    .unwrap_or(0.0);
                let requests = day_data
                    .and_then(|v| v.get("requests").and_then(Value::as_i64))
                    .unwrap_or(0);
                out.push(json!({
                    "label": format_month_day(d),
                    "tokens": tokens,
                    "cost": cost,
                    "requests": requests,
                }));
            }
            Ok(out)
        })
        .await
    }

    /// Distinct providers present in `usageHistory` (or `requestDetails`).
    pub async fn get_usage_providers(&self) -> Result<Vec<String>, DbError> {
        self.call(|c| {
            let mut stmt = c.prepare(
                "SELECT DISTINCT provider FROM usageHistory WHERE provider IS NOT NULL AND provider != '' ORDER BY provider ASC",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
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

    #[tokio::test]
    async fn public_usage_summary_totals_and_top_entities() {
        let db = Db::open_in_memory().unwrap();
        let empty = db.get_public_usage_summary().await.unwrap();
        assert_eq!(empty["totalRequests"], json!(0));
        assert_eq!(empty["topApiKey"], Value::Null);
        assert_eq!(empty["topOrganization"], Value::Null);

        let org = db.insert_organization("Acme", None).await.unwrap();
        let key_a = db
            .insert_api_key_with_org(
                "Primary Key",
                "sk-raw-key-aaaaaaaa",
                "m",
                None,
                None,
                Some(&org.id),
            )
            .await
            .unwrap();
        let key_b = db
            .insert_api_key("Other Key", "sk-raw-key-bbbbbbbb", "m", None, None)
            .await
            .unwrap();

        let mut tokens = Map::new();
        tokens.insert("prompt_tokens".into(), json!(10));
        tokens.insert("completion_tokens".into(), json!(5));
        for (i, key) in [&key_a.key, &key_a.key, &key_b.key].iter().enumerate() {
            db.save_request_usage(UsageEntry {
                timestamp: Some(format!("2026-01-0{}T00:00:00.000Z", i + 1)),
                provider: Some("openai".into()),
                model: Some("gpt-4o".into()),
                api_key: Some((*key).clone()),
                tokens: tokens.clone(),
                cost: 0.5,
                ..Default::default()
            })
            .await
            .unwrap();
        }

        let summary = db.get_public_usage_summary().await.unwrap();
        assert_eq!(summary["totalRequests"], json!(3));
        assert_eq!(summary["totalPromptTokens"], json!(30));
        assert_eq!(summary["totalCompletionTokens"], json!(15));
        assert_eq!(summary["totalTokens"], json!(45));
        assert_eq!(summary["totalCost"], json!(1.5));
        assert_eq!(summary["topApiKey"]["label"], json!("Primary Key"));
        assert_eq!(summary["topApiKey"]["requests"], json!(2));
        assert_eq!(summary["topApiKey"]["totalTokens"], json!(30));
        assert_eq!(summary["topOrganization"]["label"], json!("Acme"));
        assert_eq!(summary["topOrganization"]["requests"], json!(2));

        let text = summary.to_string();
        assert!(!text.contains("sk-raw-key"));
        assert!(!text.contains(&org.id));
        assert!(!text.contains(&key_a.id));
    }
}

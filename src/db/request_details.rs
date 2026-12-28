//! Request details observability repository (`requestDetails` table)
//! (reference: `src/lib/db/repos/requestDetailsRepo.js`).

use crate::db::{now_iso, parse_json, strip_nul, Db, DbError};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Map, Value};

fn normalize_filter_date(raw: &str) -> String {
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return dt
            .with_timezone(&Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
    }
    if let Ok(nd) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return Utc
                .from_utc_datetime(&ndt)
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string();
        }
    }
    raw.to_string()
}

const SENSITIVE_HEADER_SUBSTRINGS: &[&str] =
    &["authorization", "x-api-key", "cookie", "token", "api-key"];

/// Strip sensitive headers before persisting a request detail (`sanitizeHeaders`).
pub fn sanitize_detail_headers(headers: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        if SENSITIVE_HEADER_SUBSTRINGS
            .iter()
            .any(|s| lower.contains(s))
        {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

fn truncate_field(val: Option<Value>, max_bytes: usize) -> Value {
    // `truncateField` stringifies with `redactReasoning` as the replacer.
    let obj = crate::telemetry::redact_reasoning(&val.unwrap_or_else(|| json!({})));
    let serialized = serde_json::to_string(&obj).unwrap_or_default();
    if serialized.len() > max_bytes {
        let preview: String = serialized.chars().take(200).collect();
        json!({
            "_truncated": true,
            "_originalSize": serialized.len(),
            "_preview": preview,
        })
    } else {
        obj
    }
}

/// Filter for paginated `GET /api/usage/request-details`.
#[derive(Debug, Clone)]
pub struct RequestDetailsFilter {
    pub page: usize,
    pub page_size: usize,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub connection_id: Option<String>,
    pub status: Option<String>,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

impl Default for RequestDetailsFilter {
    fn default() -> Self {
        Self {
            page: 1,
            page_size: 50,
            provider: None,
            model: None,
            connection_id: None,
            status: None,
            start_date: None,
            end_date: None,
        }
    }
}

impl Db {
    /// Persist one sanitized request detail record and prune excess rows.
    pub async fn save_request_detail(
        &self,
        mut item: Map<String, Value>,
        max_records: usize,
        max_json_bytes: usize,
    ) -> Result<(), DbError> {
        self.call(move |c| {
            let timestamp = item
                .get("timestamp")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(now_iso);
            let model = item
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string);
            let provider = item
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_string);
            let connection_id = item
                .get("connectionId")
                .and_then(Value::as_str)
                .map(str::to_string);
            let status = item
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string);
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    let suffix: String = uuid::Uuid::new_v4()
                        .simple()
                        .to_string()
                        .chars()
                        .take(6)
                        .collect();
                    let mpart: String = model
                        .as_deref()
                        .unwrap_or("unknown")
                        .chars()
                        .map(|ch| {
                            if ch.is_ascii_alphanumeric() || ch == '-' {
                                ch
                            } else {
                                '-'
                            }
                        })
                        .collect();
                    format!("{timestamp}-{suffix}-{mpart}")
                });

            if let Some(Value::Object(req)) = item.get_mut("request") {
                if let Some(Value::Object(hdrs)) = req.get("headers") {
                    let clean = sanitize_detail_headers(hdrs);
                    req.insert("headers".into(), Value::Object(clean));
                }
            }

            // Settings stores `observabilityMaxJsonSize` in KB (default 5 → 5120 bytes).
            // Accept both KB values (<= 512) and pre-scaled byte counts gracefully.
            let effective_max_bytes = if max_json_bytes == 0 {
                5 * 1024
            } else if max_json_bytes <= 512 {
                max_json_bytes * 1024
            } else {
                max_json_bytes
            };

            let mut record_map = Map::new();
            record_map.insert("id".into(), json!(id));
            record_map.insert("provider".into(), json!(provider));
            record_map.insert("model".into(), json!(model));
            record_map.insert("connectionId".into(), json!(connection_id));
            record_map.insert("timestamp".into(), json!(timestamp));
            record_map.insert("status".into(), json!(status));
            record_map.insert(
                "latency".into(),
                item.remove("latency").unwrap_or_else(|| json!({})),
            );
            record_map.insert(
                "tokens".into(),
                item.remove("tokens").unwrap_or_else(|| json!({})),
            );
            record_map.insert(
                "request".into(),
                truncate_field(item.remove("request"), effective_max_bytes),
            );
            record_map.insert(
                "providerRequest".into(),
                truncate_field(item.remove("providerRequest"), effective_max_bytes),
            );
            record_map.insert(
                "providerResponse".into(),
                truncate_field(item.remove("providerResponse"), effective_max_bytes),
            );
            record_map.insert(
                "response".into(),
                truncate_field(item.remove("response"), effective_max_bytes),
            );
            if let Some(px) = item.remove("pxpipe").filter(|v| !v.is_null()) {
                record_map.insert("pxpipe".into(), px);
            }
            let record = Value::Object(record_map);

            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO requestDetails(id, timestamp, provider, model, connectionId, status, data)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   timestamp = excluded.timestamp,
                   provider = excluded.provider,
                   model = excluded.model,
                   connectionId = excluded.connectionId,
                   status = excluded.status,
                   data = excluded.data",
                params![
                    strip_nul(&id),
                    strip_nul(&timestamp),
                    provider.as_deref().map(strip_nul),
                    model.as_deref().map(strip_nul),
                    connection_id.as_deref().map(strip_nul),
                    status.as_deref().map(strip_nul),
                    serde_json::to_string(&record)?,
                ],
            )?;
            let count: i64 =
                tx.query_row("SELECT COUNT(*) FROM requestDetails", [], |r| r.get(0))?;
            let max_i64 = max_records.max(1) as i64;
            if count > max_i64 {
                tx.execute(
                    "DELETE FROM requestDetails WHERE id IN (SELECT id FROM requestDetails ORDER BY timestamp ASC LIMIT ?1)",
                    [count - max_i64],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// Paginated query (`getRequestDetails(filter)`).
    pub async fn get_request_details(
        &self,
        filter: RequestDetailsFilter,
    ) -> Result<Value, DbError> {
        self.call(move |c| {
            let mut conds: Vec<String> = Vec::new();
            let mut binds: Vec<String> = Vec::new();

            if let Some(p) = filter.provider.filter(|s| !s.is_empty()) {
                binds.push(p);
                conds.push(format!("provider = ?{}", binds.len()));
            }
            if let Some(m) = filter.model.filter(|s| !s.is_empty()) {
                binds.push(m);
                conds.push(format!("model = ?{}", binds.len()));
            }
            if let Some(cid) = filter.connection_id.filter(|s| !s.is_empty()) {
                binds.push(cid);
                conds.push(format!("connectionId = ?{}", binds.len()));
            }
            if let Some(st) = filter.status.filter(|s| !s.is_empty()) {
                binds.push(st);
                conds.push(format!("status = ?{}", binds.len()));
            }
            if let Some(sd) = filter.start_date.filter(|s| !s.is_empty()) {
                binds.push(normalize_filter_date(&sd));
                conds.push(format!("timestamp >= ?{}", binds.len()));
            }
            if let Some(ed) = filter.end_date.filter(|s| !s.is_empty()) {
                binds.push(normalize_filter_date(&ed));
                conds.push(format!("timestamp <= ?{}", binds.len()));
            }

            let where_sql = if conds.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", conds.join(" AND "))
            };

            let count_sql = format!("SELECT COUNT(*) FROM requestDetails {where_sql}");
            let total_items: usize = c.query_row(
                &count_sql,
                rusqlite::params_from_iter(binds.iter()),
                |r| r.get::<_, i64>(0),
            )? as usize;

            let page = filter.page.max(1);
            let page_size = filter.page_size.clamp(1, 100);
            let total_pages = total_items.div_ceil(page_size);
            let offset = (page - 1) * page_size;

            let limit_idx = binds.len() + 1;
            let offset_idx = binds.len() + 2;
            let list_sql = format!(
                "SELECT data FROM requestDetails {where_sql} ORDER BY timestamp DESC LIMIT ?{limit_idx} OFFSET ?{offset_idx}"
            );
            let mut stmt = c.prepare(&list_sql)?;
            let mut all_params: Vec<rusqlite::types::Value> = binds
                .into_iter()
                .map(rusqlite::types::Value::Text)
                .collect();
            all_params.push(rusqlite::types::Value::Integer(page_size as i64));
            all_params.push(rusqlite::types::Value::Integer(offset as i64));

            let rows = stmt.query_map(rusqlite::params_from_iter(all_params.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            let mut details = Vec::new();
            for r in rows {
                details.push(parse_json(Some(r?), json!({})));
            }

            Ok(json!({
                "details": details,
                "pagination": {
                    "page": page,
                    "pageSize": page_size,
                    "totalItems": total_items,
                    "totalPages": total_pages,
                    "hasNext": page < total_pages,
                    "hasPrev": page > 1,
                }
            }))
        })
        .await
    }

    /// `getRequestDetailById(id)`.
    pub async fn get_request_detail_by_id(&self, id: &str) -> Result<Option<Value>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let row: Option<String> = c
                .query_row(
                    "SELECT data FROM requestDetails WHERE id = ?1",
                    [&id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(row.map(|s| parse_json(Some(s), Value::Null)))
        })
        .await
    }

    /// `getDistinctProviders()`.
    pub async fn get_request_detail_providers(&self) -> Result<Vec<String>, DbError> {
        self.call(|c| {
            let mut stmt = c.prepare(
                "SELECT DISTINCT provider FROM requestDetails WHERE provider IS NOT NULL ORDER BY provider ASC",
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

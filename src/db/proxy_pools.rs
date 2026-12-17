//! Proxy pools repository (`proxyPools` table)
//! (reference: `src/lib/db/repos/proxyPoolsRepo.js`).

use crate::db::{now_iso, parse_json, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};

const FIXED_KEYS: &[&str] = &["id", "isActive", "testStatus", "createdAt", "updatedAt"];

fn row_to_pool(r: &Row<'_>) -> rusqlite::Result<Value> {
    let id: String = r.get("id")?;
    let is_active: i64 = r.get::<_, Option<i64>>("isActive")?.unwrap_or(1);
    let test_status: Option<String> = r.get("testStatus")?;
    let data: String = r.get("data")?;
    let created_at: String = r.get("createdAt")?;
    let updated_at: String = r.get("updatedAt")?;

    let mut out = match parse_json(Some(data), json!({})) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    out.insert("id".into(), json!(id));
    out.insert("isActive".into(), json!(is_active == 1));
    out.insert("testStatus".into(), json!(test_status));
    out.insert("createdAt".into(), json!(created_at));
    out.insert("updatedAt".into(), json!(updated_at));
    Ok(Value::Object(out))
}

fn upsert_pool(conn: &rusqlite::Connection, pool: &Map<String, Value>) -> Result<(), DbError> {
    let id = pool
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_active = if pool.get("isActive") == Some(&Value::Bool(false)) {
        0i64
    } else {
        1i64
    };
    let test_status = pool
        .get("testStatus")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(strip_nul);
    let created_at = pool
        .get("createdAt")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(now_iso);
    let updated_at = pool
        .get("updatedAt")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(now_iso);
    let mut rest = Map::new();
    for (k, v) in pool {
        if !FIXED_KEYS.contains(&k.as_str()) {
            rest.insert(k.clone(), v.clone());
        }
    }
    conn.execute(
        "INSERT INTO proxyPools(id, isActive, testStatus, data, createdAt, updatedAt)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
           isActive=excluded.isActive, testStatus=excluded.testStatus,
           data=excluded.data, updatedAt=excluded.updatedAt",
        params![
            strip_nul(&id),
            is_active,
            test_status,
            serde_json::to_string(&Value::Object(rest))?,
            created_at,
            updated_at,
        ],
    )?;
    Ok(())
}

/// Optional filter for [`Db::get_proxy_pools`].
#[derive(Debug, Clone, Default)]
pub struct ProxyPoolFilter {
    pub is_active: Option<bool>,
    pub test_status: Option<String>,
}

impl Db {
    /// `getProxyPools(filter)` sorted newest `updatedAt` first.
    pub async fn get_proxy_pools(&self, filter: ProxyPoolFilter) -> Result<Vec<Value>, DbError> {
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, isActive, testStatus, data, createdAt, updatedAt FROM proxyPools",
            )?;
            let rows = stmt.query_map([], row_to_pool)?;
            let mut list = Vec::new();
            for r in rows {
                let pool = r?;
                if let Some(active) = filter.is_active {
                    if pool.get("isActive").and_then(Value::as_bool) != Some(active) {
                        continue;
                    }
                }
                if let Some(ref ts) = filter.test_status {
                    if pool.get("testStatus").and_then(Value::as_str) != Some(ts.as_str()) {
                        continue;
                    }
                }
                list.push(pool);
            }
            list.sort_by(|a, b| {
                let ta = a.get("updatedAt").and_then(Value::as_str).unwrap_or("");
                let tb = b.get("updatedAt").and_then(Value::as_str).unwrap_or("");
                tb.cmp(ta)
            });
            Ok(list)
        })
        .await
    }

    /// `getProxyPoolById(id)`.
    pub async fn get_proxy_pool_by_id(&self, id: &str) -> Result<Option<Value>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            Ok(c.query_row(
                "SELECT id, isActive, testStatus, data, createdAt, updatedAt FROM proxyPools WHERE id = ?1",
                [&id],
                row_to_pool,
            )
            .optional()?)
        })
        .await
    }

    /// `createProxyPool(data)`.
    pub async fn create_proxy_pool(&self, data: Map<String, Value>) -> Result<Value, DbError> {
        self.call(move |c| {
            let now = now_iso();
            let id = data
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            let mut pool = Map::new();
            pool.insert("id".into(), json!(id));
            pool.insert(
                "name".into(),
                data.get("name").cloned().unwrap_or_else(|| json!("")),
            );
            pool.insert(
                "proxyUrl".into(),
                data.get("proxyUrl").cloned().unwrap_or_else(|| json!("")),
            );
            pool.insert(
                "noProxy".into(),
                json!(data.get("noProxy").and_then(Value::as_str).unwrap_or("")),
            );
            pool.insert(
                "type".into(),
                json!(data
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("http")),
            );
            pool.insert(
                "isActive".into(),
                json!(data.get("isActive") != Some(&Value::Bool(false))),
            );
            pool.insert(
                "strictProxy".into(),
                json!(data.get("strictProxy") == Some(&Value::Bool(true))),
            );
            pool.insert(
                "testStatus".into(),
                json!(data
                    .get("testStatus")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")),
            );
            pool.insert(
                "lastTestedAt".into(),
                data.get("lastTestedAt").cloned().unwrap_or(Value::Null),
            );
            pool.insert(
                "lastError".into(),
                data.get("lastError").cloned().unwrap_or(Value::Null),
            );
            pool.insert("createdAt".into(), json!(now));
            pool.insert("updatedAt".into(), json!(now));
            upsert_pool(c, &pool)?;
            Ok(Value::Object(pool))
        })
        .await
    }

    /// `updateProxyPool(id, patch)`.
    pub async fn update_proxy_pool(
        &self,
        id: &str,
        patch: Map<String, Value>,
    ) -> Result<Option<Value>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let existing = tx
                .query_row(
                    "SELECT id, isActive, testStatus, data, createdAt, updatedAt FROM proxyPools WHERE id = ?1",
                    [&id],
                    row_to_pool,
                )
                .optional()?;
            let Some(Value::Object(mut merged)) = existing else {
                return Ok(None);
            };
            for (k, v) in patch {
                merged.insert(k, v);
            }
            merged.insert("id".into(), json!(id));
            merged.insert("updatedAt".into(), json!(now_iso()));
            upsert_pool(&tx, &merged)?;
            tx.commit()?;
            Ok(Some(Value::Object(merged)))
        })
        .await
    }

    /// `deleteProxyPool(id)`.
    pub async fn delete_proxy_pool(&self, id: &str) -> Result<Option<Value>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let existing = tx
                .query_row(
                    "SELECT id, isActive, testStatus, data, createdAt, updatedAt FROM proxyPools WHERE id = ?1",
                    [&id],
                    row_to_pool,
                )
                .optional()?;
            if existing.is_some() {
                tx.execute("DELETE FROM proxyPools WHERE id = ?1", [&id])?;
            }
            tx.commit()?;
            Ok(existing)
        })
        .await
    }
}

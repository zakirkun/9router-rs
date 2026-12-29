//! API keys (reference: `src/lib/db/repos/apiKeysRepo.js`, `src/shared/utils/keyAccess.js`).

use crate::db::{now_iso, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Value};

/// Per-key access control (`{ restricted, allow }`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct KeyAccess {
    pub restricted: bool,
    pub allow: Vec<String>,
}

/// Per-key usage limit (`{ type, value, reset }`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct KeyLimit {
    #[serde(rename = "type")]
    pub limit_type: String,
    pub value: f64,
    pub reset: String,
}

/// An API key row (`rowToKey`).
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ApiKey {
    pub id: String,
    pub key: String,
    pub name: Option<String>,
    pub note: Option<String>,
    pub machine_id: Option<String>,
    pub is_active: bool,
    pub created_at: String,
    pub access: KeyAccess,
    pub limit: Option<KeyLimit>,
    pub expires_at: Option<String>,
    pub organization_id: Option<String>,
}

/// `normalizeAllowList(list)`: strings only, trimmed, case-insensitive de-dup, order kept.
pub fn normalize_allow_list(list: &Value) -> Vec<String> {
    let Some(items) = list.as_array() else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let Some(s) = item.as_str() else { continue };
        let entry = s.trim();
        if entry.is_empty() || !seen.insert(entry.to_lowercase()) {
            continue;
        }
        out.push(entry.to_string());
    }
    out
}

/// `keyAccessFromColumns(restricted, allow)` — fails closed.
pub fn key_access_from_columns(restricted: Option<i64>, allow: Option<String>) -> KeyAccess {
    if restricted != Some(1) {
        return KeyAccess::default();
    }
    let parsed = allow
        .filter(|s| !s.is_empty())
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or_else(|| json!([]));
    KeyAccess {
        restricted: true,
        allow: normalize_allow_list(&parsed),
    }
}

/// `keyAccessToColumns(access)`.
pub fn key_access_to_columns(access: &KeyAccess) -> (i64, String) {
    let allow = if access.restricted {
        normalize_allow_list(&json!(access.allow))
    } else {
        Vec::new()
    };
    (
        if access.restricted { 1 } else { 0 },
        serde_json::to_string(&allow).unwrap_or_else(|_| "[]".into()),
    )
}

/// `isKeyExpired(key)`.
pub fn is_expired(expires_at: Option<&str>) -> bool {
    let Some(ts) = expires_at.filter(|s| !s.is_empty()) else {
        return false;
    };
    let now_ms = chrono::Utc::now().timestamp_millis();
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
        return dt.timestamp_millis() <= now_ms;
    }
    if let Ok(nd) = chrono::NaiveDate::parse_from_str(ts, "%Y-%m-%d") {
        if let Some(ndt) = nd.and_hms_opt(0, 0, 0) {
            return chrono::TimeZone::from_utc_datetime(&chrono::Utc, &ndt).timestamp_millis()
                <= now_ms;
        }
    }
    false
}

fn row_to_key(row: &Row<'_>) -> rusqlite::Result<ApiKey> {
    let limit_type: Option<String> = row.get("limitType")?;
    let limit_value: Option<f64> = row.get("limitValue")?;
    let limit_reset: Option<String> = row.get("limitReset")?;
    let limit = match (limit_type, limit_value) {
        (Some(t), Some(v)) if !t.is_empty() && v > 0.0 => Some(KeyLimit {
            limit_type: t,
            value: v,
            reset: limit_reset
                .filter(|r| !r.is_empty())
                .unwrap_or_else(|| "never".into()),
        }),
        _ => None,
    };
    let is_active: Option<i64> = row.get("isActive")?;
    Ok(ApiKey {
        id: row.get("id")?,
        key: row.get("key")?,
        name: row.get("name")?,
        note: row
            .get::<_, Option<String>>("note")?
            .filter(|s| !s.is_empty()),
        machine_id: row.get("machineId")?,
        is_active: is_active == Some(1),
        created_at: row.get("createdAt")?,
        access: key_access_from_columns(row.get("accessRestricted")?, row.get("accessAllow")?),
        limit,
        expires_at: row
            .get::<_, Option<String>>("expiresAt")?
            .filter(|s| !s.is_empty()),
        organization_id: row
            .get::<_, Option<String>>("organizationId")?
            .filter(|s| !s.is_empty()),
    })
}

fn get_where(conn: &rusqlite::Connection, col: &str, val: &str) -> Result<Option<ApiKey>, DbError> {
    Ok(conn
        .query_row(
            &format!("SELECT * FROM apiKeys WHERE {col} = ?1"),
            [val],
            row_to_key,
        )
        .optional()?)
}

impl Db {
    /// `getApiKeys()` ordered by creation.
    pub async fn get_api_keys(&self) -> Result<Vec<ApiKey>, DbError> {
        self.call(|c| {
            let mut stmt = c.prepare("SELECT * FROM apiKeys ORDER BY createdAt ASC")?;
            let mut out = Vec::new();
            for r in stmt.query_map([], row_to_key)? {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_api_key_by_id(&self, id: &str) -> Result<Option<ApiKey>, DbError> {
        let id = id.to_string();
        self.call(move |c| get_where(c, "id", &id)).await
    }

    /// `getApiKeyByKey(key)`.
    pub async fn get_api_key_by_key(&self, key: &str) -> Result<Option<ApiKey>, DbError> {
        if key.is_empty() {
            return Ok(None);
        }
        let key = key.to_string();
        self.call(move |c| get_where(c, "key", &key)).await
    }

    /// Insert a fully-formed key (generation happens in `auth::api_key`).
    pub async fn insert_api_key(
        &self,
        name: &str,
        key: &str,
        machine_id: &str,
        limit: Option<KeyLimit>,
        expires_at: Option<String>,
    ) -> Result<ApiKey, DbError> {
        self.insert_api_key_with_org(name, key, machine_id, limit, expires_at, None)
            .await
    }

    pub async fn insert_api_key_with_org(
        &self,
        name: &str,
        key: &str,
        machine_id: &str,
        limit: Option<KeyLimit>,
        expires_at: Option<String>,
        organization_id: Option<&str>,
    ) -> Result<ApiKey, DbError> {
        let api_key = ApiKey {
            id: uuid::Uuid::new_v4().to_string(),
            key: strip_nul(key),
            name: Some(strip_nul(name)),
            note: None,
            machine_id: Some(strip_nul(machine_id)),
            is_active: true,
            created_at: now_iso(),
            access: KeyAccess::default(),
            limit,
            expires_at,
            organization_id: organization_id.filter(|s| !s.is_empty()).map(strip_nul),
        };
        let row = api_key.clone();
        self.call(move |c| {
            let (restricted, allow) = key_access_to_columns(&row.access);
            let (lt, lv, lr) = match &row.limit {
                Some(l) => (Some(l.limit_type.clone()), Some(l.value), Some(l.reset.clone())),
                None => (None, None, None),
            };
            c.execute(
                "INSERT INTO apiKeys(id, key, name, machineId, isActive, createdAt, accessRestricted, accessAllow, note, limitType, limitValue, limitReset, expiresAt, organizationId) VALUES(?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![row.id, row.key, row.name, row.machine_id, row.created_at, restricted, allow, row.note, lt, lv, lr, row.expires_at, row.organization_id],
            )?;
            Ok(())
        })
        .await?;
        Ok(api_key)
    }

    pub async fn get_api_keys_by_org(&self, organization_id: &str) -> Result<Vec<ApiKey>, DbError> {
        let org_id = organization_id.to_string();
        self.call(move |c| {
            let mut stmt = c.prepare(
                "SELECT * FROM apiKeys WHERE organizationId = ?1 ORDER BY createdAt ASC",
            )?;
            let mut out = Vec::new();
            for r in stmt.query_map([org_id], row_to_key)? {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    /// `updateApiKey(id, data)` — replaces the row with the merged key.
    pub async fn update_api_key(&self, updated: ApiKey) -> Result<Option<ApiKey>, DbError> {
        self.call(move |c| {
            let tx = c.transaction()?;
            if get_where(&tx, "id", &updated.id)?.is_none() {
                return Ok(None);
            }
            let (restricted, allow) = key_access_to_columns(&updated.access);
            let (lt, lv, lr) = match &updated.limit {
                Some(l) => (Some(l.limit_type.clone()), Some(l.value), Some(l.reset.clone())),
                None => (None, None, None),
            };
            tx.execute(
                "UPDATE apiKeys SET key = ?1, name = ?2, machineId = ?3, isActive = ?4, accessRestricted = ?5, accessAllow = ?6, note = ?7, limitType = ?8, limitValue = ?9, limitReset = ?10, expiresAt = ?11, organizationId = ?13 WHERE id = ?12",
                params![
                    strip_nul(&updated.key),
                    updated.name.as_deref().map(strip_nul),
                    updated.machine_id.as_deref().map(strip_nul),
                    if updated.is_active { 1 } else { 0 },
                    restricted,
                    allow,
                    updated
                        .note
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(strip_nul),
                    lt,
                    lv,
                    lr,
                    updated.expires_at.clone().filter(|s| !s.is_empty()),
                    updated.id,
                    updated
                        .organization_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(strip_nul)
                ],
            )?;
            let out = get_where(&tx, "id", &updated.id)?;
            tx.commit()?;
            Ok(out)
        })
        .await
    }

    /// `deleteApiKey(id)`.
    pub async fn delete_api_key(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_string();
        self.call(move |c| Ok(c.execute("DELETE FROM apiKeys WHERE id = ?1", [&id])? > 0))
            .await
    }

    /// `validateApiKey(key)`: exists, active, not expired, and owning org active.
    pub async fn validate_api_key(&self, key: &str) -> Result<bool, DbError> {
        let key = key.to_string();
        self.call(move |c| {
            struct KeyRow {
                active: Option<i64>,
                expires: Option<String>,
                org_id: Option<String>,
                org_active: Option<i64>,
            }
            let row = c
                .query_row(
                    "SELECT k.isActive, k.expiresAt, k.organizationId, o.isActive
                     FROM apiKeys k LEFT JOIN organizations o ON o.id = k.organizationId
                     WHERE k.key = ?1",
                    [&key],
                    |r| {
                        Ok(KeyRow {
                            active: r.get(0)?,
                            expires: r.get(1)?,
                            org_id: r.get(2)?,
                            org_active: r.get(3)?,
                        })
                    },
                )
                .optional()?;
            Ok(match row {
                Some(row) => {
                    let org_ok = row
                        .org_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .is_none_or(|_| row.org_active == Some(1));
                    !is_expired(row.expires.as_deref()) && row.active == Some(1) && org_ok
                }
                None => false,
            })
        })
        .await
    }

    /// `getApiKeyPeriodUsage(key, reset)` → (cost, tokens) since the period start.
    pub async fn get_api_key_period_usage(
        &self,
        key: &str,
        since_iso: Option<String>,
    ) -> Result<(f64, i64), DbError> {
        let key = key.to_string();
        self.call(move |c| {
            let row = match since_iso {
                Some(start) => c.query_row(
                    "SELECT COALESCE(SUM(cost), 0), COALESCE(SUM(promptTokens + completionTokens), 0) FROM usageHistory WHERE apiKey = ?1 AND timestamp >= ?2",
                    params![key, start],
                    |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?)),
                )?,
                None => c.query_row(
                    "SELECT COALESCE(SUM(cost), 0), COALESCE(SUM(promptTokens + completionTokens), 0) FROM usageHistory WHERE apiKey = ?1",
                    [key],
                    |r| Ok((r.get::<_, f64>(0)?, r.get::<_, i64>(1)?)),
                )?,
            };
            Ok(row)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn key_lifecycle() {
        let db = Db::open_in_memory().unwrap();
        let k = db
            .insert_api_key("dev", "sk-abc-def-12345678", "abc", None, None)
            .await
            .unwrap();
        assert!(db.validate_api_key("sk-abc-def-12345678").await.unwrap());
        assert!(!db.validate_api_key("nope").await.unwrap());
        let mut upd = k.clone();
        upd.is_active = false;
        db.update_api_key(upd).await.unwrap().unwrap();
        assert!(!db.validate_api_key("sk-abc-def-12345678").await.unwrap());
        assert!(db.delete_api_key(&k.id).await.unwrap());
        assert!(db.get_api_keys().await.unwrap().is_empty());
    }

    #[test]
    fn allow_list() {
        assert_eq!(
            normalize_allow_list(&json!([" a ", "A", "b", 3, ""])),
            vec!["a", "b"]
        );
        assert_eq!(
            key_access_from_columns(Some(1), Some("bad".into())),
            KeyAccess {
                restricted: true,
                allow: vec![]
            }
        );
        assert!(is_expired(Some("2000-01-01T00:00:00.000Z")));
        assert!(!is_expired(None));
    }
}

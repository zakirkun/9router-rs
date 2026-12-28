//! Provider connections repository (reference: `src/lib/db/repos/connectionsRepo.js`).
//!
//! A connection row is `{...data, id, provider, authType, name, email, priority,
//! isActive, createdAt, updatedAt}`: fixed columns plus a free-form JSON `data`
//! column holding credentials, `providerSpecificData`, health state and the
//! per-model cooldown locks (`modelLock_<model>`).

use crate::db::{now_iso, parse_json, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};

const FIXED_KEYS: &[&str] = &[
    "id",
    "provider",
    "authType",
    "name",
    "email",
    "priority",
    "isActive",
    "createdAt",
    "updatedAt",
];

const OPTIONAL_FIELDS: &[&str] = &[
    "displayName",
    "email",
    "globalPriority",
    "defaultModel",
    "accessToken",
    "refreshToken",
    "expiresAt",
    "tokenType",
    "scope",
    "projectId",
    "apiKey",
    "testStatus",
    "lastTested",
    "lastError",
    "lastErrorAt",
    "rateLimitedUntil",
    "expiresIn",
    "errorCode",
    "consecutiveUseCount",
    "idToken",
    "lastRefreshAt",
];

/// Prefix of the per-model cooldown lock keys.
pub const MODEL_LOCK_PREFIX: &str = "modelLock_";

/// A provider connection (account / API key).
#[derive(Debug, Clone, PartialEq)]
pub struct Connection {
    pub id: String,
    pub provider: String,
    pub auth_type: String,
    pub name: Option<String>,
    pub email: Option<String>,
    pub priority: Option<i64>,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
    /// Every other key (credentials, providerSpecificData, health, locks...).
    pub data: Map<String, Value>,
}

/// Filter for [`Db::get_provider_connections`].
#[derive(Debug, Clone, Default)]
pub struct ConnectionFilter {
    pub provider: Option<String>,
    pub is_active: Option<bool>,
}

impl Connection {
    /// JSON object in reference key order (`{...extra, id, provider, ...}`).
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        for (k, v) in &self.data {
            if !FIXED_KEYS.contains(&k.as_str()) {
                out.insert(k.clone(), v.clone());
            }
        }
        out.insert("id".into(), json!(self.id));
        out.insert("provider".into(), json!(self.provider));
        out.insert("authType".into(), json!(self.auth_type));
        out.insert("name".into(), json!(self.name));
        out.insert("email".into(), json!(self.email));
        out.insert("priority".into(), json!(self.priority));
        out.insert("isActive".into(), json!(self.is_active));
        out.insert("createdAt".into(), json!(self.created_at));
        out.insert("updatedAt".into(), json!(self.updated_at));
        Value::Object(out)
    }

    /// Build from a flat JSON object (inverse of [`Connection::to_value`]).
    pub fn from_value(v: &Map<String, Value>) -> Self {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
        let data = v
            .iter()
            .filter(|(k, _)| !FIXED_KEYS.contains(&k.as_str()))
            .map(|(k, val)| (k.clone(), val.clone()))
            .collect();
        Self {
            id: s("id").unwrap_or_default(),
            provider: s("provider").unwrap_or_default(),
            auth_type: s("authType").unwrap_or_else(|| "oauth".into()),
            name: s("name"),
            email: s("email"),
            priority: v
                .get("priority")
                .and_then(|val| val.as_i64().or_else(|| val.as_f64().map(|f| f as i64))),
            is_active: v.get("isActive") != Some(&Value::Bool(false)),
            created_at: s("createdAt").unwrap_or_default(),
            updated_at: s("updatedAt").unwrap_or_default(),
            data,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Value> {
        self.data.get(key)
    }

    pub fn str_field(&self, key: &str) -> Option<&str> {
        self.data
            .get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn api_key(&self) -> Option<&str> {
        self.str_field("apiKey")
    }

    pub fn access_token(&self) -> Option<&str> {
        self.str_field("accessToken")
    }

    pub fn provider_specific_data(&self) -> Map<String, Value> {
        self.data
            .get("providerSpecificData")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    pub fn last_used_at(&self) -> Option<&str> {
        self.str_field("lastUsedAt")
    }

    pub fn consecutive_use_count(&self) -> i64 {
        self.data
            .get("consecutiveUseCount")
            .and_then(Value::as_f64)
            .map(|f| f as i64)
            .unwrap_or(0)
    }

    pub fn backoff_level(&self) -> i64 {
        self.data
            .get("backoffLevel")
            .and_then(Value::as_f64)
            .map(|f| f as i64)
            .unwrap_or(0)
    }

    /// `displayName || name || email || id`.
    pub fn display_name(&self) -> String {
        self.str_field("displayName")
            .map(str::to_string)
            .or_else(|| self.name.clone().filter(|s| !s.is_empty()))
            .or_else(|| self.email.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| self.id.clone())
    }

    /// `modelLock_*` keys with their expiry values.
    pub fn lock_keys(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.data
            .iter()
            .filter(|(k, _)| k.starts_with(MODEL_LOCK_PREFIX))
    }
}

fn row_to_conn(row: &Row<'_>) -> rusqlite::Result<Connection> {
    let data_text: Option<String> = row.get("data")?;
    let data = match parse_json(data_text, json!({})) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let is_active: Option<i64> = row.get("isActive")?;
    Ok(Connection {
        id: row.get("id")?,
        provider: row.get("provider")?,
        auth_type: row.get("authType")?,
        name: row.get("name")?,
        email: row.get("email")?,
        priority: row.get("priority")?,
        is_active: is_active == Some(1),
        created_at: row.get("createdAt")?,
        updated_at: row.get("updatedAt")?,
        data,
    })
}

fn upsert(conn: &rusqlite::Connection, c: &Connection) -> Result<(), DbError> {
    let data: Map<String, Value> = c
        .data
        .iter()
        .filter(|(k, _)| !FIXED_KEYS.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    conn.execute(
        "INSERT INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
           provider=excluded.provider, authType=excluded.authType, name=excluded.name,
           email=excluded.email, priority=excluded.priority, isActive=excluded.isActive,
           data=excluded.data, updatedAt=excluded.updatedAt",
        params![
            strip_nul(&c.id),
            strip_nul(&c.provider),
            strip_nul(&c.auth_type),
            c.name.as_deref().map(strip_nul),
            c.email.as_deref().map(strip_nul),
            c.priority,
            if c.is_active { 1 } else { 0 },
            serde_json::to_string(&Value::Object(data))?,
            c.created_at,
            c.updated_at,
        ],
    )?;
    Ok(())
}

/// Apply a JS-style object spread `{...existing, ...patch}` onto a connection.
fn apply_patch(existing: &Connection, patch: &Map<String, Value>) -> Connection {
    let mut v = match existing.to_value() {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    for (k, val) in patch {
        v.insert(k.clone(), val.clone());
    }
    Connection::from_value(&v)
}

/// `resetHealthStateOnActivation(existing, patch)`. Errors when a reactivated Antigravity OAuth
/// connection is re-signed into a different Google account.
fn reset_health_state_on_activation(
    existing: &Connection,
    patch: &Map<String, Value>,
) -> Result<Map<String, Value>, DbError> {
    if patch.get("testStatus").and_then(Value::as_str) != Some("active") {
        return Ok(patch.clone());
    }
    let mut normalized = patch.clone();
    normalized.insert("testStatus".into(), json!("active"));
    if !patch.contains_key("lastError") {
        normalized.insert("lastError".into(), Value::Null);
    }
    if !patch.contains_key("lastErrorAt") {
        normalized.insert("lastErrorAt".into(), Value::Null);
    }
    normalized.insert("errorCode".into(), Value::Null);
    normalized.insert("rateLimitedUntil".into(), Value::Null);
    normalized.insert("backoffLevel".into(), json!(0));
    for (k, _) in existing.lock_keys() {
        normalized.insert(k.clone(), Value::Null);
    }

    // Both OAuth reconnection and a duplicate sign-in activate the row inside this transaction.
    if existing.provider == "antigravity"
        && normalized.get("authType").and_then(Value::as_str) == Some("oauth")
    {
        let patch_psd = normalized
            .get("providerSpecificData")
            .and_then(Value::as_object);
        if let Some(patch_binding) = patch_psd
            .and_then(|p| p.get("antigravityAccountBinding"))
            .and_then(Value::as_str)
        {
            let existing_psd = existing.provider_specific_data();
            let existing_binding = existing_psd
                .get("antigravityAccountBinding")
                .and_then(Value::as_str);
            let same_account = match existing_binding {
                Some(b) => b == patch_binding,
                None => {
                    let patch_email = normalized
                        .get("email")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_lowercase())
                        .unwrap_or_default();
                    existing.email.as_deref().map(|s| s.trim().to_lowercase()) == Some(patch_email)
                }
            };
            if !same_account {
                return Err(DbError::Conflict {
                    code: "ANTIGRAVITY_ACCOUNT_MISMATCH",
                    message: "Sign in with the original Google account or add a separate Antigravity connection.".into(),
                    existing_id: None,
                });
            }
            let mut merged = existing_psd.clone();
            if let Some(p) = patch_psd {
                for (k, v) in p {
                    merged.insert(k.clone(), v.clone());
                }
            }
            normalized.insert("providerSpecificData".into(), Value::Object(merged));
        }
    }
    Ok(normalized)
}

fn reorder_in_tx(conn: &rusqlite::Connection, provider: &str) -> Result<(), DbError> {
    let mut list = load(
        conn,
        "SELECT * FROM providerConnections WHERE provider = ?1",
        &[&provider],
    )?;
    list.sort_by(|a, b| {
        a.priority
            .unwrap_or(0)
            .cmp(&b.priority.unwrap_or(0))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });
    for (i, c) in list.iter().enumerate() {
        let want = (i + 1) as i64;
        if c.priority.unwrap_or(0) != want {
            conn.execute(
                "UPDATE providerConnections SET priority = ?1 WHERE id = ?2",
                params![want, c.id],
            )?;
        }
    }
    Ok(())
}

fn load(
    conn: &rusqlite::Connection,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Connection>, DbError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(args, row_to_conn)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn get_by_id(conn: &rusqlite::Connection, id: &str) -> Result<Option<Connection>, DbError> {
    Ok(conn
        .query_row(
            "SELECT * FROM providerConnections WHERE id = ?1",
            [id],
            row_to_conn,
        )
        .optional()?)
}

impl Db {
    /// `getProviderConnections(filter)` sorted by `(priority || 999)`.
    pub async fn get_provider_connections(
        &self,
        filter: ConnectionFilter,
    ) -> Result<Vec<Connection>, DbError> {
        self.call(move |c| {
            let mut sql = String::from("SELECT * FROM providerConnections");
            let mut clauses = Vec::new();
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
            if let Some(p) = &filter.provider {
                clauses.push(format!("provider = ?{}", args.len() + 1));
                args.push(Box::new(p.clone()));
            }
            if let Some(a) = filter.is_active {
                clauses.push(format!("isActive = ?{}", args.len() + 1));
                args.push(Box::new(if a { 1 } else { 0 }));
            }
            if !clauses.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&clauses.join(" AND "));
            }
            let refs: Vec<&dyn rusqlite::ToSql> = args.iter().map(|b| b.as_ref()).collect();
            let mut list = load(c, &sql, &refs)?;
            list.sort_by_key(|x| match x.priority {
                Some(p) if p != 0 => p,
                _ => 999,
            });
            Ok(list)
        })
        .await
    }

    /// `getProviderConnectionById(id)`.
    pub async fn get_provider_connection_by_id(
        &self,
        id: &str,
    ) -> Result<Option<Connection>, DbError> {
        let id = id.to_string();
        self.call(move |c| get_by_id(c, &id)).await
    }

    /// `updateProviderConnection(id, patch)`: atomic merge; `None` if missing.
    pub async fn update_provider_connection(
        &self,
        id: &str,
        patch: Map<String, Value>,
    ) -> Result<Option<Connection>, DbError> {
        let id = id.to_string();
        let cleanup_id = id.clone();
        let (out, changed_provider) = self
            .call(move |c| {
                let tx = c.transaction()?;
                let Some(existing) = get_by_id(&tx, &id)? else {
                    return Ok((None, None));
                };
                let normalized = reset_health_state_on_activation(&existing, &patch)?;
                let mut merged = apply_patch(&existing, &normalized);
                if merged.id.is_empty() {
                    merged.id = existing.id.clone();
                }
                merged.updated_at = now_iso();
                upsert(&tx, &merged)?;
                if patch.contains_key("priority") {
                    reorder_in_tx(&tx, &existing.provider)?;
                }
                tx.commit()?;
                // `catalogSourceChanged` drops the stale catalog; a reactivated account resyncs.
                let source_changed =
                    crate::catalog_providers::catalog_source_changed(&existing, &merged);
                let provider = source_changed.then(|| existing.provider.clone());
                Ok((Some(merged), provider))
            })
            .await?;
        if let Some(provider) = changed_provider {
            self.clear_unused_catalog(provider.as_str(), cleanup_id.as_str())
                .await?;
        }
        Ok(out)
    }

    /// `clearUnusedCatalog(db, provider, excludeId)` — drop the catalog once no account is left.
    async fn clear_unused_catalog(&self, provider: &str, exclude_id: &str) -> Result<(), DbError> {
        let p = provider.to_string();
        let exclude_id = exclude_id.to_string();
        let removed = self
            .call(move |c| {
                let n = c.execute(
                    "DELETE FROM kv WHERE scope = ?1 AND key = ?2 AND NOT EXISTS
                     (SELECT 1 FROM providerConnections WHERE provider = ?2 AND id != ?3)",
                    rusqlite::params![crate::catalog_providers::CATALOG_SCOPE, p, exclude_id],
                )?;
                Ok(n)
            })
            .await?;
        if removed > 0 {
            crate::catalog_providers::forget_provider(provider);
        }
        Ok(())
    }

    /// `createProviderConnection(data)` including the reference dedupe rules.
    pub async fn create_provider_connection(
        &self,
        data: Map<String, Value>,
    ) -> Result<Connection, DbError> {
        self.call(move |c| {
            let tx = c.transaction()?;
            let now = now_iso();
            let s = |k: &str| data.get(k).and_then(Value::as_str).map(str::to_string);
            let provider = s("provider").unwrap_or_default();
            let auth_type = s("authType");
            let name = s("name").filter(|n| !n.is_empty());
            let is_apikey = auth_type.as_deref() == Some("apikey") && name.is_some();
            let all = if is_apikey {
                load(
                    &tx,
                    "SELECT * FROM providerConnections WHERE provider = ?1 AND authType = ?2 AND name = ?3",
                    &[&provider, &"apikey", &name.clone().unwrap_or_default()],
                )?
            } else {
                load(&tx, "SELECT * FROM providerConnections WHERE provider = ?1", &[&provider])?
            };
            let pool_size: i64 = if is_apikey {
                tx.query_row("SELECT COUNT(*) FROM providerConnections WHERE provider = ?1", [&provider], |r| r.get(0))?
            } else {
                all.len() as i64
            };

            let psd = data.get("providerSpecificData").and_then(Value::as_object).cloned().unwrap_or_default();
            let email = s("email").filter(|e| !e.is_empty());
            let existing = if auth_type.as_deref() == Some("oauth") && email.is_some() {
                let incoming_user = psd.get("username").and_then(Value::as_str).filter(|v| !v.is_empty());
                let incoming_ws = psd.get("chatgptAccountId").and_then(Value::as_str).filter(|v| !v.is_empty());
                all.iter().find(|c| {
                    if c.auth_type != "oauth" || c.email != email {
                        return false;
                    }
                    let cpsd = c.provider_specific_data();
                    let existing_ws = cpsd.get("chatgptAccountId").and_then(Value::as_str).filter(|v| !v.is_empty());
                    if provider == "codex" {
                        return incoming_ws.is_some() && existing_ws.is_some() && incoming_ws == existing_ws;
                    }
                    match (incoming_ws, existing_ws) {
                        (Some(a), Some(b)) => return a == b,
                        (Some(_), None) | (None, Some(_)) => return false,
                        _ => {}
                    }
                    let existing_user = cpsd.get("username").and_then(Value::as_str).filter(|v| !v.is_empty());
                    match (incoming_user, existing_user) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => true,
                        _ => false,
                    }
                })
            } else if is_apikey {
                all.iter().find(|c| c.auth_type == "apikey" && c.name == name)
            } else {
                None
            }
            .cloned();

            if let Some(existing) = existing {
                if data.get("allowOverwrite") == Some(&Value::Bool(false)) {
                    return Err(DbError::Conflict {
                        code: "PROVIDER_NAME_CONFLICT",
                        message: format!(
                            "A connection named \"{}\" already exists for provider \"{}\". Pass allowOverwrite: true to replace it.",
                            existing.name.clone().unwrap_or_default(),
                            provider
                        ),
                        existing_id: Some(existing.id.clone()),
                    });
                }
                let normalized = reset_health_state_on_activation(&existing, &data)?;
                let mut merged = apply_patch(&existing, &normalized);
                merged.updated_at = now.clone();
                upsert(&tx, &merged)?;
                tx.commit()?;
                return Ok(merged);
            }

            let mut connection_name = name.clone();
            if connection_name.is_none() && matches!(auth_type.as_deref(), Some("oauth") | Some("access_token")) {
                let fallback = email.clone().unwrap_or_else(|| format!("Account {}", pool_size + 1));
                connection_name = Some(if provider == "github" {
                    ["githubLogin", "githubEmail"]
                        .iter()
                        .find_map(|k| psd.get(*k).and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string))
                        .or_else(|| email.clone())
                        .or_else(|| psd.get("githubName").and_then(Value::as_str).filter(|v| !v.is_empty()).map(str::to_string))
                        .unwrap_or(fallback)
                } else {
                    fallback
                });
            }
            let priority = match data.get("priority").and_then(Value::as_f64).filter(|p| *p != 0.0) {
                Some(p) => p as i64,
                None => {
                    let max: Option<i64> = tx.query_row(
                        "SELECT MAX(priority) FROM providerConnections WHERE provider = ?1",
                        [&provider],
                        |r| r.get(0),
                    )?;
                    max.unwrap_or(0) + 1
                }
            };
            let mut extra = Map::new();
            for f in OPTIONAL_FIELDS {
                if *f == "email" {
                    continue;
                }
                if let Some(v) = data.get(*f).filter(|v| !v.is_null()) {
                    extra.insert((*f).to_string(), v.clone());
                }
            }
            if !psd.is_empty() {
                extra.insert("providerSpecificData".into(), Value::Object(psd));
            }
            let conn = Connection {
                id: uuid::Uuid::new_v4().to_string(),
                provider,
                auth_type: auth_type.unwrap_or_else(|| "oauth".into()),
                name: connection_name,
                email: data.get("email").and_then(Value::as_str).map(str::to_string),
                priority: Some(priority),
                is_active: data.get("isActive") != Some(&Value::Bool(false)),
                created_at: now.clone(),
                updated_at: now,
                data: extra,
            };
            upsert(&tx, &conn)?;
            tx.commit()?;
            Ok(conn)
        })
        .await
    }

    /// `deleteProviderConnection(id)`.
    pub async fn delete_provider_connection(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_string();
        let cleanup_id = id.clone();
        let (deleted, provider) = self
            .call(move |c| {
                let tx = c.transaction()?;
                let provider: Option<String> = tx
                    .query_row(
                        "SELECT provider FROM providerConnections WHERE id = ?1",
                        [&id],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(provider) = provider else {
                    return Ok((false, None));
                };
                tx.execute("DELETE FROM providerConnections WHERE id = ?1", [&id])?;
                reorder_in_tx(&tx, &provider)?;
                tx.commit()?;
                Ok((true, Some(provider)))
            })
            .await?;
        // `clearUnusedCatalog(db, provider, id)`: the last account going away drops the cache.
        if let Some(provider) = provider.filter(|_| deleted) {
            self.clear_unused_catalog(provider.as_str(), cleanup_id.as_str())
                .await?;
        }
        Ok(deleted)
    }

    /// `deleteProviderConnectionsByProvider(provider)` — delete all connections for one provider.
    pub async fn delete_provider_connections_by_provider(
        &self,
        provider: &str,
    ) -> Result<usize, DbError> {
        let provider = provider.to_string();
        self.call(move |c| {
            let n = c.execute(
                "DELETE FROM providerConnections WHERE provider = ?1",
                [&provider],
            )?;
            Ok(n)
        })
        .await
    }

    /// `reorderProviderConnections(providerId)` — normalize priorities to contiguous 1..N.
    pub async fn reorder_provider_connections(&self, provider: &str) -> Result<(), DbError> {
        let provider = provider.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            reorder_in_tx(&tx, &provider)?;
            tx.commit()?;
            Ok(())
        })
        .await
    }

    /// `cleanupProviderConnections()` — prune null optional fields and empty `providerSpecificData`
    /// objects from connection records (reference: `connectionsRepo.js:304-333`).
    pub async fn cleanup_provider_connections(&self) -> Result<usize, DbError> {
        const FIELDS_TO_CHECK: &[&str] = &[
            "displayName",
            "email",
            "globalPriority",
            "defaultModel",
            "accessToken",
            "refreshToken",
            "expiresAt",
            "tokenType",
            "scope",
            "projectId",
            "apiKey",
            "testStatus",
            "lastTested",
            "lastError",
            "lastErrorAt",
            "rateLimitedUntil",
            "expiresIn",
            "consecutiveUseCount",
        ];
        self.call(move |c| {
            let tx = c.transaction()?;
            let mut list = load(&tx, "SELECT * FROM providerConnections", &[])?;
            let mut cleaned = 0usize;
            for conn in &mut list {
                let mut dirty = false;
                for &field in FIELDS_TO_CHECK {
                    if conn.data.get(field).is_some_and(Value::is_null) {
                        conn.data.remove(field);
                        cleaned += 1;
                        dirty = true;
                    }
                }
                if conn
                    .data
                    .get("providerSpecificData")
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty)
                {
                    conn.data.remove("providerSpecificData");
                    cleaned += 1;
                    dirty = true;
                }
                if dirty {
                    upsert(&tx, conn)?;
                }
            }
            tx.commit()?;
            Ok(cleaned)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> Map<String, Value> {
        v.as_object().cloned().unwrap()
    }

    #[tokio::test]
    async fn create_list_update_delete() {
        let db = Db::open_in_memory().unwrap();
        let a = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"k1","apiKey":"sk-1"}),
            ))
            .await
            .unwrap();
        let b = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"k2","apiKey":"sk-2"}),
            ))
            .await
            .unwrap();
        assert_eq!(a.priority, Some(1));
        assert_eq!(b.priority, Some(2));
        assert_eq!(a.api_key(), Some("sk-1"));

        // Same name dedupes onto the existing row.
        let a2 = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"k1","apiKey":"sk-9"}),
            ))
            .await
            .unwrap();
        assert_eq!(a2.id, a.id);
        assert_eq!(a2.api_key(), Some("sk-9"));

        let conflict = db
            .create_provider_connection(obj(
                json!({"provider":"openai","authType":"apikey","name":"k1","allowOverwrite":false}),
            ))
            .await;
        assert!(matches!(conflict, Err(DbError::Conflict { .. })));

        let list = db
            .get_provider_connections(ConnectionFilter {
                provider: Some("openai".into()),
                is_active: Some(true),
            })
            .await
            .unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, a.id);

        let updated = db
            .update_provider_connection(&a.id, obj(json!({"modelLock_gpt-4o":"2999-01-01T00:00:00.000Z","testStatus":"unavailable"})))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(updated.lock_keys().count(), 1);
        let cleared = db
            .update_provider_connection(&a.id, obj(json!({"testStatus":"active"})))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(cleared.get("modelLock_gpt-4o"), Some(&Value::Null));
        assert_eq!(cleared.get("backoffLevel"), Some(&json!(0)));

        assert!(db.delete_provider_connection(&a.id).await.unwrap());
        let list = db
            .get_provider_connections(ConnectionFilter::default())
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].priority, Some(1), "reordered after delete");
    }

    #[tokio::test]
    async fn oauth_name_and_value_order() {
        let db = Db::open_in_memory().unwrap();
        let c = db
            .create_provider_connection(obj(
                json!({"provider":"claude","authType":"oauth","accessToken":"t"}),
            ))
            .await
            .unwrap();
        assert_eq!(c.name.as_deref(), Some("Account 1"));
        let v = c.to_value();
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys.first().map(String::as_str), Some("accessToken"));
        assert_eq!(keys.last().map(String::as_str), Some("updatedAt"));
    }

    #[tokio::test]
    async fn cleanup_prunes_null_optional_fields_and_empty_provider_specific_data() {
        let db = Db::open_in_memory().unwrap();
        let c = db
            .create_provider_connection(obj(json!({
                "provider": "openai",
                "authType": "apikey",
                "name": "k1",
                "apiKey": "sk-1"
            })))
            .await
            .unwrap();
        // Simulate legacy/updated connection row carrying explicit null optional fields
        // and an empty providerSpecificData object in the JSON `data` blob.
        db.update_provider_connection(
            &c.id,
            obj(json!({
                "refreshToken": null,
                "lastError": null,
                "providerSpecificData": {}
            })),
        )
        .await
        .unwrap();
        let cleaned = db.cleanup_provider_connections().await.unwrap();
        assert_eq!(cleaned, 3);
        let reloaded = db
            .get_provider_connection_by_id(&c.id)
            .await
            .unwrap()
            .expect("connection must not be deleted");
        assert!(!reloaded.data.contains_key("refreshToken"));
        assert!(!reloaded.data.contains_key("lastError"));
        assert!(!reloaded.data.contains_key("providerSpecificData"));
        assert_eq!(reloaded.api_key(), Some("sk-1"));
    }
}

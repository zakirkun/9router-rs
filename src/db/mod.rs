//! SQLite persistence, schema-compatible with the reference (`src/lib/db/*`).
//!
//! The database file lives at `DATA_DIR/db/data.sqlite`. All blocking SQLite work
//! runs inside `tokio::task::spawn_blocking`; the connection mutex is only ever
//! locked inside those blocking closures, never across an `.await`.

pub mod api_keys;
pub mod combos;
pub mod connections;
pub mod kv;
pub mod migrate;
pub mod nodes;
pub mod organizations;
pub mod pricing;
pub mod proxy_pools;
pub mod request_details;
pub mod settings;
pub mod thinking_cache;
pub mod usage;

use rusqlite::Connection as SqlConnection;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub use connections::{Connection, ConnectionFilter};
pub use settings::Settings;

/// Schema version stored in `_meta.backupSchemaVersion` (reference `SCHEMA_VERSION`).
pub const SCHEMA_VERSION: i64 = 2;

const PRAGMA_SQL: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 30000000;
PRAGMA cache_size = -64000;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
";

/// Declarative schema identical to `src/lib/db/schema.js` (TABLES).
const SCHEMA_SQL: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK (id = 1), data TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS providerConnections (id TEXT PRIMARY KEY, provider TEXT NOT NULL, authType TEXT NOT NULL, name TEXT, email TEXT, priority INTEGER, isActive INTEGER DEFAULT 1, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_pc_provider ON providerConnections(provider)",
    "CREATE INDEX IF NOT EXISTS idx_pc_provider_active ON providerConnections(provider, isActive)",
    "CREATE INDEX IF NOT EXISTS idx_pc_priority ON providerConnections(provider, priority)",
    "CREATE TABLE IF NOT EXISTS providerNodes (id TEXT PRIMARY KEY, type TEXT, name TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_pn_type ON providerNodes(type)",
    "CREATE TABLE IF NOT EXISTS proxyPools (id TEXT PRIMARY KEY, isActive INTEGER DEFAULT 1, testStatus TEXT, data TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_pp_active ON proxyPools(isActive)",
    "CREATE INDEX IF NOT EXISTS idx_pp_status ON proxyPools(testStatus)",
    "CREATE TABLE IF NOT EXISTS organizations (id TEXT PRIMARY KEY, name TEXT NOT NULL, note TEXT, isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS apiKeys (id TEXT PRIMARY KEY, key TEXT UNIQUE NOT NULL, name TEXT, machineId TEXT, isActive INTEGER DEFAULT 1, createdAt TEXT NOT NULL, accessRestricted INTEGER DEFAULT 0, accessAllow TEXT, note TEXT, limitType TEXT, limitValue REAL, limitReset TEXT, expiresAt TEXT, organizationId TEXT)",
    "CREATE INDEX IF NOT EXISTS idx_ak_key ON apiKeys(key)",
    "CREATE INDEX IF NOT EXISTS idx_ak_org ON apiKeys(organizationId)",
    "CREATE TABLE IF NOT EXISTS combos (id TEXT PRIMARY KEY, name TEXT UNIQUE NOT NULL, kind TEXT, models TEXT NOT NULL, createdAt TEXT NOT NULL, updatedAt TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_combo_name ON combos(name)",
    "CREATE TABLE IF NOT EXISTS kv (scope TEXT NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL, PRIMARY KEY (scope, key))",
    "CREATE INDEX IF NOT EXISTS idx_kv_scope ON kv(scope)",
    "CREATE TABLE IF NOT EXISTS thinkingCache (key TEXT PRIMARY KEY, kind TEXT NOT NULL, expiresAt INTEGER NOT NULL, sizeBytes INTEGER NOT NULL, payload TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_thinking_expiry ON thinkingCache(expiresAt, sizeBytes)",
    "CREATE TABLE IF NOT EXISTS usageHistory (id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, apiKey TEXT, endpoint TEXT, promptTokens INTEGER DEFAULT 0, completionTokens INTEGER DEFAULT 0, cost REAL DEFAULT 0, status TEXT, tokens TEXT, meta TEXT)",
    "CREATE INDEX IF NOT EXISTS idx_uh_ts ON usageHistory(timestamp DESC)",
    "CREATE INDEX IF NOT EXISTS idx_uh_provider ON usageHistory(provider)",
    "CREATE INDEX IF NOT EXISTS idx_uh_model ON usageHistory(model)",
    "CREATE INDEX IF NOT EXISTS idx_uh_conn ON usageHistory(connectionId)",
    "CREATE INDEX IF NOT EXISTS idx_uh_key_ts ON usageHistory(apiKey, timestamp)",
    "CREATE TABLE IF NOT EXISTS usageDaily (dateKey TEXT PRIMARY KEY, data TEXT NOT NULL)",
    "CREATE TABLE IF NOT EXISTS requestDetails (id TEXT PRIMARY KEY, timestamp TEXT NOT NULL, provider TEXT, model TEXT, connectionId TEXT, status TEXT, data TEXT NOT NULL)",
    "CREATE INDEX IF NOT EXISTS idx_rd_ts ON requestDetails(timestamp DESC)",
    "CREATE INDEX IF NOT EXISTS idx_rd_provider ON requestDetails(provider)",
    "CREATE INDEX IF NOT EXISTS idx_rd_model ON requestDetails(model)",
    "CREATE INDEX IF NOT EXISTS idx_rd_conn ON requestDetails(connectionId)",
];

/// Persistence errors.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("database task failed: {0}")]
    Join(String),
    #[error("database lock poisoned")]
    Poisoned,
    #[error("{message}")]
    Conflict {
        code: &'static str,
        message: String,
        existing_id: Option<String>,
    },
    #[error("{0}")]
    Invalid(String),
}

/// Shared handle to the SQLite database.
#[derive(Clone)]
pub struct Db {
    conn: Arc<Mutex<SqlConnection>>,
    path: Option<PathBuf>,
}

impl std::fmt::Debug for Db {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Db").field("path", &self.path).finish()
    }
}

/// `DATA_DIR/db/data.sqlite`.
pub fn data_file(data_dir: &Path) -> PathBuf {
    data_dir.join("db").join("data.sqlite")
}

impl Db {
    /// Open (creating if needed) the database under `data_dir/db/data.sqlite`,
    /// running reference-compatible migrations, additive column sync, pre-schema
    /// backups, and one-time legacy JSON import (`db.json`, `usage.json`,
    /// `disabledModels.json`, `request-details.json`).
    pub fn open(data_dir: &Path) -> Result<Self, DbError> {
        let file = data_file(data_dir);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)?;
            std::fs::create_dir_all(parent.join("backups"))?;
        }
        let conn = SqlConnection::open(&file)?;
        Self::init(conn, Some(data_dir), Some(file))
    }

    /// In-memory database (tests).
    pub fn open_in_memory() -> Result<Self, DbError> {
        let conn = SqlConnection::open_in_memory()?;
        Self::init(conn, None, None)
    }

    fn init(
        mut conn: SqlConnection,
        data_dir: Option<&Path>,
        path: Option<PathBuf>,
    ) -> Result<Self, DbError> {
        conn.execute_batch(PRAGMA_SQL)?;
        migrate::run_migrations(&mut conn, SCHEMA_SQL, data_dir, path.as_deref())?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
        })
    }

    /// Path of the database file (None for in-memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Run a blocking closure against the connection on the blocking pool.
    pub async fn call<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut SqlConnection) -> Result<T, DbError> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        tokio::task::spawn_blocking(move || {
            let mut guard = conn.lock().map_err(|_| DbError::Poisoned)?;
            f(&mut guard)
        })
        .await
        .map_err(|e| DbError::Join(e.to_string()))?
    }

    /// Synchronous access for startup code and tests (not for async request paths).
    pub fn call_blocking<T>(
        &self,
        f: impl FnOnce(&mut SqlConnection) -> Result<T, DbError>,
    ) -> Result<T, DbError> {
        let mut guard = self.conn.lock().map_err(|_| DbError::Poisoned)?;
        f(&mut guard)
    }

    /// WAL-safe lightweight SQLite backup (`backupDbLite`) excluding heavy `requestDetails` rows.
    pub async fn backup_db_lite(&self, dest_path: &Path) -> Result<(), DbError> {
        let dest = dest_path.to_path_buf();
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.call(move |c| migrate::backup_db_lite_sync(c, &dest))
            .await
    }
}

/// `parseJson(str, fallback)`.
pub(crate) fn parse_json(s: Option<String>, fallback: Value) -> Value {
    match s {
        Some(text) => serde_json::from_str(&text).unwrap_or(fallback),
        None => fallback,
    }
}

/// Strip embedded NUL bytes before binding TEXT (`stripNullBytes`).
pub(crate) fn strip_nul(s: &str) -> String {
    if s.contains('\0') {
        s.replace('\0', "")
    } else {
        s.to_string()
    }
}

/// Current time as ISO-8601 with milliseconds (`new Date().toISOString()`).
pub fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_and_creates_schema() {
        let db = Db::open_in_memory().unwrap();
        let v: String = db
            .call_blocking(|c| {
                Ok(c.query_row(
                    "SELECT value FROM _meta WHERE key='backupSchemaVersion'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(v, "2");
        let sv: String = db
            .call_blocking(|c| {
                Ok(c.query_row(
                    "SELECT value FROM _meta WHERE key='schemaVersion'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(sv, "1");
    }

    #[test]
    fn opens_file_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        assert!(db.path().unwrap().ends_with("data.sqlite"));
        drop(db);
        // Re-open is idempotent.
        Db::open(dir.path()).unwrap();
    }

    #[test]
    fn iso_format() {
        let s = now_iso();
        assert!(s.ends_with('Z') && s.contains('T') && s.len() == 24, "{s}");
    }
}

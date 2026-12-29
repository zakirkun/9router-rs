//! Schema migrations, additive table sync, pre-schema backup, legacy JSON import,
//! and full database export/import
//! (reference: `src/lib/db/migrate.js`, `src/lib/db/index.js`, `src/lib/db/backup.js`).

use crate::auth::api_key::{validate_key_access_input, validate_key_limit_input};
use crate::db::api_keys::{key_access_from_columns, key_access_to_columns, KeyAccess};
use crate::db::{now_iso, parse_json, strip_nul, Db, DbError, SCHEMA_VERSION};
use rusqlite::{params, Connection as SqlConnection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

const MIGRATION_TARGET_VERSION: i64 = 1;
const MAX_BACKUPS_TO_KEEP: usize = 3;
const BACKUP_EXCLUDE_TABLES: &[&str] = &["requestDetails", "thinkingCache"];

/// Complete column list per table for additive `syncSchemaFromTables`
/// (matches `TABLES` in `src/lib/db/schema.js`).
const ALL_TABLE_COLUMNS: &[(&str, &[(&str, &str)])] = &[
    (
        "_meta",
        &[("key", "TEXT"), ("value", "TEXT NOT NULL DEFAULT ''")],
    ),
    (
        "settings",
        &[("id", "INTEGER"), ("data", "TEXT NOT NULL DEFAULT '{}'")],
    ),
    (
        "providerConnections",
        &[
            ("id", "TEXT"),
            ("provider", "TEXT NOT NULL DEFAULT ''"),
            ("authType", "TEXT NOT NULL DEFAULT 'oauth'"),
            ("name", "TEXT"),
            ("email", "TEXT"),
            ("priority", "INTEGER"),
            ("isActive", "INTEGER DEFAULT 1"),
            ("data", "TEXT NOT NULL DEFAULT '{}'"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("updatedAt", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    (
        "providerNodes",
        &[
            ("id", "TEXT"),
            ("type", "TEXT"),
            ("name", "TEXT"),
            ("data", "TEXT NOT NULL DEFAULT '{}'"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("updatedAt", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    (
        "proxyPools",
        &[
            ("id", "TEXT"),
            ("isActive", "INTEGER DEFAULT 1"),
            ("testStatus", "TEXT"),
            ("data", "TEXT NOT NULL DEFAULT '{}'"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("updatedAt", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    (
        "organizations",
        &[
            ("id", "TEXT"),
            ("name", "TEXT NOT NULL DEFAULT ''"),
            ("note", "TEXT"),
            ("isActive", "INTEGER DEFAULT 1"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("updatedAt", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    (
        "apiKeys",
        &[
            ("id", "TEXT"),
            ("key", "TEXT"),
            ("name", "TEXT"),
            ("machineId", "TEXT"),
            ("isActive", "INTEGER DEFAULT 1"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("accessRestricted", "INTEGER DEFAULT 0"),
            ("accessAllow", "TEXT"),
            ("note", "TEXT"),
            ("limitType", "TEXT"),
            ("limitValue", "REAL"),
            ("limitReset", "TEXT"),
            ("expiresAt", "TEXT"),
            ("organizationId", "TEXT"),
        ],
    ),
    (
        "combos",
        &[
            ("id", "TEXT"),
            ("name", "TEXT"),
            ("kind", "TEXT"),
            ("models", "TEXT NOT NULL DEFAULT '[]'"),
            ("createdAt", "TEXT NOT NULL DEFAULT ''"),
            ("updatedAt", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
    (
        "kv",
        &[
            ("scope", "TEXT NOT NULL DEFAULT ''"),
            ("key", "TEXT NOT NULL DEFAULT ''"),
            ("value", "TEXT NOT NULL DEFAULT 'null'"),
        ],
    ),
    (
        "usageHistory",
        &[
            ("id", "INTEGER"),
            ("timestamp", "TEXT NOT NULL DEFAULT ''"),
            ("provider", "TEXT"),
            ("model", "TEXT"),
            ("connectionId", "TEXT"),
            ("apiKey", "TEXT"),
            ("endpoint", "TEXT"),
            ("promptTokens", "INTEGER DEFAULT 0"),
            ("completionTokens", "INTEGER DEFAULT 0"),
            ("cost", "REAL DEFAULT 0"),
            ("status", "TEXT"),
            ("tokens", "TEXT"),
            ("meta", "TEXT"),
        ],
    ),
    (
        "usageDaily",
        &[("dateKey", "TEXT"), ("data", "TEXT NOT NULL DEFAULT '{}'")],
    ),
    (
        "requestDetails",
        &[
            ("id", "TEXT"),
            ("timestamp", "TEXT NOT NULL DEFAULT ''"),
            ("provider", "TEXT"),
            ("model", "TEXT"),
            ("connectionId", "TEXT"),
            ("status", "TEXT"),
            ("data", "TEXT NOT NULL DEFAULT '{}'"),
        ],
    ),
    (
        "thinkingCache",
        &[
            ("key", "TEXT"),
            ("kind", "TEXT NOT NULL DEFAULT ''"),
            ("expiresAt", "INTEGER NOT NULL DEFAULT 0"),
            ("sizeBytes", "INTEGER NOT NULL DEFAULT 0"),
            ("payload", "TEXT NOT NULL DEFAULT ''"),
        ],
    ),
];

pub(crate) fn get_meta_sync(conn: &SqlConnection, key: &str) -> Option<String> {
    conn.query_row("SELECT value FROM _meta WHERE key = ?1", [key], |r| {
        r.get(0)
    })
    .optional()
    .ok()
    .flatten()
}

pub(crate) fn set_meta_sync(
    conn: &SqlConnection,
    key: &str,
    value: &str,
) -> Result<(), rusqlite::Error> {
    conn.execute(
        "INSERT INTO _meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

fn is_fresh_db(conn: &SqlConnection) -> bool {
    conn.query_row("SELECT COUNT(*) FROM _meta", [], |r| r.get::<_, i64>(0))
        .map(|c| c == 0)
        .unwrap_or(true)
}

fn table_columns(conn: &SqlConnection, table: &str) -> Result<Vec<String>, DbError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn make_backup_dir(backups_root: &Path, label: &str) -> Result<PathBuf, std::io::Error> {
    let ver = env!("CARGO_PKG_VERSION");
    let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S-%3f");
    let dir = backups_root.join(format!("{label}-{ver}-{ts}"));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Lightweight WAL-safe DB backup via `ATTACH DATABASE` excluding `requestDetails`
/// (reference: `backupDbLite` in `src/lib/db/backup.js`).
pub(crate) fn backup_db_lite_sync(conn: &mut SqlConnection, dest: &Path) -> Result<(), DbError> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _ = std::fs::remove_file(dest);
    let escaped = dest.to_string_lossy().replace('\'', "''");
    conn.execute_batch(&format!("ATTACH DATABASE '{escaped}' AS bak"))?;

    let copy_result: Result<(), DbError> = (|| {
        let tables: Vec<(String, String)> = {
            let mut stmt = conn.prepare(
                "SELECT name, sql FROM main.sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' AND sql IS NOT NULL",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                let (name, sql) = r?;
                if !BACKUP_EXCLUDE_TABLES.contains(&name.as_str()) {
                    out.push((name, sql));
                }
            }
            out
        };

        let tx = conn.transaction()?;
        for (name, sql) in tables {
            let trimmed = sql.trim_start();
            let create_sql = if trimmed
                .get(..12)
                .is_some_and(|p| p.eq_ignore_ascii_case("CREATE TABLE"))
            {
                let rest = trimmed.get(12..).unwrap_or("").trim_start();
                format!("CREATE TABLE bak.{rest}")
            } else {
                continue;
            };
            tx.execute_batch(&create_sql)?;
            tx.execute_batch(&format!(
                "INSERT INTO bak.\"{name}\" SELECT * FROM main.\"{name}\""
            ))?;
        }
        tx.commit()?;
        Ok(())
    })();

    let _ = conn.execute_batch("DETACH DATABASE bak");
    copy_result
}

fn prune_old_backups(backups_root: &Path) {
    let Ok(entries) = std::fs::read_dir(backups_root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            if !meta.is_dir() {
                return None;
            }
            let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            Some((mtime, e.path()))
        })
        .collect();
    if dirs.len() <= MAX_BACKUPS_TO_KEEP {
        return;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    for (_, old_dir) in dirs.into_iter().skip(MAX_BACKUPS_TO_KEEP) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

fn read_json_file(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

fn copy_file_if_exists(src: &Path, dst_dir: &Path) {
    if src.is_file() {
        if let Some(name) = src.file_name() {
            let _ = std::fs::copy(src, dst_dir.join(name));
        }
    }
}

/// Run schema creation, additive column sync, pre-schema backup, and one-time
/// legacy JSON (`db.json`, `usage.json`, `disabledModels.json`, `request-details.json`)
/// import matching `src/lib/db/migrate.js`.
pub(crate) fn run_migrations(
    conn: &mut SqlConnection,
    schema_sql: &[&str],
    data_dir: Option<&Path>,
    db_file: Option<&Path>,
) -> Result<(), DbError> {
    let fresh = is_fresh_db(conn);

    // Prune stale backups on every boot (`pruneOldBackups()` in `migrate.js`).
    if let Some(backups_root) = db_file.and_then(Path::parent).map(|p| p.join("backups")) {
        prune_old_backups(&backups_root);
    }

    // Bootstrap _meta so we can inspect stored versions before mutating.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )?;

    let stored_backup_ver: i64 = get_meta_sync(conn, "backupSchemaVersion")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);

    // Pre-schema safety backup when opening an older existing 9router DB.
    if !fresh && stored_backup_ver < SCHEMA_VERSION {
        if let Some(file) = db_file {
            if let Some(db_dir) = file.parent() {
                let backups_root = db_dir.join("backups");
                if let Ok(bdir) = make_backup_dir(
                    &backups_root,
                    &format!("schema-{stored_backup_ver}-to-{SCHEMA_VERSION}"),
                ) {
                    if let Err(err) = backup_db_lite_sync(conn, &bdir.join("data.sqlite")) {
                        tracing::warn!(error = %err, "lightweight pre-schema backup failed; falling back to file copy");
                        copy_file_if_exists(file, &bdir);
                    }
                    prune_old_backups(&backups_root);
                    tracing::info!(
                        from = stored_backup_ver,
                        to = SCHEMA_VERSION,
                        backup = %bdir.display(),
                        "created pre-schema SQLite backup"
                    );
                }
            }
        }
    }

    // 1. Create all tables idempotently first (before indexes so missing columns on older DBs can be added first).
    let (index_sqls, table_sqls): (Vec<&str>, Vec<&str>) =
        schema_sql.iter().copied().partition(|s| {
            s.trim_start()
                .get(..12)
                .is_some_and(|p| p.eq_ignore_ascii_case("CREATE INDEX"))
        });
    for sql in table_sqls {
        conn.execute_batch(sql)?;
    }

    // 2. Additive column sync across all 11 tables (upgrade older v0/v1 DBs safely).
    for (table, cols) in ALL_TABLE_COLUMNS {
        let existing = table_columns(conn, table)?;
        for (name, def) in *cols {
            if !existing.iter().any(|c| c == name) {
                let alter = format!("ALTER TABLE {table} ADD COLUMN {name} {def}");
                if let Err(e) = conn.execute_batch(&alter) {
                    tracing::warn!(table, column = name, error = %e, "skipping additive column");
                } else {
                    tracing::info!(table, column = name, "added missing schema column");
                }
            }
        }
    }

    // 3. Create indexes idempotently AFTER missing columns exist (`syncSchemaFromTables`).
    for sql in index_sqls {
        if let Err(e) = conn.execute_batch(sql) {
            tracing::warn!(sql, error = %e, "skipping index creation");
        }
    }

    // Stamp reference-compatible _meta keys (keep existing schemaVersion >= 1).
    let cur_schema_ver: i64 = get_meta_sync(conn, "schemaVersion")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if cur_schema_ver < MIGRATION_TARGET_VERSION {
        set_meta_sync(conn, "schemaVersion", &MIGRATION_TARGET_VERSION.to_string())?;
    }
    set_meta_sync(conn, "backupSchemaVersion", &SCHEMA_VERSION.to_string())?;
    if get_meta_sync(conn, "appVersion").as_deref() != Some(env!("CARGO_PKG_VERSION")) {
        set_meta_sync(conn, "appVersion", env!("CARGO_PKG_VERSION"))?;
    }

    // 3. One-time legacy JSON import (db.json, usage.json, disabledModels.json, request-details.json)
    //    Only when DB was truly fresh on entry and `.migrated-from-json` marker does not exist.
    if let (true, Some(dir)) = (fresh, data_dir) {
        let db_dir = dir.join("db");
        let marker = db_dir.join(".migrated-from-json");
        if !marker.exists() {
            let main_path = dir.join("db.json");
            let usage_path = dir.join("usage.json");
            let disabled_path = dir.join("disabledModels.json");
            let details_path = dir.join("request-details.json");

            let legacy_main = read_json_file(&main_path);
            let legacy_usage = read_json_file(&usage_path);
            let legacy_disabled = read_json_file(&disabled_path);
            let legacy_details = read_json_file(&details_path);

            if legacy_main.is_some()
                || legacy_usage.is_some()
                || legacy_disabled.is_some()
                || legacy_details.is_some()
            {
                let backups_root = db_dir.join("backups");
                if let Ok(bdir) = make_backup_dir(&backups_root, "migrate-from-json") {
                    for p in [&main_path, &usage_path, &disabled_path, &details_path] {
                        copy_file_if_exists(p, &bdir);
                    }
                    prune_old_backups(&backups_root);
                }

                let tx = conn.transaction()?;
                if let Some(ref m) = legacy_main {
                    import_legacy_main(&tx, m)?;
                }
                if let Some(ref u) = legacy_usage {
                    import_legacy_usage(&tx, u)?;
                }
                if let Some(ref d) = legacy_disabled {
                    import_legacy_disabled(&tx, d)?;
                }
                if let Some(ref rd) = legacy_details {
                    import_legacy_details(&tx, rd)?;
                }
                set_meta_sync(&tx, "migratedAt", &now_iso())?;
                tx.commit()?;

                let _ = std::fs::write(&marker, now_iso());
                tracing::info!(data_dir = %dir.display(), "migrated legacy 9router JSON files into SQLite");
            }
        }
    }

    Ok(())
}

fn import_legacy_main(tx: &SqlConnection, data: &Value) -> Result<(), DbError> {
    let Some(obj) = data.as_object() else {
        return Ok(());
    };
    let now = now_iso();

    if let Some(settings) = obj.get("settings") {
        tx.execute(
            "INSERT INTO settings(id, data) VALUES(1, ?1) ON CONFLICT(id) DO UPDATE SET data = excluded.data",
            [serde_json::to_string(settings)?],
        )?;
    }

    if let Some(conns) = obj.get("providerConnections").and_then(Value::as_array) {
        for c in conns {
            let Some(cobj) = c.as_object() else { continue };
            let Some(id) = cobj.get("id").and_then(Value::as_str) else {
                continue;
            };
            let provider = cobj.get("provider").and_then(Value::as_str).unwrap_or("");
            let auth_type = cobj
                .get("authType")
                .and_then(Value::as_str)
                .unwrap_or("oauth");
            let name = cobj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let email = cobj
                .get("email")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let priority = cobj
                .get("priority")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
                .filter(|&p| p != 0);
            let is_active = if cobj.get("isActive") == Some(&Value::Bool(false)) {
                0i64
            } else {
                1i64
            };
            let created_at = cobj
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            let updated_at = cobj
                .get("updatedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            let mut rest = Map::new();
            for (k, v) in cobj {
                if !matches!(
                    k.as_str(),
                    "id" | "provider"
                        | "authType"
                        | "name"
                        | "email"
                        | "priority"
                        | "isActive"
                        | "createdAt"
                        | "updatedAt"
                ) {
                    rest.insert(k.clone(), v.clone());
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO providerConnections(id, provider, authType, name, email, priority, isActive, data, createdAt, updatedAt)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    strip_nul(id),
                    strip_nul(provider),
                    strip_nul(auth_type),
                    name,
                    email,
                    priority,
                    is_active,
                    serde_json::to_string(&Value::Object(rest))?,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }

    if let Some(nodes) = obj.get("providerNodes").and_then(Value::as_array) {
        for n in nodes {
            let Some(nobj) = n.as_object() else { continue };
            let Some(id) = nobj.get("id").and_then(Value::as_str) else {
                continue;
            };
            let ntype = nobj.get("type").and_then(Value::as_str);
            let name = nobj.get("name").and_then(Value::as_str);
            let created_at = nobj
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or(&now);
            let updated_at = nobj
                .get("updatedAt")
                .and_then(Value::as_str)
                .unwrap_or(&now);
            let mut rest = Map::new();
            for (k, v) in nobj {
                if !matches!(
                    k.as_str(),
                    "id" | "type" | "name" | "createdAt" | "updatedAt"
                ) {
                    rest.insert(k.clone(), v.clone());
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO providerNodes(id, type, name, data, createdAt, updatedAt)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    ntype,
                    name,
                    serde_json::to_string(&Value::Object(rest))?,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }

    if let Some(pools) = obj.get("proxyPools").and_then(Value::as_array) {
        for p in pools {
            let Some(pobj) = p.as_object() else { continue };
            let Some(id) = pobj.get("id").and_then(Value::as_str) else {
                continue;
            };
            let is_active = if pobj.get("isActive") == Some(&Value::Bool(false)) {
                0i64
            } else {
                1i64
            };
            let test_status = pobj
                .get("testStatus")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let created_at = pobj
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or(&now);
            let updated_at = pobj
                .get("updatedAt")
                .and_then(Value::as_str)
                .unwrap_or(&now);
            let mut rest = Map::new();
            for (k, v) in pobj {
                if !matches!(
                    k.as_str(),
                    "id" | "isActive" | "testStatus" | "createdAt" | "updatedAt"
                ) {
                    rest.insert(k.clone(), v.clone());
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO proxyPools(id, isActive, testStatus, data, createdAt, updatedAt)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    id,
                    is_active,
                    test_status,
                    serde_json::to_string(&Value::Object(rest))?,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }

    if let Some(orgs) = obj.get("organizations").and_then(Value::as_array) {
        for o in orgs {
            let Some(oobj) = o.as_object() else { continue };
            let (Some(id), Some(name)) = (
                oobj.get("id").and_then(Value::as_str),
                oobj.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let is_active = if oobj.get("isActive") == Some(&Value::Bool(false)) {
                0i64
            } else {
                1i64
            };
            let note = oobj
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let created_at = oobj
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            let updated_at = oobj
                .get("updatedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(created_at);
            tx.execute(
                "INSERT OR REPLACE INTO organizations(id, name, note, isActive, createdAt, updatedAt) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![strip_nul(id), strip_nul(name), note, is_active, created_at, updated_at],
            )?;
        }
    }

    if let Some(keys) = obj.get("apiKeys").and_then(Value::as_array) {
        for k in keys {
            let Some(kobj) = k.as_object() else { continue };
            let (Some(id), Some(key)) = (
                kobj.get("id").and_then(Value::as_str),
                kobj.get("key").and_then(Value::as_str),
            ) else {
                continue;
            };
            let name = kobj
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let note = kobj
                .get("note")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let machine_id = kobj
                .get("machineId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let is_active = if kobj.get("isActive") == Some(&Value::Bool(false)) {
                0i64
            } else {
                1i64
            };
            let created_at = kobj
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            let access = kobj
                .get("access")
                .and_then(|v| validate_key_access_input(v).ok())
                .unwrap_or_else(KeyAccess::default);
            let (acc_r, acc_a) = key_access_to_columns(&access);
            let lim_patch = validate_key_limit_input(k).unwrap_or_default();
            let lim = lim_patch.limit.flatten();
            let exp = lim_patch.expires_at.flatten();
            let org_id = kobj
                .get("organizationId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            tx.execute(
                "INSERT OR REPLACE INTO apiKeys(id, key, name, note, machineId, isActive, createdAt, accessRestricted, accessAllow, limitType, limitValue, limitReset, expiresAt, organizationId)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    strip_nul(id),
                    strip_nul(key),
                    name,
                    note,
                    machine_id,
                    is_active,
                    created_at,
                    acc_r,
                    acc_a,
                    lim.as_ref().map(|l| l.limit_type.as_str()),
                    lim.as_ref().map(|l| l.value),
                    lim.as_ref().map(|l| l.reset.as_str()),
                    exp.as_deref(),
                    org_id,
                ],
            )?;
        }
    }

    if let Some(combos) = obj.get("combos").and_then(Value::as_array) {
        for c in combos {
            let Some(cobj) = c.as_object() else { continue };
            let (Some(id), Some(name)) = (
                cobj.get("id").and_then(Value::as_str),
                cobj.get("name").and_then(Value::as_str),
            ) else {
                continue;
            };
            let kind = cobj
                .get("kind")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(strip_nul);
            let models = cobj.get("models").cloned().unwrap_or_else(|| json!([]));
            let created_at = cobj
                .get("createdAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            let updated_at = cobj
                .get("updatedAt")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&now);
            tx.execute(
                "INSERT OR REPLACE INTO combos(id, name, kind, models, createdAt, updatedAt)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    strip_nul(id),
                    strip_nul(name),
                    kind,
                    serde_json::to_string(&models)?,
                    created_at,
                    updated_at,
                ],
            )?;
        }
    }

    if let Some(aliases) = obj.get("modelAliases").and_then(Value::as_object) {
        for (alias, model) in aliases {
            tx.execute(
                "INSERT OR REPLACE INTO kv(scope, key, value) VALUES('modelAliases', ?1, ?2)",
                params![alias, serde_json::to_string(model)?],
            )?;
        }
    }

    if let Some(custom) = obj.get("customModels").and_then(Value::as_array) {
        for m in custom {
            let pa = m.get("providerAlias").and_then(Value::as_str).unwrap_or("");
            let id = m.get("id").and_then(Value::as_str).unwrap_or("");
            let ty = m.get("type").and_then(Value::as_str).unwrap_or("llm");
            if !pa.is_empty() && !id.is_empty() {
                tx.execute(
                    "INSERT OR REPLACE INTO kv(scope, key, value) VALUES('customModels', ?1, ?2)",
                    params![format!("{pa}|{id}|{ty}"), serde_json::to_string(m)?],
                )?;
            }
        }
    }

    if let Some(mitm) = obj.get("mitmAlias").and_then(Value::as_object) {
        for (tool, mappings) in mitm {
            let val = if mappings.is_null() {
                json!({})
            } else {
                mappings.clone()
            };
            tx.execute(
                "INSERT OR REPLACE INTO kv(scope, key, value) VALUES('mitmAlias', ?1, ?2)",
                params![strip_nul(tool), serde_json::to_string(&val)?],
            )?;
        }
    }

    if let Some(pricing) = obj.get("pricing").and_then(Value::as_object) {
        for (provider, models) in pricing {
            let val = if models.is_null() {
                json!({})
            } else {
                models.clone()
            };
            tx.execute(
                "INSERT OR REPLACE INTO kv(scope, key, value) VALUES('pricing', ?1, ?2)",
                params![strip_nul(provider), serde_json::to_string(&val)?],
            )?;
        }
    }

    Ok(())
}

fn import_legacy_usage(tx: &SqlConnection, data: &Value) -> Result<(), DbError> {
    let Some(obj) = data.as_object() else {
        return Ok(());
    };
    let now = now_iso();
    if let Some(history) = obj.get("history").and_then(Value::as_array) {
        for e in history {
            let toks = e.get("tokens").cloned().unwrap_or_else(|| json!({}));
            let prompt = toks
                .get("prompt_tokens")
                .or_else(|| toks.get("input_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let completion = toks
                .get("completion_tokens")
                .or_else(|| toks.get("output_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            tx.execute(
                "INSERT INTO usageHistory(timestamp, provider, model, connectionId, apiKey, endpoint, promptTokens, completionTokens, cost, status, tokens, meta)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '{}')",
                params![
                    e.get("timestamp").and_then(Value::as_str).unwrap_or(&now),
                    e.get("provider").and_then(Value::as_str),
                    e.get("model").and_then(Value::as_str),
                    e.get("connectionId").and_then(Value::as_str),
                    e.get("apiKey").and_then(Value::as_str),
                    e.get("endpoint").and_then(Value::as_str),
                    prompt,
                    completion,
                    e.get("cost").and_then(Value::as_f64).unwrap_or(0.0),
                    e.get("status").and_then(Value::as_str).unwrap_or("ok"),
                    serde_json::to_string(&toks)?,
                ],
            )?;
        }
    }
    if let Some(daily) = obj.get("dailySummary").and_then(Value::as_object) {
        for (date_key, day) in daily {
            tx.execute(
                "INSERT OR REPLACE INTO usageDaily(dateKey, data) VALUES(?1, ?2)",
                params![date_key, serde_json::to_string(day)?],
            )?;
        }
    }
    if let Some(total) = obj.get("totalRequestsLifetime").and_then(Value::as_i64) {
        set_meta_sync(tx, "totalRequestsLifetime", &total.to_string())?;
    }
    Ok(())
}

fn import_legacy_disabled(tx: &SqlConnection, data: &Value) -> Result<(), DbError> {
    let Some(disabled) = data.get("disabled").and_then(Value::as_object) else {
        return Ok(());
    };
    for (provider, ids) in disabled {
        tx.execute(
            "INSERT OR REPLACE INTO kv(scope, key, value) VALUES('disabledModels', ?1, ?2)",
            params![provider, serde_json::to_string(ids)?],
        )?;
    }
    Ok(())
}

fn import_legacy_details(tx: &SqlConnection, data: &Value) -> Result<(), DbError> {
    let Some(records) = data.get("records").and_then(Value::as_array) else {
        return Ok(());
    };
    let now = now_iso();
    for r in records {
        let Some(id) = r.get("id").and_then(Value::as_str) else {
            continue;
        };
        tx.execute(
            "INSERT OR REPLACE INTO requestDetails(id, timestamp, provider, model, connectionId, status, data)
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                id,
                r.get("timestamp").and_then(Value::as_str).unwrap_or(&now),
                r.get("provider").and_then(Value::as_str),
                r.get("model").and_then(Value::as_str),
                r.get("connectionId").and_then(Value::as_str),
                r.get("status").and_then(Value::as_str),
                serde_json::to_string(r)?,
            ],
        )?;
    }
    Ok(())
}

impl Db {
    /// Read a `_meta` value.
    pub async fn get_meta(&self, key: &str) -> Result<Option<String>, DbError> {
        let key = key.to_string();
        self.call(move |c| Ok(get_meta_sync(c, &key))).await
    }

    /// Write a `_meta` value.
    pub async fn set_meta(&self, key: &str, value: &str) -> Result<(), DbError> {
        let (key, value) = (key.to_string(), value.to_string());
        self.call(move |c| {
            set_meta_sync(c, &key, &value)?;
            Ok(())
        })
        .await
    }

    /// Full reference-compatible JSON export (`exportDb()` in `src/lib/db/index.js`).
    pub async fn export_db(&self) -> Result<Value, DbError> {
        self.call(|c| {
            let settings_raw: Option<String> = c
                .query_row("SELECT data FROM settings WHERE id = 1", [], |r| r.get(0))
                .optional()?;
            let settings = parse_json(settings_raw, json!({}));

            let mut conns = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM providerConnections")?;
                let rows = stmt.query_map([], |r| {
                    let mut m = match parse_json(Some(r.get::<_, String>("data")?), json!({})) {
                        Value::Object(o) => o,
                        _ => Map::new(),
                    };
                    m.insert("id".into(), json!(r.get::<_, String>("id")?));
                    m.insert("provider".into(), json!(r.get::<_, String>("provider")?));
                    m.insert("authType".into(), json!(r.get::<_, String>("authType")?));
                    m.insert("name".into(), json!(r.get::<_, Option<String>>("name")?));
                    m.insert("email".into(), json!(r.get::<_, Option<String>>("email")?));
                    m.insert(
                        "priority".into(),
                        json!(r.get::<_, Option<i64>>("priority")?),
                    );
                    m.insert(
                        "isActive".into(),
                        json!(r.get::<_, Option<i64>>("isActive")?.unwrap_or(1) == 1),
                    );
                    m.insert("createdAt".into(), json!(r.get::<_, String>("createdAt")?));
                    m.insert("updatedAt".into(), json!(r.get::<_, String>("updatedAt")?));
                    Ok(Value::Object(m))
                })?;
                for r in rows {
                    conns.push(r?);
                }
            }

            let mut nodes = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM providerNodes")?;
                let rows = stmt.query_map([], |r| {
                    let mut m = match parse_json(Some(r.get::<_, String>("data")?), json!({})) {
                        Value::Object(o) => o,
                        _ => Map::new(),
                    };
                    m.insert("id".into(), json!(r.get::<_, String>("id")?));
                    m.insert("type".into(), json!(r.get::<_, Option<String>>("type")?));
                    m.insert("name".into(), json!(r.get::<_, Option<String>>("name")?));
                    m.insert("createdAt".into(), json!(r.get::<_, String>("createdAt")?));
                    m.insert("updatedAt".into(), json!(r.get::<_, String>("updatedAt")?));
                    Ok(Value::Object(m))
                })?;
                for r in rows {
                    nodes.push(r?);
                }
            }

            let mut pools = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM proxyPools")?;
                let rows = stmt.query_map([], |r| {
                    let mut m = match parse_json(Some(r.get::<_, String>("data")?), json!({})) {
                        Value::Object(o) => o,
                        _ => Map::new(),
                    };
                    m.insert("id".into(), json!(r.get::<_, String>("id")?));
                    m.insert(
                        "isActive".into(),
                        json!(r.get::<_, Option<i64>>("isActive")?.unwrap_or(1) == 1),
                    );
                    m.insert(
                        "testStatus".into(),
                        json!(r.get::<_, Option<String>>("testStatus")?),
                    );
                    m.insert("createdAt".into(), json!(r.get::<_, String>("createdAt")?));
                    m.insert("updatedAt".into(), json!(r.get::<_, String>("updatedAt")?));
                    Ok(Value::Object(m))
                })?;
                for r in rows {
                    pools.push(r?);
                }
            }

            let mut orgs = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM organizations")?;
                let rows = stmt.query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, String>("id")?,
                        "name": r.get::<_, String>("name")?,
                        "note": r.get::<_, Option<String>>("note").ok().flatten(),
                        "isActive": r.get::<_, Option<i64>>("isActive")?.unwrap_or(1) == 1,
                        "createdAt": r.get::<_, String>("createdAt")?,
                        "updatedAt": r.get::<_, String>("updatedAt")?,
                    }))
                })?;
                for r in rows {
                    orgs.push(r?);
                }
            }

            let mut keys = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM apiKeys")?;
                let rows = stmt.query_map([], |r| {
                    let access = key_access_from_columns(
                        r.get::<_, Option<i64>>("accessRestricted").ok().flatten(),
                        r.get::<_, Option<String>>("accessAllow").ok().flatten(),
                    );
                    let limit = match (
                        r.get::<_, Option<String>>("limitType").ok().flatten(),
                        r.get::<_, Option<f64>>("limitValue").ok().flatten(),
                        r.get::<_, Option<String>>("limitReset").ok().flatten(),
                    ) {
                        (Some(t), Some(v), reset) if !t.is_empty() && v > 0.0 => {
                            let reset_str = reset
                                .filter(|s| !s.is_empty())
                                .unwrap_or_else(|| "never".to_string());
                            json!({ "type": t, "value": v, "reset": reset_str })
                        }
                        _ => Value::Null,
                    };
                    Ok(json!({
                        "id": r.get::<_, String>("id")?,
                        "key": r.get::<_, String>("key")?,
                        "name": r.get::<_, Option<String>>("name")?,
                        "note": r.get::<_, Option<String>>("note").ok().flatten(),
                        "machineId": r.get::<_, Option<String>>("machineId")?,
                        "isActive": r.get::<_, Option<i64>>("isActive")?.unwrap_or(1) == 1,
                        "createdAt": r.get::<_, String>("createdAt")?,
                        "access": access,
                        "limit": limit,
                        "expiresAt": r.get::<_, Option<String>>("expiresAt").ok().flatten(),
                        "organizationId": r.get::<_, Option<String>>("organizationId").ok().flatten(),
                    }))
                })?;
                for r in rows {
                    keys.push(r?);
                }
            }

            let mut combos = Vec::new();
            {
                let mut stmt = c.prepare("SELECT * FROM combos")?;
                let rows = stmt.query_map([], |r| {
                    Ok(json!({
                        "id": r.get::<_, String>("id")?,
                        "name": r.get::<_, String>("name")?,
                        "kind": r.get::<_, Option<String>>("kind")?,
                        "models": parse_json(Some(r.get::<_, String>("models")?), json!([])),
                        "createdAt": r.get::<_, String>("createdAt")?,
                        "updatedAt": r.get::<_, String>("updatedAt")?,
                    }))
                })?;
                for r in rows {
                    combos.push(r?);
                }
            }

            let read_scope = |scope: &str| -> Result<Vec<(String, Value)>, DbError> {
                let mut stmt = c.prepare("SELECT key, value FROM kv WHERE scope = ?1")?;
                let rows = stmt.query_map([scope], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?;
                let mut out = Vec::new();
                for r in rows {
                    let (k, v) = r?;
                    out.push((k, parse_json(Some(v), Value::Null)));
                }
                Ok(out)
            };

            let mut model_aliases = Map::new();
            for (k, v) in read_scope("modelAliases")? {
                model_aliases.insert(k, v);
            }
            let custom_models: Vec<Value> = read_scope("customModels")?
                .into_iter()
                .map(|(_, v)| v)
                .collect();
            let mut mitm_alias = Map::new();
            for (k, v) in read_scope("mitmAlias")? {
                mitm_alias.insert(k, v);
            }
            let mut pricing = Map::new();
            for (k, v) in read_scope("pricing")? {
                pricing.insert(k, v);
            }

            Ok(json!({
                "settings": settings,
                "providerConnections": conns,
                "providerNodes": nodes,
                "proxyPools": pools,
                "organizations": orgs,
                "apiKeys": keys,
                "combos": combos,
                "modelAliases": model_aliases,
                "customModels": custom_models,
                "mitmAlias": mitm_alias,
                "pricing": pricing,
            }))
        })
        .await
    }

    /// Atomic full JSON database restore (`importDb(payload)` in `src/lib/db/index.js`).
    pub async fn import_db(&self, payload: Value) -> Result<Value, DbError> {
        if !payload.is_object() {
            return Err(DbError::Invalid("Invalid database payload".into()));
        }
        // Validate any apiKeys.access fields before wiping tables.
        if let Some(keys) = payload.get("apiKeys").and_then(Value::as_array) {
            for k in keys {
                if let Some(acc) = k.get("access") {
                    if let Err(msg) = validate_key_access_input(acc) {
                        let kid = k.get("id").and_then(Value::as_str).unwrap_or("unknown");
                        return Err(DbError::Invalid(format!("apiKeys {kid}: {msg}")));
                    }
                }
            }
        }
        self.call(move |c| {
            let tx = c.transaction()?;
            tx.execute("DELETE FROM settings", [])?;
            tx.execute("DELETE FROM providerConnections", [])?;
            tx.execute("DELETE FROM providerNodes", [])?;
            tx.execute("DELETE FROM proxyPools", [])?;
            tx.execute("DELETE FROM apiKeys", [])?;
            tx.execute("DELETE FROM organizations", [])?;
            tx.execute("DELETE FROM combos", [])?;
            tx.execute(
                "DELETE FROM kv WHERE scope IN ('modelAliases', 'customModels', 'mitmAlias', 'pricing')",
                [],
            )?;
            import_legacy_main(&tx, &payload)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
        self.export_db().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn upgrades_older_db_missing_indexed_column_and_backups_exclude_request_details() {
        let dir = tempfile::tempdir().unwrap();
        let db_dir = dir.path().join("db");
        std::fs::create_dir_all(&db_dir).unwrap();
        let db_path = db_dir.join("data.sqlite");

        // Create an older DB where `usageHistory` is missing `apiKey` (which has an index)
        // and `requestDetails` contains a row that should be excluded from lite backups.
        {
            let raw = SqlConnection::open(&db_path).unwrap();
            raw.execute_batch(
                "CREATE TABLE _meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
                 INSERT INTO _meta(key, value) VALUES('schemaVersion', '1');
                 INSERT INTO _meta(key, value) VALUES('appVersion', '0.1.0');
                 CREATE TABLE usageHistory (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    timestamp TEXT NOT NULL,
                    provider TEXT,
                    model TEXT,
                    connectionId TEXT,
                    endpoint TEXT,
                    promptTokens INTEGER DEFAULT 0,
                    completionTokens INTEGER DEFAULT 0,
                    cost REAL DEFAULT 0,
                    status TEXT,
                    tokens TEXT DEFAULT '{}',
                    meta TEXT DEFAULT '{}'
                 );
                 CREATE TABLE requestDetails (
                    id TEXT PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    provider TEXT,
                    model TEXT,
                    connectionId TEXT,
                    status TEXT,
                    data TEXT NOT NULL DEFAULT '{}'
                 );
                 INSERT INTO requestDetails(id, timestamp, data) VALUES('req-1', '2026-01-01T00:00:00Z', '{}');",
            )
            .unwrap();
        }

        // Opening through Db must sync missing columns BEFORE creating indexes without failing.
        let db = Db::open(dir.path()).unwrap();
        let bak_path = dir.path().join("lite-backup.sqlite");
        db.backup_db_lite(&bak_path).await.unwrap();
        assert!(bak_path.exists());

        // Verify the lite backup excluded `requestDetails`.
        let bak = SqlConnection::open(&bak_path).unwrap();
        let rd_table: Option<String> = bak
            .query_row(
                "SELECT name FROM sqlite_master WHERE type='table' AND name='requestDetails'",
                [],
                |r| r.get(0),
            )
            .optional()
            .unwrap();
        assert!(
            rd_table.is_none(),
            "requestDetails must be excluded from lite backup"
        );
    }

    #[tokio::test]
    async fn export_db_defaults_null_limit_reset_to_never() {
        let db = Db::open_in_memory().unwrap();
        db.call(|c| {
            c.execute(
                "INSERT INTO apiKeys(id, key, name, isActive, createdAt, limitType, limitValue, limitReset)
                 VALUES('k1', 'sk-test', 'test', 1, '2026-01-01T00:00:00Z', 'cost', 10.0, NULL)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();

        let exported = db.export_db().await.unwrap();
        let key = &exported["apiKeys"][0];
        assert_eq!(
            key["limit"],
            json!({ "type": "cost", "value": 10.0, "reset": "never" })
        );
    }
}

//! Encrypted replay cache for signed thinking blocks
//! (reference: `src/lib/db/repos/thinkingRepo.js`).
//!
//! Payloads live in the `thinkingCache` table as `base64(iv12 || ciphertext || tag16)`,
//! AES-256-GCM with AAD `"<cacheKey>:<expiresAt>"`. The 32-byte installation key stays
//! on disk at `DATA_DIR/auth/thinking-cache.key` (0600) and never enters SQLite.

use crate::db::{Db, DbError};
use base64::Engine;
use rusqlite::{params, OptionalExtension};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use ring::rand::{SecureRandom, SystemRandom};

/// `THINKING_LIMITS` (`open-sse/config/runtimeConfig.js`).
pub const TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const MAX_ITEM_BYTES: usize = 3 * 1024 * 1024;
const MAX_ROWS: i64 = 30_000;
const MAX_BYTES: i64 = 128 * 1024 * 1024;
const IV_BYTES: usize = 12;
/// GCM tag length appended to the ciphertext.
const TAG_BYTES: usize = 16;
const KEY_BYTES: usize = 32;
const KEY_FILE: &str = "thinking-cache.key";

static KEY: OnceLock<Option<[u8; KEY_BYTES]>> = OnceLock::new();
static KEY_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

/// `DATA_DIR/auth/thinking-cache.key`.
pub fn key_path(data_dir: &Path) -> PathBuf {
    data_dir.join("auth").join(KEY_FILE)
}

/// `DATA_DIR` inferred from the database file (`DATA_DIR/db/data.sqlite`).
pub fn data_dir_of(db: &Db) -> Option<PathBuf> {
    let path = db.path()?;
    let parent = path.parent()?.parent()?;
    Some(parent.to_path_buf())
}

fn read_or_create_key(path: &Path) -> Option<[u8; KEY_BYTES]> {
    if let Ok(bytes) = std::fs::read(path) {
        if bytes.len() == KEY_BYTES {
            let mut key = [0u8; KEY_BYTES];
            key.copy_from_slice(&bytes);
            return Some(key);
        }
        tracing::warn!(path = %path.display(), "invalid thinking cache key length; ignoring cache");
        return None;
    }
    let parent = path.parent()?;
    std::fs::create_dir_all(parent).ok()?;
    let mut key = [0u8; KEY_BYTES];
    SystemRandom::new().fill(&mut key).ok()?;
    // `wx` semantics: another process may have won the race.
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(mut file) => {
            use std::io::Write;
            file.write_all(&key).ok()?;
            drop(file);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
            Some(key)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let bytes = std::fs::read(path).ok()?;
            if bytes.len() != KEY_BYTES {
                return None;
            }
            let mut key = [0u8; KEY_BYTES];
            key.copy_from_slice(&bytes);
            Some(key)
        }
        Err(_) => None,
    }
}

fn key_for(data_dir: Option<&Path>) -> Option<[u8; KEY_BYTES]> {
    if let Some(key) = KEY.get() {
        return *key;
    }
    let data_dir = data_dir?;
    let _guard = KEY_LOCK.lock().ok()?;
    let path = key_path(data_dir);
    let loaded = read_or_create_key(&path);
    if loaded.is_none() {
        tracing::warn!("local thinking replay storage unavailable; skipping cached thinking");
    }
    KEY.get_or_init(|| loaded).as_ref().copied()
}

/// `cacheKey(kind, id)` — SHA-256 over the JSON tuple.
pub fn cache_key(kind: &str, id: &str) -> String {
    let tuple = serde_json::json!([kind, id]).to_string();
    hex::encode(Sha256::digest(tuple.as_bytes()))
}

fn seal(key: &[u8; KEY_BYTES], cache_key: &str, expires_at: i64, plain: &[u8]) -> Option<String> {
    let unbound = UnboundKey::new(&AES_256_GCM, key).ok()?;
    let sealing = LessSafeKey::new(unbound);
    let mut iv = [0u8; IV_BYTES];
    SystemRandom::new().fill(&mut iv).ok()?;
    let mut buf = plain.to_vec();
    let aad = format!("{cache_key}:{expires_at}");
    sealing
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(iv),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .ok()?;
    let mut out = Vec::with_capacity(IV_BYTES + buf.len());
    out.extend_from_slice(&iv);
    out.extend_from_slice(&buf);
    Some(base64::engine::general_purpose::STANDARD.encode(out))
}

fn open(key: &[u8; KEY_BYTES], cache_key: &str, expires_at: i64, payload: &str) -> Option<Vec<u8>> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .ok()?;
    if raw.len() < IV_BYTES + TAG_BYTES {
        return None;
    }
    let mut iv = [0u8; IV_BYTES];
    iv.copy_from_slice(&raw[..IV_BYTES]);
    let mut buf = raw[IV_BYTES..].to_vec();
    let unbound = UnboundKey::new(&AES_256_GCM, key).ok()?;
    let opening = LessSafeKey::new(unbound);
    let aad = format!("{cache_key}:{expires_at}");
    let plain = opening
        .open_in_place(
            Nonce::assume_unique_for_key(iv),
            Aad::from(aad.as_bytes()),
            &mut buf,
        )
        .ok()?;
    Some(plain.to_vec())
}

fn prune(conn: &rusqlite::Connection, now: i64) -> Result<(), DbError> {
    conn.execute("DELETE FROM thinkingCache WHERE expiresAt <= ?1", [now])?;
    let (rows, bytes): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(sizeBytes), 0) FROM thinkingCache",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if rows <= MAX_ROWS && bytes <= MAX_BYTES {
        return Ok(());
    }
    // Drop the rows closest to expiry first until both budgets fit.
    let mut stmt = conn.prepare(
        "SELECT key, sizeBytes FROM thinkingCache ORDER BY expiresAt DESC, rowid DESC OFFSET ?1",
    )?;
    let over_rows: Vec<String> = stmt
        .query_map([MAX_ROWS], |r| r.get::<_, String>(0))?
        .collect::<Result<_, _>>()?;
    for key in over_rows {
        conn.execute("DELETE FROM thinkingCache WHERE key = ?1", [&key])?;
    }
    let mut remaining = bytes;
    let mut oldest =
        conn.prepare("SELECT key, sizeBytes FROM thinkingCache ORDER BY expiresAt ASC, rowid ASC")?;
    let candidates: Vec<(String, i64)> = oldest
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<Result<_, _>>()?;
    for (key, size) in candidates {
        if remaining <= MAX_BYTES {
            break;
        }
        conn.execute("DELETE FROM thinkingCache WHERE key = ?1", [&key])?;
        remaining -= size;
    }
    Ok(())
}

impl Db {
    /// `readThinking(kind, id)`: decrypt one non-expired entry.
    pub async fn thinking_read(&self, kind: &str, id: &str) -> Option<Value> {
        let key_bytes = key_for(data_dir_of(self).as_deref())?;
        let cache_key = cache_key(kind, id);
        let now = chrono::Utc::now().timestamp_millis();
        let row_key = cache_key.clone();
        let row = self
            .call(move |c| {
                let row: Option<(String, i64)> = c
                    .query_row(
                        "SELECT payload, expiresAt FROM thinkingCache
                         WHERE key = ?1 AND expiresAt > ?2 AND sizeBytes <= ?3",
                        params![row_key, now, MAX_ITEM_BYTES as i64],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                Ok(row)
            })
            .await
            .ok()??;
        let plain = open(&key_bytes, &cache_key, row.1, &row.0)?;
        serde_json::from_slice(&plain).ok()
    }

    /// `writeThinking(changes)`: one transaction per completed turn; `None` deletes.
    pub async fn thinking_write(&self, changes: Vec<(String, String, Option<Value>)>) -> bool {
        if changes.is_empty() {
            return false;
        }
        let Some(key_bytes) = key_for(data_dir_of(self).as_deref()) else {
            return false;
        };
        let now = chrono::Utc::now().timestamp_millis();
        let expires_at = now + TTL_MS;
        let mut encrypted: Vec<(String, String, String)> = Vec::new();
        let mut deletes: Vec<String> = Vec::new();
        for (kind, id, value) in changes {
            let cache_key = cache_key(&kind, &id);
            match value {
                None => deletes.push(cache_key),
                Some(value) => {
                    let Ok(plain) = serde_json::to_vec(&value) else {
                        return false;
                    };
                    let Some(payload) = seal(&key_bytes, &cache_key, expires_at, &plain) else {
                        return false;
                    };
                    if payload.len() > MAX_ITEM_BYTES {
                        tracing::warn!("oversized thinking entry; skipping");
                        return false;
                    }
                    encrypted.push((cache_key, kind, payload));
                }
            }
        }
        self.call(move |c| {
            let tx = c.transaction()?;
            for key in deletes {
                tx.execute("DELETE FROM thinkingCache WHERE key = ?1", [&key])?;
            }
            for (key, kind, payload) in encrypted {
                tx.execute(
                    "INSERT OR REPLACE INTO thinkingCache(key, kind, expiresAt, sizeBytes, payload)
                     VALUES(?1, ?2, ?3, ?4, ?5)",
                    params![key, kind, expires_at, payload.len() as i64, payload],
                )?;
            }
            prune(&tx, now)?;
            tx.commit()?;
            Ok(true)
        })
        .await
        .unwrap_or(false)
    }

    /// All live entries of one kind, newest first (used to hydrate the RAM cache on boot).
    /// Returns `(payload, expiresAt)`.
    pub async fn thinking_load(&self, kind: &str) -> Vec<(Value, i64)> {
        let Some(key_bytes) = key_for(data_dir_of(self).as_deref()) else {
            return Vec::new();
        };
        let now = chrono::Utc::now().timestamp_millis();
        let kind = kind.to_string();
        let rows = self
            .call(move |c| {
                let mut stmt = c.prepare(
                    "SELECT key, payload, expiresAt FROM thinkingCache
                     WHERE kind = ?1 AND expiresAt > ?2 AND sizeBytes <= ?3
                     ORDER BY expiresAt DESC",
                )?;
                let rows = stmt
                    .query_map(params![kind, now, MAX_ITEM_BYTES as i64], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .await
            .unwrap_or_default();
        rows.into_iter()
            .filter_map(|(key, payload, expires_at)| {
                let plain = open(&key_bytes, &key, expires_at, &payload)?;
                serde_json::from_slice(&plain).ok().map(|v| (v, expires_at))
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn seal_open_roundtrip_and_tamper_rejection() {
        let key = [7u8; KEY_BYTES];
        let cache_key = cache_key("claude-turn", "abc");
        let payload = seal(&key, &cache_key, 42, b"{\"a\":1}").expect("seal");
        assert_eq!(
            open(&key, &cache_key, 42, &payload).as_deref(),
            Some(&b"{\"a\":1}"[..])
        );
        // Binding the entry to a different expiry invalidates the AAD.
        assert!(open(&key, &cache_key, 43, &payload).is_none());
        // Ciphertext tampering breaks the tag.
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(&payload)
            .unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xFF;
        let bad = base64::engine::general_purpose::STANDARD.encode(bytes);
        assert!(open(&key, &cache_key, 42, &bad).is_none());
    }

    #[tokio::test]
    async fn write_read_delete_through_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(dir.path()).unwrap();
        let value = serde_json::json!({ "segments": [{ "toolUseId": "t1" }] });
        assert!(
            db.thinking_write(vec![(
                "claude-turn".into(),
                "t1".into(),
                Some(value.clone())
            )])
            .await
        );
        assert_eq!(db.thinking_read("claude-turn", "t1").await, Some(value));
        assert_eq!(db.thinking_load("claude-turn").await.len(), 1);
        assert!(
            db.thinking_write(vec![("claude-turn".into(), "t1".into(), None)])
                .await
        );
        assert_eq!(db.thinking_read("claude-turn", "t1").await, None);
    }
}

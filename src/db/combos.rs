//! Model combos (reference: `src/lib/db/repos/combosRepo.js`).

use crate::db::{now_iso, parse_json, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;
use serde_json::{json, Map, Value};

/// A combo: an ordered list of `provider/model` (or nested combo) targets.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Combo {
    pub id: String,
    pub name: String,
    pub kind: Option<String>,
    pub models: Vec<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn row_to_combo(row: &Row<'_>) -> rusqlite::Result<Combo> {
    let models = parse_json(row.get("models")?, json!([]));
    Ok(Combo {
        id: row.get("id")?,
        name: row.get("name")?,
        kind: row.get("kind")?,
        models: models
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|m| m.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        created_at: row.get("createdAt")?,
        updated_at: row.get("updatedAt")?,
    })
}

fn get_where(conn: &rusqlite::Connection, col: &str, val: &str) -> Result<Option<Combo>, DbError> {
    Ok(conn
        .query_row(
            &format!("SELECT * FROM combos WHERE {col} = ?1"),
            [val],
            row_to_combo,
        )
        .optional()?)
}

impl Db {
    pub async fn get_combos(&self) -> Result<Vec<Combo>, DbError> {
        self.call(|c| {
            let mut stmt = c.prepare("SELECT * FROM combos ORDER BY createdAt ASC")?;
            let mut out = Vec::new();
            for r in stmt.query_map([], row_to_combo)? {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_combo_by_id(&self, id: &str) -> Result<Option<Combo>, DbError> {
        let id = id.to_string();
        self.call(move |c| get_where(c, "id", &id)).await
    }

    pub async fn get_combo_by_name(&self, name: &str) -> Result<Option<Combo>, DbError> {
        let name = name.to_string();
        self.call(move |c| get_where(c, "name", &name)).await
    }

    pub async fn create_combo(
        &self,
        name: &str,
        models: Vec<String>,
        kind: Option<String>,
    ) -> Result<Combo, DbError> {
        let now = now_iso();
        let combo = Combo {
            id: uuid::Uuid::new_v4().to_string(),
            name: strip_nul(name),
            kind: kind.filter(|s| !s.is_empty()).map(|s| strip_nul(&s)),
            models,
            created_at: now.clone(),
            updated_at: now,
        };
        let row = combo.clone();
        self.call(move |c| {
            c.execute(
                "INSERT INTO combos(id, name, kind, models, createdAt, updatedAt) VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
                params![row.id, row.name, row.kind, serde_json::to_string(&row.models)?, row.created_at, row.updated_at],
            )?;
            Ok(())
        })
        .await?;
        Ok(combo)
    }

    /// `updateCombo(id, data)` with `{...existing, ...data}` semantics on name/kind/models.
    pub async fn update_combo(
        &self,
        id: &str,
        patch: Map<String, Value>,
    ) -> Result<Option<Combo>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let Some(mut combo) = get_where(&tx, "id", &id)? else {
                return Ok(None);
            };
            if let Some(Value::String(n)) = patch.get("name") {
                combo.name = strip_nul(n);
            }
            if let Some(k) = patch.get("kind") {
                combo.kind = k.as_str().filter(|s| !s.is_empty()).map(strip_nul);
            }
            if let Some(m) = patch.get("models") {
                combo.models = m
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
            }
            combo.updated_at = now_iso();
            tx.execute(
                "UPDATE combos SET name = ?1, kind = ?2, models = ?3, updatedAt = ?4 WHERE id = ?5",
                params![
                    combo.name,
                    combo.kind,
                    serde_json::to_string(&combo.models)?,
                    combo.updated_at,
                    id
                ],
            )?;
            tx.commit()?;
            Ok(Some(combo))
        })
        .await
    }

    pub async fn delete_combo(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_string();
        self.call(move |c| Ok(c.execute("DELETE FROM combos WHERE id = ?1", [&id])? > 0))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn combo_crud() {
        let db = Db::open_in_memory().unwrap();
        let c = db
            .create_combo(
                "fast",
                vec!["openai/gpt-4o".into(), "anthropic/claude".into()],
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            db.get_combo_by_name("fast")
                .await
                .unwrap()
                .unwrap()
                .models
                .len(),
            2
        );
        let u = db
            .update_combo(
                &c.id,
                json!({"models":["x/y"]}).as_object().cloned().unwrap(),
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u.models, vec!["x/y"]);
        assert!(db.delete_combo(&c.id).await.unwrap());
        assert!(db.get_combo_by_name("fast").await.unwrap().is_none());
    }
}

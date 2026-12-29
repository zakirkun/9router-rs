//! Organizations for grouping API keys (additive fork extension; no upstream reference).

use crate::db::{now_iso, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Organization {
    pub id: String,
    pub name: String,
    pub note: Option<String>,
    pub is_active: bool,
    pub created_at: String,
    pub updated_at: String,
}

fn row_to_org(row: &Row<'_>) -> rusqlite::Result<Organization> {
    Ok(Organization {
        id: row.get("id")?,
        name: row.get("name")?,
        note: row
            .get::<_, Option<String>>("note")?
            .filter(|s| !s.is_empty()),
        is_active: row.get::<_, Option<i64>>("isActive")? == Some(1),
        created_at: row.get("createdAt")?,
        updated_at: row.get("updatedAt")?,
    })
}

fn get_where(conn: &rusqlite::Connection, id: &str) -> Result<Option<Organization>, DbError> {
    Ok(conn
        .query_row(
            "SELECT * FROM organizations WHERE id = ?1",
            [id],
            row_to_org,
        )
        .optional()?)
}

impl Db {
    pub async fn get_organizations(&self) -> Result<Vec<Organization>, DbError> {
        self.call(|c| {
            let mut stmt = c.prepare("SELECT * FROM organizations ORDER BY createdAt ASC")?;
            let mut out = Vec::new();
            for r in stmt.query_map([], row_to_org)? {
                out.push(r?);
            }
            Ok(out)
        })
        .await
    }

    pub async fn get_organization_by_id(&self, id: &str) -> Result<Option<Organization>, DbError> {
        let id = id.to_string();
        self.call(move |c| get_where(c, &id)).await
    }

    pub async fn insert_organization(
        &self,
        name: &str,
        note: Option<String>,
    ) -> Result<Organization, DbError> {
        let now = now_iso();
        let org = Organization {
            id: uuid::Uuid::new_v4().to_string(),
            name: strip_nul(name),
            note: note.map(|s| strip_nul(&s)).filter(|s| !s.is_empty()),
            is_active: true,
            created_at: now.clone(),
            updated_at: now,
        };
        let row = org.clone();
        self.call(move |c| {
            c.execute(
                "INSERT INTO organizations(id, name, note, isActive, createdAt, updatedAt) VALUES(?1, ?2, ?3, 1, ?4, ?5)",
                params![row.id, row.name, row.note, row.created_at, row.updated_at],
            )?;
            Ok(())
        })
        .await?;
        Ok(org)
    }

    pub async fn update_organization(
        &self,
        updated: Organization,
    ) -> Result<Option<Organization>, DbError> {
        self.call(move |c| {
            if get_where(c, &updated.id)?.is_none() {
                return Ok(None);
            }
            c.execute(
                "UPDATE organizations SET name = ?1, note = ?2, isActive = ?3, updatedAt = ?4 WHERE id = ?5",
                params![
                    strip_nul(&updated.name),
                    updated.note.as_deref().filter(|s| !s.is_empty()).map(strip_nul),
                    if updated.is_active { 1 } else { 0 },
                    updated.updated_at,
                    updated.id,
                ],
            )?;
            get_where(c, &updated.id)
        })
        .await
    }

    /// Delete org and untag its keys so they remain usable individually.
    pub async fn delete_organization(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let exists = get_where(&tx, &id)?.is_some();
            if !exists {
                return Ok(false);
            }
            tx.execute(
                "UPDATE apiKeys SET organizationId = NULL WHERE organizationId = ?1",
                [&id],
            )?;
            tx.execute("DELETE FROM organizations WHERE id = ?1", [&id])?;
            tx.commit()?;
            Ok(true)
        })
        .await
    }

    pub async fn is_organization_active(&self, id: &str) -> Result<bool, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let active: Option<Option<i64>> = c
                .query_row(
                    "SELECT isActive FROM organizations WHERE id = ?1",
                    [&id],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .optional()?;
            Ok(active == Some(Some(1)))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn org_lifecycle_and_key_untag() {
        let db = Db::open_in_memory().unwrap();
        let org = db
            .insert_organization("Acme", Some("notes".into()))
            .await
            .unwrap();
        assert!(db.is_organization_active(&org.id).await.unwrap());
        let key = db
            .insert_api_key_with_org("k", "sk-org-key", "m", None, None, Some(&org.id))
            .await
            .unwrap();
        assert_eq!(key.organization_id.as_deref(), Some(org.id.as_str()));
        assert_eq!(db.get_api_keys_by_org(&org.id).await.unwrap().len(), 1);
        let mut upd = org.clone();
        upd.is_active = false;
        upd.name = "Acme Off".into();
        upd.updated_at = now_iso();
        db.update_organization(upd).await.unwrap().unwrap();
        assert!(!db.is_organization_active(&org.id).await.unwrap());
        assert!(!db.validate_api_key("sk-org-key").await.unwrap());
        assert!(db.delete_organization(&org.id).await.unwrap());
        assert!(db.get_api_keys_by_org(&org.id).await.unwrap().is_empty());
        assert!(db
            .get_api_key_by_id(&key.id)
            .await
            .unwrap()
            .unwrap()
            .organization_id
            .is_none());
    }
}

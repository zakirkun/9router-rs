//! Provider nodes (custom OpenAI/Anthropic-compatible endpoints)
//! (reference: `src/lib/db/repos/nodesRepo.js`).

use crate::db::{now_iso, parse_json, strip_nul, Db, DbError};
use rusqlite::{params, OptionalExtension, Row};
use serde_json::{json, Map, Value};

const FIXED: &[&str] = &["id", "type", "name", "createdAt", "updatedAt"];

fn row_to_node(row: &Row<'_>) -> rusqlite::Result<Map<String, Value>> {
    let data: Option<String> = row.get("data")?;
    let mut out = Map::new();
    if let Value::Object(extra) = parse_json(data, json!({})) {
        for (k, v) in extra {
            if !FIXED.contains(&k.as_str()) {
                out.insert(k, v);
            }
        }
    }
    out.insert("id".into(), json!(row.get::<_, String>("id")?));
    out.insert("type".into(), json!(row.get::<_, Option<String>>("type")?));
    out.insert("name".into(), json!(row.get::<_, Option<String>>("name")?));
    out.insert(
        "createdAt".into(),
        json!(row.get::<_, String>("createdAt")?),
    );
    out.insert(
        "updatedAt".into(),
        json!(row.get::<_, String>("updatedAt")?),
    );
    Ok(out)
}

fn upsert(conn: &rusqlite::Connection, n: &Map<String, Value>) -> Result<(), DbError> {
    let s = |k: &str| {
        n.get(k)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .map(strip_nul)
    };
    let rest: Map<String, Value> = n
        .iter()
        .filter(|(k, _)| !FIXED.contains(&k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    conn.execute(
        "INSERT INTO providerNodes(id, type, name, data, createdAt, updatedAt) VALUES(?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET type=excluded.type, name=excluded.name, data=excluded.data, updatedAt=excluded.updatedAt",
        params![s("id"), s("type"), s("name"), serde_json::to_string(&Value::Object(rest))?, s("createdAt"), s("updatedAt")],
    )?;
    Ok(())
}

fn get(conn: &rusqlite::Connection, id: &str) -> Result<Option<Map<String, Value>>, DbError> {
    Ok(conn
        .query_row(
            "SELECT * FROM providerNodes WHERE id = ?1",
            [id],
            row_to_node,
        )
        .optional()?)
}

impl Db {
    /// `getProviderNodes({ type })`.
    pub async fn get_provider_nodes(
        &self,
        node_type: Option<&str>,
    ) -> Result<Vec<Map<String, Value>>, DbError> {
        let node_type = node_type.map(str::to_string);
        self.call(move |c| {
            let mut out = Vec::new();
            match &node_type {
                Some(t) => {
                    let mut stmt = c.prepare("SELECT * FROM providerNodes WHERE type = ?1")?;
                    for r in stmt.query_map([t], row_to_node)? {
                        out.push(r?);
                    }
                }
                None => {
                    let mut stmt = c.prepare("SELECT * FROM providerNodes")?;
                    for r in stmt.query_map([], row_to_node)? {
                        out.push(r?);
                    }
                }
            }
            Ok(out)
        })
        .await
    }

    /// `getProviderNodeById(id)`.
    pub async fn get_provider_node_by_id(
        &self,
        id: &str,
    ) -> Result<Option<Map<String, Value>>, DbError> {
        let id = id.to_string();
        self.call(move |c| get(c, &id)).await
    }

    /// `createProviderNode(data)`.
    pub async fn create_provider_node(
        &self,
        data: Map<String, Value>,
    ) -> Result<Map<String, Value>, DbError> {
        self.call(move |c| {
            let now = now_iso();
            let mut node = Map::new();
            let id = data
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            node.insert("id".into(), json!(id));
            for k in ["type", "name", "prefix", "apiType", "baseUrl"] {
                if let Some(v) = data.get(k) {
                    node.insert(k.into(), v.clone());
                }
            }
            node.insert("createdAt".into(), json!(now));
            node.insert("updatedAt".into(), json!(now));
            upsert(c, &node)?;
            Ok(node)
        })
        .await
    }

    /// `updateProviderNode(id, data)`.
    pub async fn update_provider_node(
        &self,
        id: &str,
        data: Map<String, Value>,
    ) -> Result<Option<Map<String, Value>>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let Some(mut merged) = get(&tx, &id)? else {
                return Ok(None);
            };
            for (k, v) in data {
                merged.insert(k, v);
            }
            merged.insert("id".into(), json!(id));
            merged.insert("updatedAt".into(), json!(now_iso()));
            upsert(&tx, &merged)?;
            tx.commit()?;
            Ok(Some(merged))
        })
        .await
    }

    /// `deleteProviderNode(id)` (also drops the node's custom models).
    pub async fn delete_provider_node(
        &self,
        id: &str,
    ) -> Result<Option<Map<String, Value>>, DbError> {
        let id = id.to_string();
        self.call(move |c| {
            let tx = c.transaction()?;
            let Some(removed) = get(&tx, &id)? else {
                return Ok(None);
            };
            tx.execute("DELETE FROM providerNodes WHERE id = ?1", [&id])?;
            tx.execute(
                "DELETE FROM kv WHERE scope = 'customModels' AND key LIKE ?1",
                [format!("{id}|%")],
            )?;
            tx.commit()?;
            Ok(Some(removed))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn node_crud() {
        let db = Db::open_in_memory().unwrap();
        let n = db
            .create_provider_node(
                json!({"type":"openai-compatible","name":"Local","prefix":"loc","apiType":"chat","baseUrl":"http://x/v1"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            )
            .await
            .unwrap();
        let id = n["id"].as_str().unwrap().to_string();
        let list = db
            .get_provider_nodes(Some("openai-compatible"))
            .await
            .unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0]["prefix"], json!("loc"));
        let up = db
            .update_provider_node(&id, json!({"prefix":"l2"}).as_object().cloned().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(up["prefix"], json!("l2"));
        assert!(db.delete_provider_node(&id).await.unwrap().is_some());
        assert!(db.get_provider_nodes(None).await.unwrap().is_empty());
    }
}

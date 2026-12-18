//! Combos CRUD endpoints: `GET/POST /api/combos`, `GET/PUT/DELETE /api/combos/{id}`
//! (reference: `src/app/api/combos/route.js`, `src/app/api/combos/[id]/route.js`).

use crate::db::ConnectionFilter;
use crate::error::json_response;
use crate::registry;
use crate::server::api::providers_ext::{hydrate_creds_proxy, resolve_cursor_models};
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashSet;

fn is_valid_combo_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `GET /api/combos`.
pub async fn list_combos(State(state): State<AppState>) -> Response {
    match state.db.get_combos().await {
        Ok(combos) => json_response(200, &json!({ "combos": combos }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch combos" }), &[]),
    }
}

/// `POST /api/combos`.
pub async fn create_combo(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Name is required" }), &[]);
    };
    if !is_valid_combo_name(name) {
        return json_response(
            400,
            &json!({ "error": "Name can only contain letters, numbers, -, _ and ." }),
            &[],
        );
    }
    if matches!(state.db.get_combo_by_name(name).await, Ok(Some(_))) {
        return json_response(400, &json!({ "error": "Combo name already exists" }), &[]);
    }
    let models: Vec<String> = body
        .get("models")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let kind = body
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    match state.db.create_combo(name, models, kind).await {
        Ok(combo) => json_response(201, &json!(combo), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to create combo" }), &[]),
    }
}

/// `GET /api/combos/{id}`.
pub async fn get_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.db.get_combo_by_id(&id).await {
        Ok(Some(combo)) => json_response(200, &json!(combo), &[]),
        Ok(None) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch combo" }), &[]),
    }
}

/// `PUT /api/combos/{id}`.
pub async fn update_combo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body_bytes: Bytes,
) -> Response {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    if let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if !is_valid_combo_name(name) {
            return json_response(
                400,
                &json!({ "error": "Name can only contain letters, numbers, -, _ and ." }),
                &[],
            );
        }
        if let Ok(Some(existing)) = state.db.get_combo_by_name(name).await {
            if existing.id != id {
                return json_response(400, &json!({ "error": "Combo name already exists" }), &[]);
            }
        }
    }

    let prev = state.db.get_combo_by_id(&id).await.ok().flatten();
    match state.db.update_combo(&id, body).await {
        Ok(Some(combo)) => {
            if let Some(ref p) = prev {
                state.combo_rotation.reset(Some(&p.name));
            }
            if prev.as_ref().is_none_or(|p| p.name != combo.name) {
                state.combo_rotation.reset(Some(&combo.name));
            }
            json_response(200, &json!(combo), &[])
        }
        Ok(None) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update combo" }), &[]),
    }
}

/// `DELETE /api/combos/{id}`.
pub async fn delete_combo(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let prev = state.db.get_combo_by_id(&id).await.ok().flatten();
    match state.db.delete_combo(&id).await {
        Ok(true) => {
            if let Some(ref p) = prev {
                state.combo_rotation.reset(Some(&p.name));
            }
            json_response(200, &json!({ "success": true }), &[])
        }
        Ok(false) => json_response(404, &json!({ "error": "Combo not found" }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to delete combo" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct PresetsQuery {
    pub source: Option<String>,
}

/// Resolve live Cursor model catalog from the first active `cursor` connection, if any
/// (`fetchCursorLiveModels` in `src/app/api/combos/presets/route.js`).
async fn fetch_cursor_live_models(state: &AppState) -> Option<Vec<Value>> {
    let connections = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: Some("cursor".to_string()),
            is_active: Some(true),
        })
        .await
        .ok()?;
    let conn = connections
        .into_iter()
        .find(|c| c.provider == "cursor" && c.is_active)?;
    let mut creds = Credentials::from_connection(&conn);
    hydrate_creds_proxy(&state.db, &mut creds, false).await;
    let models = resolve_cursor_models(&state.http, &creds, false).await?;
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

pub(crate) fn build_preset_items(
    source: &str,
    live_models: Option<&[Value]>,
    existing_names: &HashSet<String>,
) -> Vec<Value> {
    let alias = match source {
        "cursor" => "cu",
        "claude" => "cc",
        _ => return Vec::new(),
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if source == "cursor" {
        if let Some(live) = live_models.filter(|l| !l.is_empty()) {
            for entry in live {
                let id = entry
                    .as_str()
                    .or_else(|| entry.get("id").and_then(Value::as_str))
                    .unwrap_or("");
                if !is_valid_combo_name(id) || !seen.insert(id.to_string()) {
                    continue;
                }
                out.push(json!({
                    "name": id,
                    "models": [format!("{alias}/{id}")],
                    "exists": existing_names.contains(id),
                }));
            }
            return out;
        }
    }
    if let Some(models) = registry::registry().provider_models.get(alias) {
        for m in models {
            if !is_valid_combo_name(&m.id) || !seen.insert(m.id.clone()) {
                continue;
            }
            out.push(json!({
                "name": m.id,
                "models": [format!("{alias}/{}", m.id)],
                "exists": existing_names.contains(&m.id),
            }));
        }
    }
    if source == "claude" {
        // Matches `_reference_9router/src/lib/comboPresets.js` + `CLI_TOOLS.claude`.
        for (name, target) in [
            ("fable", "cc/claude-fable-5"),
            ("opus", "cc/claude-opus-5"),
            ("sonnet", "cc/claude-sonnet-5"),
            ("haiku", "cc/claude-haiku-4-5-20251001"),
            ("default", "cc/claude-sonnet-5"),
            ("opusplan", "cc/claude-opus-5"),
        ] {
            if seen.insert(name.to_string()) {
                out.push(json!({
                    "name": name,
                    "models": [target],
                    "exists": existing_names.contains(name),
                }));
            }
        }
    }
    out
}

/// `GET /api/combos/presets?source=cursor|claude` — preview default combo presets.
pub async fn preview_presets(
    State(state): State<AppState>,
    Query(q): Query<PresetsQuery>,
) -> Response {
    let source = q.source.as_deref().unwrap_or("");
    if !matches!(source, "cursor" | "claude") {
        return json_response(
            400,
            &json!({ "error": "source must be 'cursor' or 'claude'" }),
            &[],
        );
    }
    let combos = state.db.get_combos().await.unwrap_or_default();
    let existing: HashSet<String> = combos.into_iter().map(|c| c.name).collect();
    let live = if source == "cursor" {
        fetch_cursor_live_models(&state).await
    } else {
        None
    };
    let items = build_preset_items(source, live.as_deref(), &existing);
    let to_skip = items
        .iter()
        .filter(|i| i.get("exists") == Some(&Value::Bool(true)))
        .count();
    let to_create = items.len().saturating_sub(to_skip);
    json_response(
        200,
        &json!({
            "source": source,
            "items": items,
            "toCreate": to_create,
            "toSkip": to_skip,
        }),
        &[],
    )
}

/// `POST /api/combos/presets` — create missing preset combos for `source` (`cursor` | `claude`).
pub async fn create_presets(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body: Value = serde_json::from_slice(&body_bytes).unwrap_or_else(|_| json!({}));
    let source = body.get("source").and_then(Value::as_str).unwrap_or("");
    if !matches!(source, "cursor" | "claude") {
        return json_response(
            400,
            &json!({ "error": "source must be 'cursor' or 'claude'" }),
            &[],
        );
    }
    let combos = state.db.get_combos().await.unwrap_or_default();
    let existing: HashSet<String> = combos.into_iter().map(|c| c.name).collect();
    let live = if source == "cursor" {
        fetch_cursor_live_models(&state).await
    } else {
        None
    };
    let items = build_preset_items(source, live.as_deref(), &existing);
    let mut created = Vec::new();
    let mut skipped = Vec::new();

    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if item.get("exists") == Some(&Value::Bool(true)) {
            skipped.push(name.to_string());
            continue;
        }
        let models: Vec<String> = item
            .get("models")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if let Ok(combo) = state.db.create_combo(name, models, None).await {
            created.push(combo);
        }
    }

    json_response(
        200,
        &json!({
            "source": source,
            "created": created,
            "skipped": skipped,
            "createdCount": created.len(),
            "skippedCount": skipped.len(),
        }),
        &[],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_presets_prefer_live_models_and_deduplicate() {
        let live = vec![
            json!({ "id": "claude-4.7-sonnet", "name": "Claude 4.7 Sonnet" }),
            json!({ "id": "claude-4.7-sonnet", "name": "Duplicate" }),
            json!({ "id": "bad/slash", "name": "Invalid combo name" }),
            json!({ "id": "gpt-5.4", "name": "GPT 5.4" }),
        ];
        let mut existing = HashSet::new();
        existing.insert("gpt-5.4".to_string());

        let items = build_preset_items("cursor", Some(&live), &existing);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "claude-4.7-sonnet");
        assert_eq!(items[0]["models"], json!(["cu/claude-4.7-sonnet"]));
        assert_eq!(items[0]["exists"], false);
        assert_eq!(items[1]["name"], "gpt-5.4");
        assert_eq!(items[1]["models"], json!(["cu/gpt-5.4"]));
        assert_eq!(items[1]["exists"], true);
    }

    #[test]
    fn cursor_presets_fallback_to_static_when_live_empty() {
        let items = build_preset_items("cursor", None, &HashSet::new());
        assert!(!items.is_empty());
        assert!(items.iter().any(|i| i["name"] == "default"));
    }
}

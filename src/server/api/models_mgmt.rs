//! Custom models & disabled models management endpoints:
//! `GET/POST/DELETE /api/models/custom`, `GET/POST/DELETE /api/models/disabled`
//! (reference: `src/app/api/models/custom/route.js`, `src/app/api/models/disabled/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Map, Value};

const VALID_CAP_KEYS: &[&str] = &[
    "vision",
    "pdf",
    "audioInput",
    "videoInput",
    "tools",
    "thinking",
    "reasoning",
    "streaming",
    "jsonMode",
];

/// `GET /api/models/custom`.
pub async fn list_custom_models(State(state): State<AppState>) -> Response {
    match state.db.get_custom_models().await {
        Ok(models) => json_response(200, &json!({ "models": models }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to fetch custom models" }),
            &[],
        ),
    }
}

/// `POST /api/models/custom`.
pub async fn add_custom_model(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let pa = body
        .get("providerAlias")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let (Some(provider_alias), Some(model_id)) = (pa, id) else {
        return json_response(
            400,
            &json!({ "error": "providerAlias and id required" }),
            &[],
        );
    };
    let model_type = body
        .get("type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("llm");

    let mut entry = Map::new();
    entry.insert("providerAlias".into(), json!(provider_alias));
    entry.insert("id".into(), json!(model_id));
    entry.insert("type".into(), json!(model_type));
    if let Some(name) = body.get("name").and_then(Value::as_str) {
        entry.insert("name".into(), json!(name));
    }
    if let Some(caps_obj) = body.get("caps").and_then(Value::as_object) {
        let mut clean = Map::new();
        for (k, v) in caps_obj {
            if VALID_CAP_KEYS.contains(&k.as_str()) && v.is_boolean() {
                clean.insert(k.clone(), v.clone());
            }
        }
        if !clean.is_empty() {
            entry.insert("caps".into(), Value::Object(clean));
        }
    }
    if let Some(upstream_id) = body
        .get("upstreamModelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 256 && !s.contains(['\r', '\n', '\0']))
    {
        entry.insert("upstreamModelId".into(), json!(upstream_id));
    }

    match state.db.add_custom_model(Value::Object(entry)).await {
        Ok(added) => json_response(200, &json!({ "success": true, "added": added }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to add custom model" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct DeleteCustomQuery {
    #[serde(rename = "providerAlias")]
    pub provider_alias: Option<String>,
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub model_type: Option<String>,
}

/// `DELETE /api/models/custom?providerAlias=...&id=...[&type=llm]`.
pub async fn delete_custom_model(
    State(state): State<AppState>,
    Query(q): Query<DeleteCustomQuery>,
) -> Response {
    let (Some(pa), Some(id)) = (
        q.provider_alias.filter(|s| !s.is_empty()),
        q.id.filter(|s| !s.is_empty()),
    ) else {
        return json_response(
            400,
            &json!({ "error": "providerAlias and id required" }),
            &[],
        );
    };
    let ty = q
        .model_type
        .as_deref()
        .filter(|s| !s.is_empty())
        .unwrap_or("llm");
    match state.db.delete_custom_model(&pa, &id, ty).await {
        Ok(()) => json_response(200, &json!({ "success": true }), &[]),
        Err(_) => json_response(
            500,
            &json!({ "error": "Failed to delete custom model" }),
            &[],
        ),
    }
}

#[derive(Deserialize)]
pub struct DisabledQuery {
    #[serde(rename = "providerAlias")]
    pub provider_alias: Option<String>,
    pub id: Option<String>,
}

/// `GET /api/models/disabled[?providerAlias=xxx]`.
pub async fn get_disabled_models(
    State(state): State<AppState>,
    Query(q): Query<DisabledQuery>,
) -> Response {
    let Ok(all) = state.db.get_disabled_models().await else {
        return json_response(
            500,
            &json!({ "error": "Failed to fetch disabled models" }),
            &[],
        );
    };
    if let Some(pa) = q.provider_alias.filter(|s| !s.is_empty()) {
        let ids = all.get(&pa).cloned().unwrap_or_else(|| json!([]));
        return json_response(200, &json!({ "ids": ids }), &[]);
    }
    json_response(200, &json!({ "disabled": all }), &[])
}

/// `POST /api/models/disabled` — body `{ providerAlias, ids: [...] }`.
pub async fn disable_models(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let pa = body
        .get("providerAlias")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let ids = body.get("ids").and_then(Value::as_array);
    let (Some(provider_alias), Some(id_arr)) = (pa, ids) else {
        return json_response(
            400,
            &json!({ "error": "providerAlias and ids[] required" }),
            &[],
        );
    };
    let list: Vec<String> = id_arr
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    match state.db.disable_models(provider_alias, list).await {
        Ok(_) => json_response(200, &json!({ "success": true }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to disable models" }), &[]),
    }
}

/// `DELETE /api/models/disabled?providerAlias=xxx[&id=yyy]`.
pub async fn enable_models(
    State(state): State<AppState>,
    Query(q): Query<DisabledQuery>,
) -> Response {
    let Some(pa) = q.provider_alias.filter(|s| !s.is_empty()) else {
        return json_response(400, &json!({ "error": "providerAlias required" }), &[]);
    };
    let ids: Vec<String> = q.id.filter(|s| !s.is_empty()).into_iter().collect();
    match state.db.enable_models(&pa, ids).await {
        Ok(()) => json_response(200, &json!({ "success": true }), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to enable models" }), &[]),
    }
}

/// `GET /api/models` — full enriched built-in + custom model catalog with aliases,
/// thinking levels, capabilities, and disabled flags.
pub async fn list_all_models_catalog(State(state): State<AppState>) -> Response {
    let aliases = state.db.get_model_aliases().await.unwrap_or_default();
    let custom = state.db.get_custom_models().await.unwrap_or_default();
    let disabled = state.db.get_disabled_models().await.unwrap_or_default();
    let mut catalog = Vec::new();
    for prov_id in crate::registry::provider_ids() {
        let alias = crate::registry::provider_alias(prov_id);
        let disabled_set: std::collections::HashSet<String> = disabled
            .get(&alias)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        for m in crate::registry::models::models_for_provider(&alias) {
            let caps = crate::registry::capabilities::get_capabilities_for_model(prov_id, &m.id);
            let thinking = crate::registry::capabilities::get_thinking_levels(Some(prov_id), &m.id);
            catalog.push(json!({
                "id": m.id,
                "name": m.name.as_deref().unwrap_or(&m.id),
                "provider": prov_id,
                "providerAlias": alias,
                "type": m.model_type.as_deref().unwrap_or("llm"),
                "disabled": disabled_set.contains(&m.id),
                "thinkingLevels": thinking,
                "capabilities": {
                    "vision": caps.vision,
                    "pdf": caps.pdf,
                    "audioInput": caps.audio_input,
                    "videoInput": caps.video_input,
                    "tools": caps.tools,
                    "reasoning": caps.reasoning,
                    "contextLength": caps.context_length,
                    "maxOutputTokens": caps.max_output_tokens,
                },
            }));
        }
    }
    json_response(
        200,
        &json!({
            "models": catalog,
            "customModels": custom,
            "aliases": aliases,
            "disabled": disabled,
        }),
        &[],
    )
}

/// `PUT /api/models` — set model alias with conflict detection against combos and existing aliases.
pub async fn put_models_alias(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let (Some(alias), Some(model)) = (
        body.get("alias")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        body.get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) else {
        return json_response(
            400,
            &json!({ "error": "alias and model are required" }),
            &[],
        );
    };
    if let Ok(combos) = state.db.get_combos().await {
        if combos.iter().any(|c| c.name == alias) {
            return json_response(
                409,
                &json!({ "error": format!("Alias '{alias}' conflicts with an existing combo") }),
                &[],
            );
        }
    }
    match state
        .db
        .kv_set(crate::db::kv::scope::MODEL_ALIASES, alias, json!(model))
        .await
    {
        Ok(()) => json_response(
            200,
            &json!({ "success": true, "alias": alias, "model": model }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `GET /api/models/catalog-sync` — inspect local catalog sync metadata.
pub async fn catalog_sync_get(State(state): State<AppState>) -> Response {
    let meta = state
        .db
        .kv_get(crate::db::kv::scope::SETTINGS_META, "catalogSync")
        .await
        .ok()
        .flatten()
        .unwrap_or_else(|| json!({ "lastSyncedAt": Value::Null, "source": "embedded" }));
    json_response(200, &json!({ "status": "ok", "sync": meta }), &[])
}

/// `POST /api/models/catalog-sync` — trigger on-demand catalog sync record update.
pub async fn catalog_sync_post(State(state): State<AppState>) -> Response {
    let now = crate::db::now_iso();
    let val = json!({
        "lastSyncedAt": now,
        "providerCount": crate::registry::provider_ids().len(),
        "source": "embedded",
    });
    let _ = state
        .db
        .kv_set(
            crate::db::kv::scope::SETTINGS_META,
            "catalogSync",
            val.clone(),
        )
        .await;
    json_response(200, &json!({ "success": true, "sync": val }), &[])
}

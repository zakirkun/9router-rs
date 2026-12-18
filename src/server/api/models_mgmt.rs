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
    "imageOutput",
    "audioOutput",
    "search",
    "tools",
    "thinking",
    "reasoning",
    "streaming",
    "jsonMode",
];

const VALID_NUMERIC_CAP_KEYS: &[&str] = &["contextWindow", "maxOutput"];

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
            if (VALID_CAP_KEYS.contains(&k.as_str()) && v.is_boolean())
                || (VALID_NUMERIC_CAP_KEYS.contains(&k.as_str())
                    && v.as_f64().is_some_and(|n| n.is_finite() && n > 0.0))
            {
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
        Ok(added) => {
            crate::catalog::refresh_custom_caps_from_db(&state.db).await;
            json_response(200, &json!({ "success": true, "added": added }), &[])
        }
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
        Ok(()) => {
            crate::catalog::refresh_custom_caps_from_db(&state.db).await;
            json_response(200, &json!({ "success": true }), &[])
        }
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

/// `GET /api/models` — matches `src/app/api/models/route.js`.
pub async fn list_all_models_catalog(State(state): State<AppState>) -> Response {
    let aliases = state.db.get_model_aliases().await.unwrap_or_default();
    let custom = state.db.get_custom_models().await.unwrap_or_default();
    let disabled = state.db.get_disabled_models().await.unwrap_or_default();
    let mut models: Vec<Value> = Vec::new();
    let mut seen_full = std::collections::HashSet::new();
    let mut seen_routed = std::collections::HashSet::new();

    for prov_id in crate::registry::provider_ids() {
        let alias = crate::registry::provider_alias(prov_id);
        let is_disabled = |mid: &str| {
            let in_alias = disabled
                .get(&alias)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(mid)));
            let in_prov = disabled
                .get(prov_id)
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(mid)));
            in_alias || in_prov
        };
        for m in crate::registry::models::models_for_provider(&alias) {
            if m.kind_or_default() != "llm" || is_disabled(&m.id) {
                continue;
            }
            let full_model = format!("{prov_id}/{}", m.id);
            let routed_model = format!("{alias}/{}", m.id);
            seen_full.insert(full_model.clone());
            seen_routed.insert(routed_model.clone());

            let caps = crate::registry::capabilities::get_capabilities_for_model(prov_id, &m.id);
            let thinking = crate::registry::capabilities::get_thinking_levels(Some(prov_id), &m.id);
            let alias_val = aliases
                .get(&full_model)
                .and_then(Value::as_str)
                .unwrap_or(&m.id);
            let mut obj = Map::new();
            obj.insert("provider".into(), json!(prov_id));
            obj.insert("model".into(), json!(m.id));
            obj.insert("name".into(), json!(m.name.as_deref().unwrap_or(&m.id)));
            obj.insert("fullModel".into(), json!(full_model));
            obj.insert("routedModel".into(), json!(routed_model));
            obj.insert("alias".into(), json!(alias_val));
            if let Some(levels) = thinking.filter(|v| !v.is_empty()) {
                obj.insert("thinking_levels".into(), json!(levels));
            }
            obj.insert(
                "caps".into(),
                json!({
                    "vision": caps.vision,
                    "search": caps.search,
                    "reasoning": caps.reasoning,
                    "contextWindow": caps.context_length,
                    "maxOutput": caps.max_output_tokens,
                }),
            );
            models.push(Value::Object(obj));
        }
    }

    for cm in custom {
        let Some(id) = cm
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let kind = cm
            .get("kind")
            .or_else(|| cm.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("llm");
        if kind != "llm" {
            continue;
        }
        let Some(pa) = cm
            .get("providerAlias")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let full_model = format!("{pa}/{id}");
        if seen_routed.contains(&full_model) || seen_full.contains(&full_model) {
            continue;
        }
        let provider_id = crate::registry::resolve_provider_alias(pa);
        let caps = crate::registry::capabilities::get_capabilities_for_model(&provider_id, id);
        let thinking = crate::registry::capabilities::get_thinking_levels(Some(&provider_id), id);
        let alias_val = aliases
            .get(&full_model)
            .and_then(Value::as_str)
            .unwrap_or(id);
        let mut caps_obj = Map::new();
        caps_obj.insert("vision".into(), json!(caps.vision));
        caps_obj.insert("search".into(), json!(caps.search));
        caps_obj.insert("reasoning".into(), json!(caps.reasoning));
        caps_obj.insert("contextWindow".into(), json!(caps.context_length));
        caps_obj.insert("maxOutput".into(), json!(caps.max_output_tokens));
        if let Some(custom_caps) = cm.get("caps").and_then(Value::as_object) {
            for (k, v) in custom_caps {
                caps_obj.insert(k.clone(), v.clone());
            }
        }
        let mut obj = Map::new();
        obj.insert("provider".into(), json!(pa));
        obj.insert("model".into(), json!(id));
        obj.insert(
            "name".into(),
            json!(cm.get("name").and_then(Value::as_str).unwrap_or(id)),
        );
        obj.insert("fullModel".into(), json!(full_model));
        obj.insert("routedModel".into(), json!(full_model));
        obj.insert("alias".into(), json!(alias_val));
        if let Some(levels) = thinking.filter(|v| !v.is_empty()) {
            obj.insert("thinking_levels".into(), json!(levels));
        }
        obj.insert("caps".into(), Value::Object(caps_obj));
        models.push(Value::Object(obj));
    }

    json_response(200, &json!({ "models": models }), &[])
}

/// `PUT /api/models` — matches `src/app/api/models/route.js`.
pub async fn put_models_alias(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Model and alias required" }), &[]);
    };
    let (Some(model), Some(alias)) = (
        body.get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
        body.get("alias")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty()),
    ) else {
        return json_response(400, &json!({ "error": "Model and alias required" }), &[]);
    };
    let existing = state.db.get_model_aliases().await.unwrap_or_default();
    if existing
        .iter()
        .any(|(k, v)| v.as_str() == Some(alias) && k != model)
    {
        return json_response(400, &json!({ "error": "Alias already in use" }), &[]);
    }
    match state
        .db
        .kv_set(crate::db::kv::scope::MODEL_ALIASES, model, json!(alias))
        .await
    {
        Ok(()) => json_response(
            200,
            &json!({ "success": true, "model": model, "alias": alias }),
            &[],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to update alias" }), &[]),
    }
}

/// `GET /api/models/catalog-sync` — sync status and what the catalog file currently holds
/// (reference: `src/app/api/models/catalog-sync/route.js`).
pub async fn catalog_sync_get(State(state): State<AppState>) -> Response {
    let payload = crate::catalog::build_catalog_sync_get_payload(&state.config.data_dir);
    json_response(200, &payload, &[])
}

/// `POST /api/models/catalog-sync` — run a sync now instead of waiting for the daily timer
/// (reference: `src/app/api/models/catalog-sync/route.js`).
pub async fn catalog_sync_post(State(state): State<AppState>) -> Response {
    match crate::catalog::sync_model_catalog(&state).await {
        Some(result) => json_response(200, &json!({ "success": true, "result": result }), &[]),
        None => {
            let err = crate::catalog::get_sync_state(&state.config.data_dir)
                .last_error
                .unwrap_or_else(|| "sync in progress".to_string());
            json_response(503, &json!({ "error": err }), &[])
        }
    }
}

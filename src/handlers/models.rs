//! `GET /v1/models` handler
//! (reference: `src/app/api/v1/models/route.js`).

use crate::error::{error_response, json_response};
use crate::registry;
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use indexmap::{IndexMap, IndexSet};
use serde::Deserialize;
use serde_json::{json, Map, Value};

const LLM_KIND: &str = "llm";

fn map_model_type_to_kind(raw: Option<&str>) -> &str {
    match raw {
        Some("image") => "image",
        Some("tts") => "tts",
        Some("embedding") => "embedding",
        Some("stt") => "stt",
        Some("imageToText") => "imageToText",
        Some("video") => "video",
        Some("systemone") => "systemone",
        _ => LLM_KIND,
    }
}

fn infer_kind_from_unknown_model_id(model_id: &str) -> &'static str {
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("embed") {
        return "embedding";
    }
    if lower.contains("tts")
        || lower.contains("speech")
        || lower.contains("audio")
        || lower.contains("voice")
    {
        return "tts";
    }
    if lower.contains("image")
        || lower.contains("imagen")
        || lower.contains("dall-e")
        || lower.contains("dalle")
        || lower.contains("flux")
        || lower.contains("sdxl")
        || lower.contains("sd-")
        || lower.contains("stable-diffusion")
    {
        return "image";
    }
    LLM_KIND
}

fn provider_matches_kinds(provider_id: &str, kind_filter: &[&str]) -> bool {
    let Some(entry) = registry::entry(provider_id) else {
        return kind_filter.contains(&LLM_KIND);
    };
    let Some(kinds) = entry.extra.get("serviceKinds").and_then(Value::as_array) else {
        return kind_filter.contains(&LLM_KIND);
    };
    if kinds.is_empty() {
        return kind_filter.contains(&LLM_KIND);
    }
    kind_filter
        .iter()
        .any(|k| kinds.iter().any(|sk| sk.as_str() == Some(*k)))
}

fn strip_prefix_alias(model_id: &str, aliases: &[&str]) -> String {
    for a in aliases {
        if !a.is_empty() {
            if let Some(rest) = model_id.strip_prefix(a).and_then(|s| s.strip_prefix('/')) {
                return rest.to_string();
            }
        }
    }
    model_id.to_string()
}

/// Build the OpenAI-compatible models list filtered by service kinds.
pub async fn build_models_list(state: &AppState, kind_filter: &[&str]) -> Vec<Value> {
    let connections: Vec<crate::db::Connection> = state
        .db
        .get_provider_connections(crate::db::ConnectionFilter {
            provider: None,
            is_active: Some(true),
        })
        .await
        .unwrap_or_default();

    let combos = state.db.get_combos().await.unwrap_or_default();
    let custom_models = state.db.get_custom_models().await.unwrap_or_default();
    let model_aliases = state.db.get_model_aliases().await.unwrap_or_default();
    let disabled_by_alias = state.db.get_disabled_models().await.unwrap_or_default();

    let is_disabled = |alias: &str, model_id: &str| -> bool {
        disabled_by_alias
            .get(alias)
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(model_id)))
    };

    let mut active_by_provider: IndexMap<String, Option<crate::db::Connection>> = IndexMap::new();
    for conn in &connections {
        active_by_provider
            .entry(conn.provider.clone())
            .or_insert_with(|| Some(conn.clone()));
    }
    for (id, entry) in &registry::registry().providers {
        if entry.no_auth && !active_by_provider.contains_key(id) {
            active_by_provider.insert(id.clone(), None);
        }
    }

    let mut models: Vec<Value> = Vec::new();

    // Combos first
    for combo in &combos {
        let kind = combo.kind.as_deref().unwrap_or(LLM_KIND);
        if !kind_filter.contains(&kind) {
            continue;
        }
        let mut entry = Map::new();
        entry.insert("id".into(), json!(combo.name));
        entry.insert("object".into(), json!("model"));
        entry.insert("owned_by".into(), json!("combo"));
        if kind == "webSearch" || kind == "webFetch" {
            entry.insert("kind".into(), json!(kind));
        }
        models.push(Value::Object(entry));
    }

    if connections.is_empty() {
        for (alias, provider_models) in &registry::registry().provider_models {
            let provider_id = registry::resolve_provider_alias(alias);
            if !provider_matches_kinds(&provider_id, kind_filter) {
                continue;
            }
            for m in provider_models {
                let kind = map_model_type_to_kind(m.model_type.as_deref());
                if !kind_filter.contains(&kind) {
                    continue;
                }
                if is_disabled(alias, &m.id) || is_disabled(&provider_id, &m.id) {
                    continue;
                }
                let caps = registry::capabilities::get_capabilities_for_model(&provider_id, &m.id);
                let mut obj = Map::new();
                obj.insert("id".into(), json!(format!("{alias}/{}", m.id)));
                obj.insert("object".into(), json!("model"));
                obj.insert("owned_by".into(), json!(alias));
                obj.insert("capabilities".into(), caps_to_json(&caps));
                if let Some(ctx) = caps.context_length {
                    obj.insert("context_length".into(), json!(ctx));
                }
                if let Some(max_out) = caps.max_output_tokens {
                    obj.insert("max_completion_tokens".into(), json!(max_out));
                }
                models.push(Value::Object(obj));
            }
        }
        for cm in &custom_models {
            let Some(id) = cm.get("id").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            let cm_type = cm.get("type").and_then(Value::as_str);
            if cm_type.is_some_and(|t| t != "llm") || !kind_filter.contains(&LLM_KIND) {
                continue;
            }
            let Some(pa) = cm.get("providerAlias").and_then(Value::as_str) else {
                continue;
            };
            models.push(json!({
                "id": format!("{pa}/{id}"),
                "object": "model",
                "owned_by": pa,
            }));
        }
    } else {
        for (provider_id, conn_opt) in &active_by_provider {
            if !provider_matches_kinds(provider_id, kind_filter) {
                continue;
            }
            let static_alias = registry::provider_alias(provider_id);
            let output_alias = conn_opt
                .as_ref()
                .and_then(|c| {
                    c.provider_specific_data()
                        .get("prefix")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_else(|| static_alias.clone());

            let provider_models = registry::registry()
                .provider_models
                .get(&static_alias)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let static_kind_by_id: IndexMap<&str, &str> = provider_models
                .iter()
                .map(|m| {
                    (
                        m.id.as_str(),
                        map_model_type_to_kind(m.model_type.as_deref()),
                    )
                })
                .collect();

            let enabled_models: Vec<String> = conn_opt
                .as_ref()
                .and_then(|c| {
                    c.provider_specific_data()
                        .get("enabledModels")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                })
                .unwrap_or_default();

            let raw_ids: Vec<String> = if !enabled_models.is_empty() {
                enabled_models
            } else {
                provider_models.iter().map(|m| m.id.clone()).collect()
            };

            let aliases_slice = [
                output_alias.as_str(),
                static_alias.as_str(),
                provider_id.as_str(),
            ];
            let mut merged_ids: IndexSet<String> = IndexSet::new();
            for raw in raw_ids {
                let stripped = strip_prefix_alias(&raw, &aliases_slice);
                if !stripped.trim().is_empty() {
                    merged_ids.insert(stripped);
                }
            }

            let mut custom_kind_by_id: IndexMap<String, String> = IndexMap::new();
            for cm in &custom_models {
                let Some(id) = cm.get("id").and_then(Value::as_str).map(str::trim) else {
                    continue;
                };
                if id.is_empty() {
                    continue;
                }
                let kind = cm
                    .get("kind")
                    .or_else(|| cm.get("type"))
                    .and_then(Value::as_str)
                    .unwrap_or(LLM_KIND);
                let allow_as_llm = kind == "imageToText" && kind_filter.contains(&LLM_KIND);
                if !kind_filter.contains(&kind) && !allow_as_llm {
                    continue;
                }
                let pa = cm
                    .get("providerAlias")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if pa == static_alias.as_str() || pa == output_alias || pa == provider_id {
                    custom_kind_by_id.insert(id.to_string(), kind.to_string());
                    merged_ids.insert(id.to_string());
                }
            }

            for full_val in model_aliases.values() {
                let Some(full) = full_val.as_str() else {
                    continue;
                };
                if !full.contains('/') {
                    continue;
                }
                if aliases_slice
                    .iter()
                    .any(|a| !a.is_empty() && full.starts_with(&format!("{a}/")))
                {
                    let stripped = strip_prefix_alias(full, &aliases_slice);
                    if !stripped.trim().is_empty() {
                        merged_ids.insert(stripped);
                    }
                }
            }

            for model_id in merged_ids {
                let kind = custom_kind_by_id
                    .get(&model_id)
                    .map(String::as_str)
                    .or_else(|| static_kind_by_id.get(model_id.as_str()).copied())
                    .unwrap_or_else(|| infer_kind_from_unknown_model_id(&model_id));
                let allow_as_llm = kind == "imageToText" && kind_filter.contains(&LLM_KIND);
                if !kind_filter.contains(&kind) && !allow_as_llm {
                    continue;
                }
                if is_disabled(&output_alias, &model_id)
                    || is_disabled(&static_alias, &model_id)
                    || is_disabled(provider_id, &model_id)
                {
                    continue;
                }
                let mut obj = Map::new();
                obj.insert("id".into(), json!(format!("{output_alias}/{model_id}")));
                obj.insert("object".into(), json!("model"));
                obj.insert("owned_by".into(), json!(output_alias));
                if kind == LLM_KIND || allow_as_llm {
                    let caps =
                        registry::capabilities::get_capabilities_for_model(provider_id, &model_id);
                    obj.insert("capabilities".into(), caps_to_json(&caps));
                    if let Some(ctx) = caps.context_length {
                        obj.insert("context_length".into(), json!(ctx));
                    }
                    if let Some(max_out) = caps.max_output_tokens {
                        obj.insert("max_completion_tokens".into(), json!(max_out));
                    }
                }
                models.push(Value::Object(obj));
            }
        }
    }

    // Dedupe by id preserving insertion order
    let mut seen: IndexSet<String> = IndexSet::new();
    models
        .into_iter()
        .filter(|m| {
            m.get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| seen.insert(id.to_string()))
        })
        .collect()
}

fn caps_to_json(caps: &registry::capabilities::Capabilities) -> Value {
    let mut m = Map::new();
    m.insert("vision".into(), json!(caps.vision));
    m.insert("pdf".into(), json!(caps.pdf));
    m.insert("audioInput".into(), json!(caps.audio_input));
    m.insert("videoInput".into(), json!(caps.video_input));
    m.insert("tools".into(), json!(caps.tools));
    m.insert("reasoning".into(), json!(caps.reasoning));
    if let Some(ctx) = caps.context_length {
        m.insert("contextWindow".into(), json!(ctx));
    }
    if let Some(max_out) = caps.max_output_tokens {
        m.insert("maxOutput".into(), json!(max_out));
    }
    Value::Object(m)
}

/// `GET /v1/models` (and `/api/v1/models`).
pub async fn handle_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let query = uri.query();
    let list = build_models_list(&state, &[LLM_KIND]).await;
    let filtered = match get_key_access_context(&state.db, &headers, query).await {
        Ok(Some(mut ctx)) => ctx
            .filter_models(&state.db, list.clone())
            .await
            .unwrap_or(list),
        _ => list,
    };
    json_response(
        200,
        &json!({ "object": "list", "data": filtered }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

#[derive(Deserialize)]
pub struct ModelInfoQuery {
    pub id: Option<String>,
    pub kind: Option<String>,
}

async fn build_single_model_info(state: &AppState, raw_id: &str, kind_hint: Option<&str>) -> Value {
    let info = get_model_info(&state.db, raw_id).await.ok();
    let provider = info
        .as_ref()
        .and_then(|i| i.provider.clone())
        .unwrap_or_else(|| "combo".to_string());
    let model = info.map(|i| i.model).unwrap_or_else(|| raw_id.to_string());
    let alias = registry::provider_alias(&provider);
    let model_entry = registry::find_model(&alias, &model);
    let kind = kind_hint
        .map(str::to_string)
        .or_else(|| {
            model_entry
                .and_then(|m| m.model_type.as_deref())
                .map(|t| map_model_type_to_kind(Some(t)).to_string())
        })
        .unwrap_or_else(|| infer_kind_from_unknown_model_id(&model).to_string());

    let caps = registry::capabilities::get_capabilities_for_model(&provider, &model);
    let pricing = state
        .db
        .get_pricing_for_model(Some(&provider), &model)
        .await
        .ok()
        .flatten();
    let endpoint = match kind.as_str() {
        "embedding" => "/v1/embeddings",
        "image" => "/v1/images/generations",
        "tts" => "/v1/audio/speech",
        "stt" => "/v1/audio/transcriptions",
        _ => "/v1/chat/completions",
    };

    let mut out = Map::new();
    out.insert("id".into(), json!(raw_id));
    out.insert("object".into(), json!("model"));
    out.insert(
        "name".into(),
        json!(model_entry
            .and_then(|m| m.name.as_deref())
            .unwrap_or(&model)),
    );
    out.insert("provider".into(), json!(provider));
    out.insert("owned_by".into(), json!(alias));
    out.insert("kind".into(), json!(kind));
    out.insert("endpoint".into(), json!(endpoint));
    out.insert("capabilities".into(), caps_to_json(&caps));
    if let Some(ctx) = caps.context_length {
        out.insert("context_length".into(), json!(ctx));
        out.insert("contextWindow".into(), json!(ctx));
    }
    if let Some(max_out) = caps.max_output_tokens {
        out.insert("max_completion_tokens".into(), json!(max_out));
        out.insert("maxOutput".into(), json!(max_out));
    }
    if let Some(rate) = pricing {
        out.insert("pricing".into(), json!(rate));
    }
    Value::Object(out)
}

/// `GET /v1/models/info?id={alias}/{modelId}[&kind=...]`.
pub async fn handle_model_info(
    State(state): State<AppState>,
    Query(q): Query<ModelInfoQuery>,
) -> Response {
    let Some(id) = q.id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()) else {
        return error_response(400, "Missing required query parameter 'id'", &[]);
    };
    let info = build_single_model_info(&state, &id, q.kind.as_deref()).await;
    json_response(
        200,
        &info,
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

/// `GET /v1beta/models` — Gemini-native models list schema
/// (reference: `src/app/api/v1beta/models/route.js`).
pub async fn handle_gemini_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let query = uri.query();
    let list = build_models_list(&state, &[LLM_KIND]).await;
    let filtered = match get_key_access_context(&state.db, &headers, query).await {
        Ok(Some(mut ctx)) => ctx
            .filter_models(&state.db, list.clone())
            .await
            .unwrap_or(list),
        _ => list,
    };
    let models: Vec<Value> = filtered
        .into_iter()
        .filter_map(|m| {
            let id = m.get("id").and_then(Value::as_str)?;
            let ctx = m
                .get("context_length")
                .and_then(Value::as_i64)
                .unwrap_or(1_048_576);
            let max_out = m
                .get("max_completion_tokens")
                .and_then(Value::as_i64)
                .unwrap_or(65_536);
            Some(json!({
                "name": format!("models/{id}"),
                "baseModelId": id,
                "displayName": id,
                "description": format!("9Router model {id}"),
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
                "inputTokenLimit": ctx,
                "outputTokenLimit": max_out,
            }))
        })
        .collect();
    json_response(
        200,
        &json!({ "models": models }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

/// `GET /v1/models/{*model}` — kind slug list (`/v1/models/{image|tts|stt|embedding|image-to-text|web}`)
/// OR OpenAI single-model retrieval (404 when unknown).
pub async fn handle_model_by_id(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(model_id): Path<String>,
) -> Response {
    let trimmed = model_id.trim().trim_start_matches('/');
    if trimmed.is_empty() {
        return error_response(400, "Model ID is required", &[]);
    }

    // Kind-filtered list slugs matching `src/app/api/v1/models/[...model]/route.js`
    let kind_filter: Option<&[&str]> = match trimmed {
        "image" | "images" => Some(&["image"]),
        "tts" | "speech" => Some(&["tts"]),
        "stt" | "transcriptions" => Some(&["stt"]),
        "embedding" | "embeddings" => Some(&["embedding"]),
        "image-to-text" | "imageToText" => Some(&["imageToText"]),
        "web" | "search" => Some(&["webSearch", "webFetch"]),
        "video" | "videos" => Some(&["video"]),
        "systemone" => Some(&["systemone"]),
        _ => None,
    };
    if let Some(kinds) = kind_filter {
        let query = uri.query();
        let list = build_models_list(&state, kinds).await;
        let filtered = match get_key_access_context(&state.db, &headers, query).await {
            Ok(Some(mut ctx)) => ctx
                .filter_models(&state.db, list.clone())
                .await
                .unwrap_or(list),
            _ => list,
        };
        return json_response(
            200,
            &json!({ "object": "list", "data": filtered }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }

    // Verify model exists in catalog, combos, aliases, or custom models before returning 200
    let known_combo = state
        .db
        .get_combo_by_name(trimmed)
        .await
        .ok()
        .flatten()
        .is_some();
    let known_alias = state
        .db
        .get_model_aliases()
        .await
        .ok()
        .is_some_and(|a| a.contains_key(trimmed));
    let info = get_model_info(&state.db, trimmed).await.ok();
    let known_provider = info
        .as_ref()
        .and_then(|i| i.provider.as_deref())
        .is_some_and(|p| {
            registry::entry(p).is_some()
                || registry::is_openai_compatible(p)
                || registry::is_anthropic_compatible(p)
        });
    if !known_combo && !known_alias && !known_provider {
        return json_response(
            404,
            &json!({
                "error": {
                    "message": format!("Model '{trimmed}' not found"),
                    "type": "invalid_request_error",
                    "code": "model_not_found"
                }
            }),
            &[("access-control-allow-origin".to_string(), "*".to_string())],
        );
    }

    let detail = build_single_model_info(&state, trimmed, None).await;
    json_response(
        200,
        &detail,
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

//! `GET /v1/models` handler
//! (reference: `src/app/api/v1/models/route.js`).

use crate::error::json_response;
use crate::registry;
use crate::routing::key_access::get_key_access_context;
use crate::state::AppState;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use indexmap::{IndexMap, IndexSet};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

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

    // Saved per-provider live catalogs (`readProviderCatalogs(activeCatalogProviders(...))`).
    // `routable` ids the provider accepts but did not list are appended so they stay selectable.
    let catalog_providers: std::collections::HashSet<String> = connections
        .iter()
        .filter(|c| crate::catalog_providers::supports_live_catalog(c))
        .map(|c| c.provider.clone())
        .collect();
    let mut saved_models: HashMap<String, Vec<Value>> =
        match state.db.read_provider_catalogs(&catalog_providers).await {
            Ok(mut catalogs) => {
                for entry in catalogs.values_mut() {
                    if let Some(routable) = entry.routable.take() {
                        let visible: std::collections::HashSet<String> = entry
                            .models
                            .iter()
                            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                            .collect();
                        for id in routable {
                            if !visible.contains(&id) {
                                entry.models.push(json!({ "id": id }));
                            }
                        }
                    }
                }
                crate::catalog_providers::catalog_models_by_provider(&catalogs)
                    .into_iter()
                    .filter_map(|(provider, value)| {
                        value.as_array().cloned().map(|models| (provider, models))
                    })
                    .collect()
            }
            Err(_) => HashMap::new(),
        };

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

            let mut raw_ids: Vec<String> = if !enabled_models.is_empty() {
                enabled_models.clone()
            } else {
                provider_models.iter().map(|m| m.id.clone()).collect()
            };

            // Saved live catalog wins over the static seed unless the user pinned
            // `enabledModels` (reference: `saved?.length ? { models: saved } : ...`).
            let live_models: Vec<Value> = if enabled_models.is_empty() {
                saved_models.remove(provider_id).unwrap_or_default()
            } else {
                Vec::new()
            };
            let mut live_kind_by_id: IndexMap<String, String> = IndexMap::new();
            let mut live_by_id: IndexMap<String, Value> = IndexMap::new();
            if !live_models.is_empty() {
                raw_ids = live_models
                    .iter()
                    .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_string))
                    .collect();
                for m in live_models {
                    let Some(id) = m.get("id").and_then(Value::as_str) else {
                        continue;
                    };
                    // Live catalogs often omit `type`: keep a known non-LLM static
                    // classification instead of treating every live id as chat.
                    let kind = static_kind_by_id
                        .get(id)
                        .copied()
                        .filter(|k| *k != LLM_KIND)
                        .unwrap_or_else(|| {
                            map_model_type_to_kind(
                                m.get("kind")
                                    .or_else(|| m.get("type"))
                                    .and_then(Value::as_str),
                            )
                        });
                    live_kind_by_id.insert(id.to_string(), kind.to_string());
                    live_by_id.insert(id.to_string(), m.clone());
                }
            }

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
                    .or_else(|| live_kind_by_id.get(model_id.as_str()).map(String::as_str))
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
                    let mut caps =
                        registry::capabilities::get_capabilities_for_model(provider_id, &model_id);
                    // A live row may report its own limits: they win over the pattern table.
                    if let Some(live) = live_by_id.get(&model_id) {
                        if let Some(v) = live.get("contextLength").and_then(Value::as_i64) {
                            caps.context_length = Some(v);
                        }
                        if let Some(v) = live.get("maxOutputTokens").and_then(Value::as_i64) {
                            caps.max_output_tokens = Some(v);
                        }
                        if let Some(v) = live.get("isVL").and_then(Value::as_bool) {
                            caps.vision = v;
                        }
                        if let Some(v) = live.get("isReasoning").and_then(Value::as_bool) {
                            caps.reasoning = v;
                        }
                    }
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

const TTS_VOICES_API: &[&str] = &[
    "elevenlabs",
    "edge-tts",
    "deepgram",
    "inworld",
    "local-device",
];

fn kind_endpoint(kind: &str) -> Option<&'static str> {
    match kind {
        "llm" | "imageToText" => Some("/v1/chat/completions"),
        "image" => Some("/v1/images/generations"),
        "tts" => Some("/v1/audio/speech"),
        "stt" => Some("/v1/audio/transcriptions"),
        "embedding" => Some("/v1/embeddings"),
        "webSearch" => Some("/v1/search"),
        "webFetch" => Some("/v1/fetch"),
        _ => None,
    }
}

fn build_model_info_entry(
    alias: &str,
    provider_id: &str,
    model_id: &str,
    model_name: &str,
    kind: &str,
    model_entry: Option<&registry::ModelEntry>,
    extra_params: Option<&[&str]>,
) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), json!(format!("{alias}/{model_id}")));
    out.insert("name".into(), json!(model_name));
    out.insert("kind".into(), json!(kind));
    out.insert("owned_by".into(), json!(alias));
    out.insert(
        "endpoint".into(),
        match kind_endpoint(kind) {
            Some(ep) => json!(ep),
            None => Value::Null,
        },
    );
    if let Some(m) = model_entry {
        if let Some(ref p) = m.params {
            out.insert("params".into(), json!(p));
        }
        for key in ["capabilities", "options", "dimensions", "contextWindow"] {
            if let Some(v) = m.extra.get(key) {
                out.insert(key.into(), v.clone());
            }
        }
    } else if let Some(p) = extra_params {
        out.insert("params".into(), json!(p));
    }
    if kind == "tts" && TTS_VOICES_API.contains(&provider_id) {
        out.insert(
            "voicesUrl".into(),
            json!(format!("/v1/audio/voices?provider={provider_id}")),
        );
    }
    if kind == "webSearch" {
        if let Some(cfg) = registry::entry(provider_id)
            .and_then(|e| e.extra.get("searchConfig"))
            .and_then(Value::as_object)
        {
            if let Some(v) = cfg.get("searchTypes") {
                out.insert("searchTypes".into(), v.clone());
            }
            if let Some(v) = cfg.get("maxMaxResults") {
                out.insert("maxResults".into(), v.clone());
            }
            if let Some(v) = cfg.get("requiredOptions") {
                out.insert("required".into(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn lookup_model_info(full_id: &str, requested_kind: Option<&str>) -> Option<Value> {
    let (alias, model_id) = full_id.split_once('/')?;
    if alias.is_empty() || model_id.is_empty() {
        return None;
    }
    let provider_id = registry::resolve_provider_alias(alias);
    let provider_info = registry::entry(&provider_id);
    let list = registry::registry()
        .provider_models
        .get(alias)
        .or_else(|| registry::registry().provider_models.get(&provider_id))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let matched = if let Some(rk) = requested_kind {
        list.iter()
            .find(|x| x.id == model_id && x.kind_or_default() == rk)
    } else {
        list.iter().find(|x| x.id == model_id)
    };
    if let Some(m) = matched {
        let kind = m.kind_or_default();
        let name = m.name.as_deref().unwrap_or(&m.id);
        return Some(build_model_info_entry(
            alias,
            &provider_id,
            &m.id,
            name,
            kind,
            Some(m),
            None,
        ));
    }
    if model_id == "search" {
        if let Some(entry) = provider_info.filter(|e| e.extra.contains_key("searchConfig")) {
            let pname = entry
                .display
                .as_ref()
                .and_then(|d| d.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&provider_id);
            return Some(build_model_info_entry(
                alias,
                &provider_id,
                "search",
                &format!("{pname} Search"),
                "webSearch",
                None,
                Some(&[
                    "query",
                    "max_results",
                    "country",
                    "language",
                    "time_range",
                    "domain_filter",
                    "search_type",
                ]),
            ));
        }
    }
    if model_id == "fetch" {
        if let Some(entry) = provider_info.filter(|e| e.extra.contains_key("fetchConfig")) {
            let pname = entry
                .display
                .as_ref()
                .and_then(|d| d.get("name"))
                .and_then(Value::as_str)
                .unwrap_or(&provider_id);
            return Some(build_model_info_entry(
                alias,
                &provider_id,
                "fetch",
                &format!("{pname} Fetch"),
                "webFetch",
                None,
                Some(&["url", "format", "max_characters"]),
            ));
        }
    }
    None
}

/// `GET /v1/models/info?id={alias}/{modelId}[&kind=...]` — matches `src/app/api/v1/models/info/route.js`.
pub async fn handle_model_info(Query(q): Query<ModelInfoQuery>) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let Some(id) = q.id.filter(|s| !s.is_empty()) else {
        return json_response(
            400,
            &json!({
                "error": {
                    "message": "Missing required query param: id (e.g. ?id=openai/dall-e-3)",
                    "type": "invalid_request_error"
                }
            }),
            &cors,
        );
    };
    let Some(info) = lookup_model_info(&id, q.kind.as_deref()) else {
        return json_response(
            404,
            &json!({
                "error": {
                    "message": format!("Model not found: {id}"),
                    "type": "not_found"
                }
            }),
            &cors,
        );
    };
    json_response(200, &info, &cors)
}

/// `GET /v1beta/models` — matches `src/app/api/v1beta/models/route.js`.
pub async fn handle_gemini_models() -> Response {
    let mut models: Vec<Value> = Vec::new();
    let mut seen: IndexSet<String> = IndexSet::new();

    for (provider, provider_models) in &registry::registry().provider_models {
        for m in provider_models {
            let display_name = m.name.as_deref().unwrap_or(&m.id);
            let full_name = format!("models/{provider}/{}", m.id);
            if seen.insert(full_name.clone()) {
                models.push(json!({
                    "name": full_name,
                    "displayName": display_name,
                    "description": format!("{provider} model: {display_name}"),
                    "supportedGenerationMethods": ["generateContent"],
                    "inputTokenLimit": 128000,
                    "outputTokenLimit": 8192,
                }));
            }
            if provider == "gemini" {
                let bare_name = format!("models/{}", m.id);
                if seen.insert(bare_name.clone()) {
                    models.push(json!({
                        "name": bare_name,
                        "displayName": display_name,
                        "description": format!("Gemini model: {display_name}"),
                        "supportedGenerationMethods": ["generateContent", "streamGenerateContent"],
                        "inputTokenLimit": 128000,
                        "outputTokenLimit": 8192,
                    }));
                }
            }
        }
    }

    json_response(
        200,
        &json!({ "models": models }),
        &[("access-control-allow-origin".to_string(), "*".to_string())],
    )
}

/// `GET /v1/models/{*model}` — matches `src/app/api/v1/models/[...model]/route.js`.
pub async fn handle_model_by_id(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    Path(model_id): Path<String>,
) -> Response {
    let cors = [("access-control-allow-origin".to_string(), "*".to_string())];
    let identifier = model_id
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let segments: Vec<&str> = model_id.split('/').filter(|s| !s.is_empty()).collect();
    let kind_filter: Option<&[&str]> = if segments.len() == 1 {
        match identifier.as_str() {
            "image" => Some(&["image"]),
            "tts" => Some(&["tts"]),
            "stt" => Some(&["stt"]),
            "embedding" => Some(&["embedding"]),
            "image-to-text" => Some(&["imageToText"]),
            "web" => Some(&["webSearch", "webFetch"]),
            _ => None,
        }
    } else {
        None
    };

    let query = uri.query();
    let mut key_ctx = get_key_access_context(&state.db, &headers, query)
        .await
        .ok()
        .flatten();

    if let Some(kinds) = kind_filter {
        let list = build_models_list(&state, kinds).await;
        let data = match key_ctx.as_mut() {
            Some(ctx) => ctx
                .filter_models(&state.db, list.clone())
                .await
                .unwrap_or(list),
            None => list,
        };
        return json_response(200, &json!({ "object": "list", "data": data }), &cors);
    }

    let list = build_models_list(&state, &[LLM_KIND]).await;
    let models = match key_ctx.as_mut() {
        Some(ctx) => ctx
            .filter_models(&state.db, list.clone())
            .await
            .unwrap_or(list),
        None => list,
    };
    if let Some(matched) = models
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(identifier.as_str()))
    {
        return json_response(200, &matched, &cors);
    }

    json_response(
        404,
        &json!({
            "error": {
                "message": format!("The model '{identifier}' does not exist or you do not have access to it."),
                "type": "invalid_request_error",
                "code": "model_not_found"
            }
        }),
        &cors,
    )
}

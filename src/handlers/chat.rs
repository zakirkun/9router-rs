//! Top-level chat entry handler (`POST /v1/chat/completions`, `/v1/messages`, `/v1/responses`)
//! (reference: `src/sse/handlers/chat.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::error::{error_response, unavailable_response, upstream_response_headers};
use crate::formats::detect_format_by_endpoint;
use crate::handlers::bypass::handle_bypass_request;
use crate::handlers::chat_core::{handle_chat_core, ChatCoreArgs, ChatCoreResult};
use crate::routing::capacity_adapter::{detect_required_capabilities, maybe_strip_for_adapter};
use crate::routing::combo::{
    extract_prompt_state, handle_combo_chat_with_options, handle_fusion_chat,
    normalize_sticky_limit, order_models_by_choice, parse_smart_route_answer, ComboOptions,
    FusionTuning, DEFAULT_SYSTEMONE_ROUTER_MODEL, MAX_STATE_CHARS,
};
use crate::routing::credentials::{mark_account_unavailable, CredentialLookup};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::{get_combo_models, get_model_info};
use crate::state::AppState;
use crate::translator::formats::claude::classify_claude_error;
use crate::types::RawHeaders;
use crate::util::strip_model_context_marker;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::HeaderMap;
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

const MAX_COMBO_DEPTH: usize = 8;

/// Axum handler for OpenAI chat completions, Claude messages, and OpenAI Responses endpoints.
pub async fn handle_chat(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    handle_chat_body(&state, &headers, uri.path(), uri.query(), body).await
}

/// Core entry point accepting an already-parsed JSON body (reused by `/v1beta/models/*`).
pub async fn handle_chat_body(
    state: &AppState,
    headers: &HeaderMap,
    endpoint: &str,
    query: Option<&str>,
    mut body: Value,
) -> Response {
    // Strip Claude Code `[1m]` context marker before model/combo resolution
    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let (mut original_model, context_marker) = strip_model_context_marker(&raw_model);
    if context_marker.is_some() {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("model".into(), json!(original_model));
        }
    }

    let api_key = extract_client_api_key(headers, query);
    let settings = state.db.get_settings().await.unwrap_or_default();

    let require_key = state
        .config
        .require_api_key_env
        .unwrap_or_else(|| settings.require_api_key());
    if require_key {
        let Some(ref key) = api_key else {
            return error_response(401, "Missing API key", &[]);
        };
        if !state.db.validate_api_key(key).await.unwrap_or(false) {
            return error_response(401, "Invalid API key", &[]);
        }
    }

    // Resolve raw headers early & ALWAYS strip internal compaction override header so it never leaks upstream
    let mut raw_headers = header_map_to_raw(headers);
    let compact_header_raw = raw_headers.remove("x-9router-compact-model");

    if original_model.is_empty() {
        return error_response(400, "Missing model", &[]);
    }

    // Per-key access control on the requested model FIRST (`chat.js` L103-114)
    let mut key_ctx = match get_key_access_context(&state.db, headers, query).await {
        Ok(c) => c,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    if let Some(ctx) = key_ctx.as_mut() {
        match ctx.enforce(&state.db, &original_model).await {
            Ok(Some(denied)) => return denied,
            Ok(None) => {}
            Err(e) => return error_response(500, &e.to_string(), &[]),
        }
    }

    // Claude Code compaction routing override (`getClaudeCompactModel` in `chat.js` L35-44, L121-128)
    let compact_model_candidate = resolve_claude_compact_model(
        headers,
        endpoint,
        &body,
        compact_header_raw.as_deref(),
        &settings,
    );
    if let Some(cm_raw) = compact_model_candidate {
        let (cm, _) = strip_model_context_marker(&cm_raw);
        if !cm.is_empty() && cm != original_model {
            if let Some(ctx) = key_ctx.as_mut() {
                match ctx.enforce(&state.db, &cm).await {
                    Ok(Some(denied)) => return denied,
                    Ok(None) => {}
                    Err(e) => return error_response(500, &e.to_string(), &[]),
                }
            }
            tracing::info!(from = %original_model, to = %cm, "compaction routing override");
            original_model = cm;
            if let Some(obj) = body.as_object_mut() {
                obj.insert("model".into(), json!(original_model));
            }
        }
    }

    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cc_filter_naming = settings.cc_filter_naming();

    // Bypass warmup/skip/naming requests before combo rotation
    if let Some(bypass) =
        handle_bypass_request(&body, &original_model, &user_agent, cc_filter_naming)
    {
        return bypass;
    }

    // Apply global custom prompt (active preset in `customPromptConfig` or legacy `settings.customPrompt`)
    if let Some(prompt) = resolve_active_custom_prompt(&settings) {
        apply_global_custom_prompt(&mut body, &prompt);
    }

    // Apply RTK tool-result compression, Caveman/Ponytail/CustomPromptPairs & REA Allow
    crate::rtk::apply_request_modifiers(&mut body, &settings, headers);

    let session_identity = crate::translator::formats::session::resolve_session_identity(
        crate::translator::formats::session::SessionOpts {
            headers: Some(&raw_headers),
            body: Some(&body),
            connection_id: None,
            workspace_id: None,
            scope: "smart",
        },
    );
    let session_id = if session_identity.ephemeral {
        None
    } else {
        Some(session_identity.session_id)
    };
    let req_ctx = ChatRequestMeta {
        endpoint: endpoint.to_string(),
        query: query.map(str::to_string),
        user_agent,
        api_key,
        raw_headers,
        session_id,
    };

    let required_caps = detect_required_capabilities(&body);
    let is_ollama_chat = endpoint.ends_with("/api/chat");

    let resp = if let Ok(Some(combo_models)) = get_combo_models(&state.db, &original_model).await {
        run_combo(
            state,
            &body,
            &original_model,
            &combo_models,
            &req_ctx,
            &mut key_ctx,
            0,
        )
        .await
    } else if !required_caps.is_empty() {
        // Capacity adapter for single-model requests when required hard modality is unsupported
        let single_list = vec![original_model.clone()];
        let aug = crate::routing::capacity_adapter::augment_models_with_capacity_adapter_detailed(
            &single_list,
            &required_caps,
            &settings,
        );
        let allowed_adapters = if let Some(ctx) = key_ctx.as_mut() {
            ctx.filter_adapter_models(&state.db, aug.adapter_models)
                .await
                .unwrap_or_default()
        } else {
            aug.adapter_models
        };
        if !allowed_adapters.is_empty() {
            let mut augmented = allowed_adapters.clone();
            augmented.push(original_model.clone());
            let adapters = Arc::new(allowed_adapters);
            let req_ref = &req_ctx;
            let body_for_seats = body.clone();
            handle_combo_chat_with_options(
                &state.combo_rotation,
                ComboOptions {
                    combo_name: &original_model,
                    models: &augmented,
                    strategy: if aug.use_round_robin {
                        "round-robin"
                    } else {
                        "fallback"
                    },
                    sticky_limit: 1,
                    auto_switch: false,
                    request_body: Some(&body),
                    preordered_models: if aug.use_round_robin {
                        None
                    } else {
                        Some(augmented.clone())
                    },
                    smart_session_id: None,
                    active_sticky_model: None,
                    empty_peek_deadline: state.config.empty_peek_deadline,
                },
                move |seat_model| {
                    let b = maybe_strip_for_adapter(body_for_seats.clone(), &seat_model, &adapters);
                    handle_single_model_chat(state, b, seat_model, req_ref, 1)
                },
            )
            .await
        } else {
            handle_single_model_chat(state, body, original_model.clone(), &req_ctx, 0).await
        }
    } else {
        handle_single_model_chat(state, body, original_model.clone(), &req_ctx, 0).await
    };

    if is_ollama_chat {
        crate::stream::transform_response_to_ollama(resp, &original_model).await
    } else {
        resp
    }
}

struct ChatRequestMeta {
    endpoint: String,
    query: Option<String>,
    user_agent: String,
    api_key: Option<String>,
    raw_headers: RawHeaders,
    session_id: Option<String>,
}

fn run_combo<'a>(
    state: &'a AppState,
    body: &'a Value,
    combo_name: &'a str,
    combo_models: &'a [String],
    meta: &'a ChatRequestMeta,
    key_ctx: &'a mut Option<crate::routing::key_access::KeyAccessContext>,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
    Box::pin(async move {
        if depth >= MAX_COMBO_DEPTH {
            return error_response(400, "Combo nesting depth exceeded", &[]);
        }
        let settings = state.db.get_settings().await.unwrap_or_default();
        let combo_cfg = settings
            .get("comboStrategies")
            .and_then(|v| v.get(combo_name))
            .and_then(Value::as_object);

        let combo_strategy = combo_cfg
            .and_then(|o| o.get("fallbackStrategy"))
            .and_then(Value::as_str)
            .or_else(|| settings.get("comboStrategy").and_then(Value::as_str))
            .unwrap_or("fallback")
            .to_string();
        let sticky_limit = normalize_sticky_limit(
            combo_cfg
                .and_then(|o| o.get("stickyRoundRobinLimit"))
                .or_else(|| settings.get("comboStickyRoundRobinLimit")),
        );
        let auto_switch = combo_cfg
            .and_then(|o| o.get("autoSwitch"))
            .and_then(Value::as_bool)
            .unwrap_or(true);

        // Fusion strategy: parallel panel fan-out + judge synthesis
        if combo_strategy == "fusion" {
            let judge_model = combo_cfg
                .and_then(|o| o.get("judgeModel"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let mut tuning = FusionTuning::default();
            let ft = combo_cfg
                .and_then(|o| o.get("fusionTuning"))
                .and_then(Value::as_object);
            if let Some(mp) = ft
                .and_then(|f| f.get("minPanel"))
                .or_else(|| combo_cfg.and_then(|o| o.get("minPanel")))
                .and_then(Value::as_u64)
            {
                tuning.min_panel = (mp as usize).max(2);
            }
            if let Some(gr) = ft
                .and_then(|f| f.get("stragglerGraceMs"))
                .or_else(|| combo_cfg.and_then(|o| o.get("stragglerGraceMs")))
                .and_then(Value::as_u64)
            {
                tuning.straggler_grace_ms = gr;
            }
            if let Some(to) = ft
                .and_then(|f| f.get("panelHardTimeoutMs"))
                .or_else(|| combo_cfg.and_then(|o| o.get("panelHardTimeoutMs")))
                .and_then(Value::as_u64)
            {
                tuning.panel_hard_timeout_ms = to;
            }
            return handle_fusion_chat(
                combo_name,
                body,
                combo_models,
                judge_model.as_deref(),
                tuning,
                |call_body, seat_model| {
                    handle_single_model_chat(state, call_body, seat_model, meta, depth + 1)
                },
            )
            .await;
        }

        // Capacity adapter augmentation if combo lacks a required hard modality
        let required_caps = detect_required_capabilities(body);
        let aug = crate::routing::capacity_adapter::augment_models_with_capacity_adapter_detailed(
            combo_models,
            &required_caps,
            &settings,
        );
        let adapter_models = if let Some(ctx) = key_ctx.as_mut() {
            ctx.filter_adapter_models(&state.db, aug.adapter_models)
                .await
                .unwrap_or_default()
        } else {
            aug.adapter_models
        };
        let mut effective_models = adapter_models.clone();
        effective_models.extend(combo_models.iter().cloned());

        // Smart strategy: resolve router model choice with session stickiness
        let mut preordered_models: Option<Vec<String>> = None;
        let mut active_sticky_model: Option<String> = None;

        if combo_strategy == "smart" {
            let policy = combo_cfg
                .and_then(|o| o.get("smartPolicy"))
                .and_then(Value::as_str)
                .unwrap_or("smart")
                .to_ascii_lowercase();
            let session_sticky = combo_cfg
                .and_then(|o| o.get("sessionSticky"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let is_per_turn = policy == "per-turn" || !session_sticky;
            let is_strict = policy == "strict";
            let threshold = combo_cfg
                .and_then(|o| o.get("confidenceThreshold"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(match policy.as_str() {
                    "smart-switch-70" => 0.7,
                    "smart-switch-90" => 0.9,
                    _ => 0.8,
                });
            let router_model = combo_cfg
                .and_then(|o| o.get("routerModel"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(DEFAULT_SYSTEMONE_ROUTER_MODEL)
                .to_string();

            if !is_per_turn {
                if let Some(sid) = meta.session_id.as_deref() {
                    active_sticky_model =
                        state
                            .combo_rotation
                            .get_sticky_model(combo_name, sid, &effective_models);
                }
            }

            if let Some(ref sticky) = active_sticky_model {
                if is_strict {
                    let mut list = vec![sticky.clone()];
                    list.extend(effective_models.iter().filter(|m| *m != sticky).cloned());
                    preordered_models = Some(list);
                } else if let Some(choice) =
                    resolve_smart_choice(state, body, &effective_models, &router_model, meta, depth)
                        .await
                {
                    if choice.choice != *sticky
                        && effective_models.contains(&choice.choice)
                        && choice.confidence.is_some_and(|c| c >= threshold)
                    {
                        if let Some(sid) = meta.session_id.as_deref() {
                            state
                                .combo_rotation
                                .set_sticky_model(combo_name, sid, &choice.choice);
                        }
                        active_sticky_model = Some(choice.choice.clone());
                        preordered_models =
                            Some(order_models_by_choice(&effective_models, &choice));
                    } else {
                        let mut list = vec![sticky.clone()];
                        list.extend(effective_models.iter().filter(|m| *m != sticky).cloned());
                        preordered_models = Some(list);
                    }
                } else {
                    let mut list = vec![sticky.clone()];
                    list.extend(effective_models.iter().filter(|m| *m != sticky).cloned());
                    preordered_models = Some(list);
                }
            } else if let Some(choice) =
                resolve_smart_choice(state, body, &effective_models, &router_model, meta, depth)
                    .await
            {
                let passes_threshold = choice.confidence.is_none_or(|c| c >= threshold);
                if passes_threshold && effective_models.contains(&choice.choice) {
                    if !is_per_turn {
                        if let Some(sid) = meta.session_id.as_deref() {
                            state
                                .combo_rotation
                                .set_sticky_model(combo_name, sid, &choice.choice);
                        }
                        active_sticky_model = Some(choice.choice.clone());
                    }
                    preordered_models = Some(order_models_by_choice(&effective_models, &choice));
                }
            }
        }

        let adapters = Arc::new(adapter_models);
        handle_combo_chat_with_options(
            &state.combo_rotation,
            ComboOptions {
                combo_name,
                models: &effective_models,
                strategy: &combo_strategy,
                sticky_limit,
                auto_switch,
                request_body: Some(body),
                preordered_models,
                smart_session_id: meta.session_id.as_deref(),
                active_sticky_model: active_sticky_model.as_deref(),
                empty_peek_deadline: state.config.empty_peek_deadline,
            },
            move |seat_model| {
                let b = maybe_strip_for_adapter(body.clone(), &seat_model, &adapters);
                handle_single_model_chat(state, b, seat_model, meta, depth + 1)
            },
        )
        .await
    })
}

async fn resolve_smart_choice(
    state: &AppState,
    body: &Value,
    candidates: &[String],
    router_model: &str,
    meta: &ChatRequestMeta,
    depth: usize,
) -> Option<crate::routing::combo::SmartRouteChoice> {
    let prompt_state = extract_prompt_state(body, MAX_STATE_CHARS);
    if prompt_state.is_empty() || candidates.len() <= 1 {
        return None;
    }

    // Native System One routing when `router_model` is a System One decision model (`opencode/clef`, etc.)
    if let Ok(info) = get_model_info(&state.db, router_model).await {
        if let Some(prov) = info.provider {
            if crate::handlers::systemone::is_systemone_model(&prov, &info.model) {
                if let Ok(CredentialLookup::Found(creds)) = state
                    .credentials
                    .get_provider_credentials(&state.db, &prov, &HashSet::new(), Some(&info.model))
                    .await
                {
                    let so_body = json!({
                        "model": info.model,
                        "state": prompt_state,
                        "questions": {
                            "model": {
                                "type": "select",
                                "options": candidates,
                                "description": "Select the best model for this user request"
                            }
                        }
                    });
                    if let Ok(Ok((ans, _))) = tokio::time::timeout(
                        std::time::Duration::from_secs(8),
                        crate::handlers::systemone::execute_systemone_call(
                            state,
                            &prov,
                            &info.model,
                            &so_body,
                            &creds,
                        ),
                    )
                    .await
                    {
                        if let Some(choice_str) = ans
                            .pointer("/answers/model")
                            .and_then(|v| {
                                v.as_str()
                                    .or_else(|| v.get("value").and_then(Value::as_str))
                                    .or_else(|| v.get("answer").and_then(Value::as_str))
                            })
                            .filter(|s| candidates.iter().any(|c| c == s))
                        {
                            let conf = ans
                                .pointer("/answers/model/confidence")
                                .and_then(Value::as_f64);
                            return Some(crate::routing::combo::SmartRouteChoice {
                                choice: choice_str.to_string(),
                                confidence: conf,
                                probabilities: Default::default(),
                            });
                        }
                    }
                }
            }
        }
    }

    let list_str = candidates.join(", ");
    let router_body = json!({
        "model": router_model,
        "stream": false,
        "max_tokens": 120,
        "temperature": 0,
        "messages": [
            {
                "role": "system",
                "content": format!(
                    "You are a fast model router. Choose the single best model from [{list_str}] for the user prompt. Reply ONLY with JSON: {{\"choice\":\"<exact model from list>\",\"confidence\":0.9}}."
                )
            },
            {
                "role": "user",
                "content": prompt_state
            }
        ]
    });
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        handle_single_model_chat(
            state,
            router_body,
            router_model.to_string(),
            meta,
            depth + 1,
        ),
    )
    .await
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.into_body().collect().await.ok()?.to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    parse_smart_route_answer(&parsed, candidates)
}

fn handle_single_model_chat<'a>(
    state: &'a AppState,
    body: Value,
    model_str: String,
    meta: &'a ChatRequestMeta,
    depth: usize,
) -> Pin<Box<dyn Future<Output = Response> + Send + 'a>> {
    Box::pin(async move {
        let model_info = match get_model_info(&state.db, &model_str).await {
            Ok(i) => i,
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let Some(provider) = model_info.provider else {
            if let Ok(Some(nested_models)) = get_combo_models(&state.db, &model_str).await {
                let mut hmap = HeaderMap::new();
                for (k, v) in &meta.raw_headers {
                    if let (Ok(hn), Ok(hv)) = (
                        axum::http::header::HeaderName::from_bytes(k.as_bytes()),
                        axum::http::header::HeaderValue::from_str(v),
                    ) {
                        hmap.insert(hn, hv);
                    }
                }
                let mut nested_key =
                    get_key_access_context(&state.db, &hmap, meta.query.as_deref())
                        .await
                        .ok()
                        .flatten();
                return run_combo(
                    state,
                    &body,
                    &model_str,
                    &nested_models,
                    meta,
                    &mut nested_key,
                    depth,
                )
                .await;
            }
            return error_response(400, "Invalid model format", &[]);
        };
        let model = model_info.model;

        let mut excluded: HashSet<String> = HashSet::new();
        let mut last_error: Option<String> = None;
        let mut last_status: Option<u16> = None;
        let mut last_headers: Vec<(String, String)> = Vec::new();

        loop {
            let lookup = match state
                .credentials
                .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
                .await
            {
                Ok(l) => l,
                Err(e) => return error_response(500, &e.to_string(), &[]),
            };

            let mut creds = match lookup {
                CredentialLookup::Found(c) => *c,
                CredentialLookup::AllRateLimited {
                    retry_after_ms,
                    retry_after_human,
                    last_error: db_err,
                    ..
                } => {
                    let msg = last_error
                        .or(db_err)
                        .unwrap_or_else(|| "Unavailable".to_string());
                    return unavailable_response(
                        503,
                        &format!("[{provider}/{model}] {msg}"),
                        retry_after_ms,
                        &retry_after_human,
                        &last_headers,
                    );
                }
                CredentialLookup::None => {
                    if excluded.is_empty() {
                        return error_response(
                            404,
                            &format!("No active credentials for provider: {provider}"),
                            &[],
                        );
                    }
                    return error_response(
                        last_status.unwrap_or(503),
                        last_error.as_deref().unwrap_or("All accounts unavailable"),
                        &last_headers,
                    );
                }
            };

            // Proactive OAuth / Copilot refresh & cold-miss Google Cloud Code projectId discovery (`chat.js` L327-337)
            crate::executor::check_and_refresh_token(&state.db, &state.http, &provider, &mut creds)
                .await;
            crate::executor::ensure_google_project_id(
                &state.db,
                &state.http,
                &provider,
                &mut creds,
            )
            .await;

            let conn_id = creds.connection_id.clone().unwrap_or_default();
            let settings = state.db.get_settings().await.unwrap_or_default();
            let provider_thinking = settings
                .get("providerThinking")
                .and_then(|v| v.get(&provider))
                .cloned();
            let provider_overrides = settings
                .get("providerOverrides")
                .and_then(|v| v.get(&provider))
                .and_then(Value::as_object)
                .cloned();
            let enable_observability =
                settings.get("enableObservability") == Some(&Value::Bool(true));

            let mut call_body = body.clone();
            if let Some(obj) = call_body.as_object_mut() {
                obj.insert("model".into(), json!(format!("{provider}/{model}")));
            }
            let source_override = detect_format_by_endpoint(&meta.endpoint, &call_body);

            let res = handle_chat_core(
                state,
                ChatCoreArgs {
                    body: call_body,
                    provider: provider.clone(),
                    model: model.clone(),
                    credentials: creds,
                    raw_headers: meta.raw_headers.clone(),
                    endpoint: meta.endpoint.clone(),
                    user_agent: meta.user_agent.clone(),
                    api_key: meta.api_key.clone(),
                    cc_filter_naming: settings.cc_filter_naming(),
                    source_format_override: source_override,
                    provider_thinking,
                    provider_overrides,
                    enable_observability,
                },
            )
            .await;

            match res {
                ChatCoreResult::Success(resp) => return resp,
                ChatCoreResult::Error {
                    status,
                    error,
                    resets_at_ms,
                    headers: err_headers,
                    response,
                } => {
                    let claude_err = if provider == "claude" {
                        classify_claude_error(status, &error, Some(&err_headers))
                    } else {
                        None
                    };
                    if claude_err.as_ref().is_some_and(|c| c.request_scoped) {
                        return response;
                    }
                    let effective_reset =
                        resets_at_ms.or_else(|| claude_err.and_then(|c| c.resets_at_ms));
                    let should_fallback = if !conn_id.is_empty() && conn_id != "noauth" {
                        mark_account_unavailable(
                            &state.db,
                            &conn_id,
                            status,
                            &error,
                            Some(&provider),
                            Some(&model),
                            effective_reset,
                        )
                        .await
                        .map(|(fb, _)| fb)
                        .unwrap_or(false)
                    } else {
                        false
                    };
                    if should_fallback {
                        tracing::warn!(
                            provider = %provider,
                            connection_id = %conn_id,
                            status,
                            "account unavailable; falling back to next account"
                        );
                        excluded.insert(conn_id);
                        last_error = Some(error);
                        last_status = Some(status);
                        last_headers = upstream_response_headers(&err_headers);
                        continue;
                    }
                    return response;
                }
            }
        }
    })
}

fn is_valid_claude_compact_model(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 512 || trimmed.contains(',') {
        return false;
    }
    if !trimmed.bytes().all(|b| (0x20..=0x7E).contains(&b)) {
        return false;
    }
    let (clean, _) = strip_model_context_marker(trimmed);
    !clean.trim().is_empty()
}

fn is_claude_messages_endpoint(endpoint: &str) -> bool {
    let trimmed = endpoint.trim_end_matches('/');
    matches!(
        trimmed,
        "/v1/messages" | "/api/v1/messages" | "/v1/v1/messages" | "/api/v1/v1/messages"
    )
}

fn is_claude_code_client(headers: &HeaderMap, body: &Value) -> bool {
    let ua = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ua.contains("claude-cli") || ua.contains("claude-code") {
        return true;
    }
    if headers.contains_key("x-claude-code-session-id") || headers.contains_key("anthropic-version")
    {
        return true;
    }
    body.get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(Value::as_str)
        .is_some_and(|u| u.contains("_session_"))
}

/// Resolve Claude Code compaction override model (`getClaudeCompactModel` in `chat.js` L35-44).
fn resolve_claude_compact_model(
    headers: &HeaderMap,
    endpoint: &str,
    body: &Value,
    compact_header: Option<&str>,
    settings: &crate::db::Settings,
) -> Option<String> {
    let trigger = headers
        .get("x-claude-code-compaction")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())?;
    if let Some(req_class) = headers
        .get("x-claude-code-request-class")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !req_class.eq_ignore_ascii_case("compaction") {
            return None;
        }
    }
    let is_cc_trigger = matches!(trigger.as_str(), "auto" | "manual" | "reactive");
    let is_compat_trigger = matches!(trigger.as_str(), "true" | "1");
    if !is_cc_trigger && !is_compat_trigger {
        return None;
    }
    if is_cc_trigger
        && (!is_claude_messages_endpoint(endpoint) || !is_claude_code_client(headers, body))
    {
        return None;
    }
    if let Some(hdr) = compact_header.map(str::trim).filter(|s| !s.is_empty()) {
        if is_valid_claude_compact_model(hdr) {
            return Some(hdr.to_string());
        }
        return None;
    }
    settings
        .str_key("compactModel")
        .map(str::trim)
        .filter(|s| is_valid_claude_compact_model(s))
        .map(str::to_string)
}

/// Resolve active global custom prompt from `customPromptConfig` presets or legacy `customPrompt`.
fn resolve_active_custom_prompt(settings: &crate::db::Settings) -> Option<String> {
    if let Some(cfg) = settings
        .get("customPromptConfig")
        .and_then(Value::as_object)
    {
        let active_id = cfg
            .get("active")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let (Some(id), Some(presets)) = (active_id, cfg.get("presets").and_then(Value::as_array))
        {
            if let Some(preset) = presets
                .iter()
                .find(|p| p.get("id").and_then(Value::as_str) == Some(id))
            {
                if let Some(sys) = preset
                    .get("system")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    return Some(sys.to_string());
                }
            }
        }
    }
    if settings.get("customPromptEnabled") == Some(&Value::Bool(true)) {
        return settings
            .str_key("customPrompt")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
    }
    None
}

fn header_map_to_raw(headers: &HeaderMap) -> RawHeaders {
    let mut out = RawHeaders::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            out.insert(k.as_str().to_ascii_lowercase(), s.to_string());
        }
    }
    out
}

/// Prepend `settings.customPrompt` into OpenAI `messages`, Claude `system`,
/// Responses `instructions`, or Gemini `systemInstruction` payloads.
fn apply_global_custom_prompt(body: &mut Value, prompt: &str) {
    let Some(obj) = body.as_object_mut() else {
        return;
    };
    if obj.contains_key("contents") {
        // Gemini native format
        let entry = obj
            .entry("systemInstruction".to_string())
            .or_insert_with(|| json!({ "parts": [] }));
        if let Some(parts) = entry.get_mut("parts").and_then(Value::as_array_mut) {
            parts.insert(0, json!({ "text": prompt }));
        }
        return;
    }
    if obj.contains_key("input") && !obj.contains_key("messages") {
        // Responses API format
        let existing = obj
            .get("instructions")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let next = if existing.is_empty() {
            prompt.to_string()
        } else {
            format!("{prompt}\n\n{existing}")
        };
        obj.insert("instructions".into(), json!(next));
        return;
    }
    if obj.contains_key("system")
        || obj.contains_key("max_tokens") && !obj.contains_key("stream_options")
    {
        if let Some(sys) = obj.get_mut("system") {
            match sys {
                Value::String(s) => {
                    *s = if s.trim().is_empty() {
                        prompt.to_string()
                    } else {
                        format!("{prompt}\n\n{s}")
                    };
                    return;
                }
                Value::Array(arr) => {
                    arr.insert(0, json!({ "type": "text", "text": prompt }));
                    return;
                }
                _ => {}
            }
        }
    }
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        msgs.insert(0, json!({ "role": "system", "content": prompt }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_compact_model_validation_and_triggers() {
        let settings = crate::db::Settings::default();
        let mut h = HeaderMap::new();
        h.insert("x-claude-code-compaction", "auto".parse().unwrap());
        h.insert("user-agent", "claude-cli/2.1.0".parse().unwrap());
        let body = json!({ "model": "claude-opus-4-6" });

        assert_eq!(
            resolve_claude_compact_model(
                &h,
                "/v1/messages",
                &body,
                Some("cx/gpt-5[1m]"),
                &settings
            ),
            Some("cx/gpt-5[1m]".to_string())
        );
        // Reject comma / non-ASCII / wrong request class / wrong endpoint on CC trigger
        assert_eq!(
            resolve_claude_compact_model(&h, "/v1/messages", &body, Some("a,b"), &settings),
            None
        );
        assert_eq!(
            resolve_claude_compact_model(
                &h,
                "/v1/chat/completions",
                &body,
                Some("cx/gpt-5"),
                &settings
            ),
            None
        );
        h.insert("x-claude-code-request-class", "other".parse().unwrap());
        assert_eq!(
            resolve_claude_compact_model(&h, "/v1/messages", &body, Some("cx/gpt-5"), &settings),
            None
        );
    }
}

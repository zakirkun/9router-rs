//! Public, strictly redacted gateway & model status board endpoint: `GET /api/public/status`.
//!
//! Designed for the unauthenticated Public Model Status board (`/status`) and
//! the embedded live status section on `/landing`.
//! MUST NEVER return secrets, API keys, OAuth tokens, connection IDs, account names,
//! emails, proxy URLs, or raw upstream error strings. The `usage` block exposes only
//! all-time counters and the display names of the busiest API key / organization.

use crate::db::connections::MODEL_LOCK_PREFIX;
use crate::db::{Connection, ConnectionFilter};
use crate::error::json_response;
use crate::handlers::models::build_models_list;
use crate::registry;
use crate::server::icons;
use crate::state::AppState;
use crate::util::parse_iso_ms;
use axum::extract::State;
use axum::response::Response;
use indexmap::IndexMap;
use serde_json::{json, Value};

const LLM_KIND: &str = "llm";

fn provider_display_name(provider_id: &str) -> String {
    if provider_id == "combo" {
        return "Model Combos".to_string();
    }
    if let Some(entry) = registry::entry(provider_id) {
        if let Some(name) = entry
            .display
            .as_ref()
            .and_then(|d| d.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
    }
    provider_id
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Operational,
    Cooldown,
    Degraded,
}

fn evaluate_connection_for_model(
    conn: &Connection,
    short_model: Option<&str>,
    now_ms: i64,
) -> (SlotState, Option<(i64, String)>) {
    // 1. Specific per-model cooldown lock
    if let Some(model_name) = short_model {
        let lock_key = format!("{MODEL_LOCK_PREFIX}{model_name}");
        if let Some(until_str) = conn.get(&lock_key).and_then(Value::as_str) {
            if let Some(until_ms) = parse_iso_ms(until_str) {
                if until_ms > now_ms {
                    return (SlotState::Cooldown, Some((until_ms, until_str.to_string())));
                }
            }
        }
    }

    // 2. Connection-level rate limit
    if let Some(rate_until) = conn.str_field("rateLimitedUntil") {
        if let Some(until_ms) = parse_iso_ms(rate_until) {
            if until_ms > now_ms {
                return (
                    SlotState::Cooldown,
                    Some((until_ms, rate_until.to_string())),
                );
            }
        }
    }

    // 3. Connection health state
    let test_status = conn.str_field("testStatus").unwrap_or("unknown");
    if test_status == "unavailable" || test_status == "error" {
        return (SlotState::Degraded, None);
    }

    (SlotState::Operational, None)
}

fn evaluate_provider_model_status(
    conns: Option<&Vec<Connection>>,
    short_model: Option<&str>,
    now_ms: i64,
    is_no_auth: bool,
) -> (&'static str, Option<String>, Option<i64>) {
    let Some(list) = conns else {
        return if is_no_auth {
            ("operational", None, None)
        } else {
            ("catalog", None, None)
        };
    };
    if list.is_empty() {
        return if is_no_auth {
            ("operational", None, None)
        } else {
            ("catalog", None, None)
        };
    }

    let mut any_operational = false;
    let mut earliest_cooldown: Option<(i64, String)> = None;

    for conn in list {
        let (slot_state, cd) = evaluate_connection_for_model(conn, short_model, now_ms);
        match slot_state {
            SlotState::Operational => {
                any_operational = true;
            }
            SlotState::Cooldown => {
                if let Some((ms, iso)) = cd {
                    match &earliest_cooldown {
                        Some((best_ms, _)) if ms >= *best_ms => {}
                        _ => earliest_cooldown = Some((ms, iso)),
                    }
                }
            }
            SlotState::Degraded => {}
        }
    }

    if any_operational {
        ("operational", None, None)
    } else if let Some((ms, iso)) = earliest_cooldown {
        ("cooldown", Some(iso), Some((ms - now_ms).max(0)))
    } else {
        ("degraded", None, None)
    }
}

/// `GET /api/public/status` — safe, redacted public status board payload.
pub async fn public_status(State(state): State<AppState>) -> Response {
    let now = chrono::Utc::now();
    let now_ms = now.timestamp_millis();
    let uptime_seconds = (now - state.started_at).num_seconds().max(0);

    let connections = state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: None,
            is_active: Some(true),
        })
        .await
        .unwrap_or_default();
    let combos = state.db.get_combos().await.unwrap_or_default();
    let settings = state.db.get_settings().await.ok();
    let require_login = settings.as_ref().map(|s| s.require_login()).unwrap_or(true);

    let configured = !connections.is_empty();

    // Group active connections by canonical provider ID
    let mut conns_by_provider: IndexMap<String, Vec<Connection>> = IndexMap::new();
    for conn in connections {
        conns_by_provider
            .entry(conn.provider.clone())
            .or_default()
            .push(conn);
    }

    // Build lookup for combos by name
    let mut combo_members_by_name: IndexMap<String, Vec<String>> = IndexMap::new();
    for combo in &combos {
        combo_members_by_name.insert(combo.name.clone(), combo.models.clone());
    }

    // Fetch routable/catalog LLM models from the canonical list builder
    let raw_models = build_models_list(&state, &[LLM_KIND]).await;

    let mut models_out: Vec<Value> = Vec::with_capacity(raw_models.len());
    let mut provider_model_counts: IndexMap<String, usize> = IndexMap::new();
    let mut model_status_lookup: IndexMap<String, &'static str> = IndexMap::new();

    // First pass: non-combo models so combos can aggregate real member health
    for item in &raw_models {
        let Some(full_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let owned_by = item
            .get("owned_by")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if owned_by == "combo" {
            continue;
        }
        let provider_id = registry::resolve_provider_alias(owned_by);
        let short_id = full_id
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or(full_id);
        let is_no_auth = registry::is_no_auth_provider(&provider_id);

        let (status, cooldown_until, remaining_ms) = if configured {
            evaluate_provider_model_status(
                conns_by_provider.get(&provider_id),
                Some(short_id),
                now_ms,
                is_no_auth,
            )
        } else {
            ("catalog", None, None)
        };

        model_status_lookup.insert(full_id.to_string(), status);
        *provider_model_counts
            .entry(provider_id.clone())
            .or_insert(0) += 1;

        let caps = item.get("capabilities").cloned().unwrap_or_else(|| {
            json!({
                "vision": false,
                "pdf": false,
                "audioInput": false,
                "videoInput": false,
                "tools": true,
                "reasoning": false
            })
        });
        let context_length = item
            .get("context_length")
            .and_then(Value::as_i64)
            .or_else(|| caps.get("contextWindow").and_then(Value::as_i64));
        let max_output = item
            .get("max_completion_tokens")
            .and_then(Value::as_i64)
            .or_else(|| caps.get("maxOutput").and_then(Value::as_i64));

        models_out.push(json!({
            "id": full_id,
            "shortId": short_id,
            "provider": provider_id,
            "providerName": provider_display_name(&provider_id),
            "providerIcon": icons::provider_icon_url(&provider_id),
            "icon": icons::model_icon_url(&provider_id, short_id),
            "ownedBy": owned_by,
            "isCombo": false,
            "comboMembers": [],
            "status": status,
            "cooldownUntil": cooldown_until,
            "remainingMs": remaining_ms,
            "contextLength": context_length,
            "maxOutput": max_output,
            "capabilities": {
                "vision": caps.get("vision").and_then(Value::as_bool).unwrap_or(false),
                "pdf": caps.get("pdf").and_then(Value::as_bool).unwrap_or(false),
                "audioInput": caps.get("audioInput").and_then(Value::as_bool).unwrap_or(false),
                "videoInput": caps.get("videoInput").and_then(Value::as_bool).unwrap_or(false),
                "tools": caps.get("tools").and_then(Value::as_bool).unwrap_or(true),
                "reasoning": caps.get("reasoning").and_then(Value::as_bool).unwrap_or(false),
            }
        }));
    }

    // Second pass: combos inserted at front for instant discoverability
    let mut combo_entries: Vec<Value> = Vec::new();
    for item in &raw_models {
        let Some(full_id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        let owned_by = item.get("owned_by").and_then(Value::as_str).unwrap_or("");
        if owned_by != "combo" {
            continue;
        }
        let members = combo_members_by_name
            .get(full_id)
            .cloned()
            .unwrap_or_default();

        let status = if !configured {
            "catalog"
        } else if members.is_empty() {
            "degraded"
        } else {
            let mut any_op = false;
            let mut any_cd = false;
            for member in &members {
                if let Some(&st) = model_status_lookup.get(member) {
                    if st == "operational" {
                        any_op = true;
                        break;
                    }
                    if st == "cooldown" {
                        any_cd = true;
                    }
                } else if let Some((prefix, short)) = member.split_once('/') {
                    let pid = registry::resolve_provider_alias(prefix);
                    let (st, _, _) = evaluate_provider_model_status(
                        conns_by_provider.get(&pid),
                        Some(short),
                        now_ms,
                        registry::is_no_auth_provider(&pid),
                    );
                    if st == "operational" {
                        any_op = true;
                        break;
                    }
                    if st == "cooldown" {
                        any_cd = true;
                    }
                }
            }
            if any_op {
                "operational"
            } else if any_cd {
                "cooldown"
            } else {
                "degraded"
            }
        };

        combo_entries.push(json!({
            "id": full_id,
            "shortId": full_id,
            "provider": "combo",
            "providerName": "Model Combo",
            "providerIcon": Value::Null,
            "icon": Value::Null,
            "ownedBy": "combo",
            "isCombo": true,
            "comboMembers": members,
            "status": status,
            "cooldownUntil": Value::Null,
            "remainingMs": Value::Null,
            "contextLength": Value::Null,
            "maxOutput": Value::Null,
            "capabilities": {
                "vision": false,
                "pdf": false,
                "audioInput": false,
                "videoInput": false,
                "tools": true,
                "reasoning": false,
            }
        }));
    }

    let total_combos = combo_entries.len();
    combo_entries.extend(models_out);
    let models_out = combo_entries;

    // Build provider status summaries (redacted: counts only, never account names or IDs)
    let mut providers_out: Vec<Value> = Vec::new();
    if configured {
        for (provider_id, conns) in &conns_by_provider {
            let mut healthy_slots = 0usize;
            let mut cooldown_slots = 0usize;
            let mut degraded_slots = 0usize;
            for conn in conns {
                match evaluate_connection_for_model(conn, None, now_ms).0 {
                    SlotState::Operational => healthy_slots += 1,
                    SlotState::Cooldown => cooldown_slots += 1,
                    SlotState::Degraded => degraded_slots += 1,
                }
            }
            let status = if healthy_slots > 0 {
                "operational"
            } else if cooldown_slots > 0 {
                "cooldown"
            } else {
                "degraded"
            };
            providers_out.push(json!({
                "id": provider_id,
                "alias": registry::provider_alias(provider_id),
                "name": provider_display_name(provider_id),
                "icon": icons::provider_icon_url(provider_id),
                "status": status,
                "healthySlots": healthy_slots,
                "cooldownSlots": cooldown_slots,
                "degradedSlots": degraded_slots,
                "modelCount": provider_model_counts.get(provider_id).copied().unwrap_or(0),
            }));
        }
        // Include any no-auth providers that contributed models to the routable catalog
        for (provider_id, model_count) in &provider_model_counts {
            if conns_by_provider.contains_key(provider_id) || *model_count == 0 {
                continue;
            }
            let is_no_auth = registry::is_no_auth_provider(provider_id);
            providers_out.push(json!({
                "id": provider_id,
                "alias": registry::provider_alias(provider_id),
                "name": provider_display_name(provider_id),
                "icon": icons::provider_icon_url(provider_id),
                "status": if is_no_auth { "operational" } else { "catalog" },
                "healthySlots": if is_no_auth { 1 } else { 0 },
                "cooldownSlots": 0,
                "degradedSlots": 0,
                "modelCount": model_count,
            }));
        }
    } else {
        for (provider_id, model_count) in &provider_model_counts {
            providers_out.push(json!({
                "id": provider_id,
                "alias": registry::provider_alias(provider_id),
                "name": provider_display_name(provider_id),
                "icon": icons::provider_icon_url(provider_id),
                "status": "catalog",
                "healthySlots": 0,
                "cooldownSlots": 0,
                "degradedSlots": 0,
                "modelCount": model_count,
            }));
        }
    }

    // Aggregate model status totals
    let mut operational_models = 0usize;
    let mut cooldown_models = 0usize;
    let mut degraded_models = 0usize;
    let mut catalog_models = 0usize;
    for m in &models_out {
        match m.get("status").and_then(Value::as_str).unwrap_or("catalog") {
            "operational" => operational_models += 1,
            "cooldown" => cooldown_models += 1,
            "degraded" => degraded_models += 1,
            _ => catalog_models += 1,
        }
    }

    let gateway_status = if !configured {
        "unconfigured"
    } else if degraded_models > 0 && operational_models == 0 {
        "degraded"
    } else if cooldown_models > 0 || degraded_models > 0 {
        "partial"
    } else {
        "operational"
    };

    let usage = state
        .db
        .get_public_usage_summary()
        .await
        .unwrap_or_else(|_| {
            json!({
                "totalRequests": 0,
                "totalPromptTokens": 0,
                "totalCompletionTokens": 0,
                "totalTokens": 0,
                "totalCost": 0.0,
                "topApiKey": Value::Null,
                "topOrganization": Value::Null,
            })
        });

    json_response(
        200,
        &json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "engine": "rust",
            "startedAt": state.started_at.to_rfc3339(),
            "uptimeSeconds": uptime_seconds,
            "gatewayStatus": gateway_status,
            "configured": configured,
            "requireLogin": require_login,
            "summary": {
                "totalModels": models_out.len(),
                "operationalModels": operational_models,
                "cooldownModels": cooldown_models,
                "degradedModels": degraded_models,
                "catalogModels": catalog_models,
                "activeProviders": if configured { conns_by_provider.len() } else { 0 },
                "catalogProviders": providers_out.len(),
                "totalCombos": total_combos,
            },
            "providers": providers_out,
            "models": models_out,
            "usage": usage,
            "endpoints": [
                { "protocol": "OpenAI Chat", "method": "POST", "path": "/v1/chat/completions" },
                { "protocol": "Anthropic Messages", "method": "POST", "path": "/v1/messages" },
                { "protocol": "OpenAI Responses", "method": "POST", "path": "/v1/responses" },
                { "protocol": "Gemini Native", "method": "POST", "path": "/v1beta/models/{model}:generateContent" },
                { "protocol": "Embeddings", "method": "POST", "path": "/v1/embeddings" },
                { "protocol": "Models Catalog", "method": "GET", "path": "/v1/models" }
            ],
        }),
        &[("cache-control".to_string(), "no-store".to_string())],
    )
}

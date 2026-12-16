//! Model availability inspection, cooldown clearing, and live model testing
//! (reference: `src/app/api/models/availability/route.js`, `src/app/api/models/test/route.js`).

use crate::db::connections::MODEL_LOCK_PREFIX;
use crate::db::ConnectionFilter;
use crate::error::json_response;
use crate::handlers::chat::handle_chat_body;
use crate::registry;
use crate::state::AppState;
use crate::util::parse_iso_ms;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::time::Instant;

/// `GET /api/models/availability` — list currently cooled-down or unavailable models/connections.
pub async fn get_availability(State(state): State<AppState>) -> Response {
    let connections = match state
        .db
        .get_provider_connections(ConnectionFilter {
            provider: None,
            is_active: Some(true),
        })
        .await
    {
        Ok(list) => list,
        Err(_) => {
            return json_response(
                500,
                &json!({ "error": "Failed to fetch model availability" }),
                &[],
            )
        }
    };

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut models: Vec<Value> = Vec::new();

    for conn in &connections {
        let conn_name = conn.display_name();
        let last_error = conn.str_field("lastError").map(str::to_string);

        // Per-model cooldown locks (`modelLock_<model>`)
        for (lock_key, val) in conn.lock_keys() {
            let Some(until_str) = val.as_str() else {
                continue;
            };
            let Some(until_ms) = parse_iso_ms(until_str) else {
                continue;
            };
            if until_ms <= now_ms {
                continue;
            }
            let model = lock_key
                .strip_prefix(MODEL_LOCK_PREFIX)
                .unwrap_or(lock_key)
                .to_string();
            models.push(json!({
                "provider": conn.provider,
                "model": model,
                "status": "cooldown",
                "until": until_str,
                "remainingMs": until_ms - now_ms,
                "connectionId": conn.id,
                "connectionName": conn_name,
                "lastError": last_error,
            }));
        }

        // Connection-level cooldown / unavailable state
        let rate_until = conn.str_field("rateLimitedUntil");
        let rate_active = rate_until
            .and_then(parse_iso_ms)
            .is_some_and(|ms| ms > now_ms);
        let test_status = conn.str_field("testStatus").unwrap_or("unknown");
        if rate_active || test_status == "unavailable" || test_status == "error" {
            let remaining = rate_until
                .and_then(parse_iso_ms)
                .map(|ms| (ms - now_ms).max(0));
            models.push(json!({
                "provider": conn.provider,
                "model": "*",
                "status": if rate_active { "cooldown" } else { "unavailable" },
                "until": rate_until,
                "remainingMs": remaining,
                "connectionId": conn.id,
                "connectionName": conn_name,
                "lastError": last_error,
            }));
        }
    }

    let unavailable_count = models.len();
    json_response(
        200,
        &json!({
            "models": models,
            "unavailableCount": unavailable_count,
        }),
        &[],
    )
}

/// `POST /api/models/availability` — `{ action: "clearCooldown", provider?, model?, connectionId? }`.
pub async fn post_availability(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let action = body
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if action != "clearCooldown" {
        return json_response(
            400,
            &json!({ "error": "Unsupported action; expected 'clearCooldown'" }),
            &[],
        );
    }

    let provider_raw = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let provider = provider_raw.map(registry::resolve_provider_alias);
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let connection_id = body
        .get("connectionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let targets = if let Some(cid) = connection_id {
        match state.db.get_provider_connection_by_id(cid).await {
            Ok(Some(c)) => vec![c],
            Ok(None) => {
                return json_response(404, &json!({ "error": "Connection not found" }), &[])
            }
            Err(_) => {
                return json_response(500, &json!({ "error": "Failed to load connection" }), &[])
            }
        }
    } else {
        match state
            .db
            .get_provider_connections(ConnectionFilter {
                provider: provider.clone(),
                is_active: None,
            })
            .await
        {
            Ok(list) => list,
            Err(_) => {
                return json_response(500, &json!({ "error": "Failed to load connections" }), &[])
            }
        }
    };

    let mut cleared = 0usize;
    for conn in targets {
        let mut patch = Map::new();
        if let Some(m) = model.filter(|m| *m != "*") {
            let lock_key = format!("{MODEL_LOCK_PREFIX}{m}");
            if conn.get(&lock_key).is_some() {
                patch.insert(lock_key, Value::Null);
            }
        } else {
            // Clear all locks & health state on connection
            patch.insert("testStatus".into(), json!("active"));
            patch.insert("rateLimitedUntil".into(), Value::Null);
            patch.insert("backoffLevel".into(), json!(0));
            patch.insert("lastError".into(), Value::Null);
            patch.insert("lastErrorAt".into(), Value::Null);
            patch.insert("errorCode".into(), Value::Null);
            for (k, _) in conn.lock_keys() {
                patch.insert(k.clone(), Value::Null);
            }
        }
        if !patch.is_empty() {
            if !patch.contains_key("testStatus") {
                patch.insert("rateLimitedUntil".into(), Value::Null);
                patch.insert("backoffLevel".into(), json!(0));
            }
            if state
                .db
                .update_provider_connection(&conn.id, patch)
                .await
                .is_ok()
            {
                cleared += 1;
            }
        }
    }

    json_response(
        200,
        &json!({
            "success": true,
            "cleared": cleared,
            "provider": provider,
            "model": model,
        }),
        &[],
    )
}

/// `POST /api/models/test` — live ping of a single `provider/model` (or combo) via internal handler.
pub async fn test_model(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Model required" }), &[]);
    };
    let kind = body.get("kind").and_then(Value::as_str).unwrap_or("llm");

    let started = Instant::now();
    let ping_body = json!({
        "model": model,
        "stream": false,
        "max_tokens": 8,
        "messages": [{ "role": "user", "content": "ping" }]
    });
    let resp = handle_chat_body(
        &state,
        &HeaderMap::new(),
        "/v1/chat/completions",
        None,
        ping_body,
    )
    .await;
    let latency_ms = started.elapsed().as_millis() as u64;
    let status = resp.status().as_u16();
    let ok = resp.status().is_success();
    let err_msg = if ok {
        None
    } else {
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let parsed = serde_json::from_slice::<Value>(&bytes).ok();
        let msg = parsed
            .as_ref()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.get("message").or(Some(e)))
                    .and_then(Value::as_str)
            })
            .map(str::to_string)
            .unwrap_or(text);
        Some(msg)
    };

    json_response(
        200,
        &json!({
            "ok": ok,
            "model": model,
            "kind": kind,
            "status": status,
            "latencyMs": latency_ms,
            "error": err_msg,
        }),
        &[],
    )
}

//! Settings endpoints: `GET/PATCH /api/settings`, `GET /api/settings/require-login`
//! (reference: `src/app/api/settings/route.js`, `src/app/api/settings/require-login/route.js`).

use crate::auth::session::hash_password;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Map, Value};

const PROTECTED_SETTING_KEYS: &[&str] = &["password", "mitmSudoEncrypted"];
const NO_STORE: &[(&str, &str)] = &[("cache-control", "no-store")];

fn no_store_headers() -> Vec<(String, String)> {
    NO_STORE
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

fn sanitize_settings(mut map: Map<String, Value>, include_flags: bool) -> Value {
    let has_password = map
        .remove("password")
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false);
    let has_oidc_secret = map
        .remove("oidcClientSecret")
        .and_then(|v| v.as_str().map(|s| !s.is_empty()))
        .unwrap_or(false);
    let oidc_configured = has_oidc_secret
        && map
            .get("oidcIssuerUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        && map
            .get("oidcClientId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
    map.insert("oidcConfigured".into(), json!(oidc_configured));
    if include_flags {
        let enable_logs = std::env::var("ENABLE_REQUEST_LOGS")
            .map(|v| v == "true")
            .unwrap_or(false);
        let enable_translator = std::env::var("ENABLE_TRANSLATOR")
            .map(|v| v == "true")
            .unwrap_or(false);
        map.insert("enableRequestLogs".into(), json!(enable_logs));
        map.insert("enableTranslator".into(), json!(enable_translator));
        map.insert("hasPassword".into(), json!(has_password));
    }
    Value::Object(map)
}

/// `GET /api/settings`.
pub async fn get_settings(State(state): State<AppState>) -> Response {
    match state.db.get_settings().await {
        Ok(settings) => json_response(
            200,
            &sanitize_settings(settings.0, true),
            &no_store_headers(),
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

const MAX_PROMPT_CONFIG_BYTES: usize = 1024 * 1024;

fn validate_and_normalize_prompt_config(config: &Value) -> Result<Value, &'static str> {
    let Some(obj) = config.as_object() else {
        return Err("Invalid prompt presets");
    };
    let Some(presets) = obj.get("presets").and_then(Value::as_array) else {
        return Err("Invalid prompt presets");
    };
    let Some(active) = obj.get("active").and_then(Value::as_str) else {
        return Err("Invalid prompt presets");
    };
    let serialized_len = serde_json::to_string(config).map(|s| s.len()).unwrap_or(0);
    if serialized_len > MAX_PROMPT_CONFIG_BYTES {
        return Err("Prompt presets exceed 1 MB");
    }

    let mut names = std::collections::HashSet::new();
    let mut normalized_presets = Vec::with_capacity(presets.len());
    for preset in presets {
        let Some(po) = preset.as_object() else {
            return Err("Enter a preset name");
        };
        let Some(name) = po.get("name").and_then(Value::as_str) else {
            return Err("Enter a preset name");
        };
        if name.trim().is_empty() || name != name.trim() {
            return Err("Enter a preset name");
        }
        if !names.insert(name.to_ascii_lowercase()) {
            return Err("Preset names must be unique");
        }
        let Some(system) = po.get("system").and_then(Value::as_str) else {
            return Err("Invalid prompt preset");
        };
        let Some(pairs) = po.get("pairs").and_then(Value::as_array) else {
            return Err("Invalid prompt preset");
        };
        let mut norm_pairs = Vec::with_capacity(pairs.len());
        for pair in pairs {
            let user = pair
                .get("user")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let assistant = pair
                .get("assistant")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty());
            let (Some(u), Some(a)) = (user, assistant) else {
                return Err("Complete both messages in each pair");
            };
            norm_pairs.push(json!({ "user": u, "assistant": a }));
        }
        normalized_presets.push(json!({
            "name": name,
            "system": system,
            "pairs": norm_pairs,
        }));
    }

    let active_ok = if normalized_presets.is_empty() {
        active.is_empty()
    } else {
        normalized_presets
            .iter()
            .any(|p| p.get("name").and_then(Value::as_str) == Some(active))
    };
    if !active_ok {
        return Err("Invalid active preset");
    }

    Ok(json!({
        "active": active,
        "presets": normalized_presets,
    }))
}

/// `PATCH /api/settings`.
pub async fn patch_settings(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(Value::Object(mut body)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };

    if let Some(cfg) = body.get("customPromptConfig") {
        match validate_and_normalize_prompt_config(cfg) {
            Ok(norm) => {
                body.insert("customPromptConfig".into(), norm);
            }
            Err(err) => {
                return json_response(400, &json!({ "error": err }), &[]);
            }
        }
    }

    if let Some(v) = body.get("customPromptEnabled") {
        if !v.is_boolean() {
            return json_response(
                400,
                &json!({ "error": "Invalid custom prompt settings" }),
                &[],
            );
        }
    }
    if let Some(v) = body.get("customPrompt") {
        if !v.is_string() {
            return json_response(
                400,
                &json!({ "error": "Invalid custom prompt settings" }),
                &[],
            );
        }
    }

    // Never allow mass-assignment of protected secrets
    for key in PROTECTED_SETTING_KEYS {
        body.remove(*key);
    }

    // Password change flow (bcrypt cost 10)
    if let Some(new_pw) = body
        .get("newPassword")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
    {
        let current_settings = match state.db.get_settings().await {
            Ok(s) => s,
            Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        };
        let current_pw = body
            .get("currentPassword")
            .and_then(Value::as_str)
            .unwrap_or("");
        if let Some(existing_hash) = current_settings.password_hash() {
            if current_pw.is_empty() {
                return json_response(400, &json!({ "error": "Current password required" }), &[]);
            }
            let pw = current_pw.to_string();
            let h = existing_hash.to_string();
            let valid =
                tokio::task::spawn_blocking(move || bcrypt::verify(pw, &h).unwrap_or(false))
                    .await
                    .unwrap_or(false);
            if !valid {
                return json_response(401, &json!({ "error": "Invalid current password" }), &[]);
            }
        } else if !current_pw.is_empty() && current_pw != "123456" {
            return json_response(401, &json!({ "error": "Invalid current password" }), &[]);
        }

        let hashed = match hash_password(new_pw).await {
            Ok(h) => h,
            Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        };
        body.insert("password".into(), json!(hashed));
        body.remove("newPassword");
        body.remove("currentPassword");
    }

    if let Some(secret) = body.get("oidcClientSecret") {
        let empty = secret.as_str().map(|s| s.trim().is_empty()).unwrap_or(true);
        if empty {
            body.remove("oidcClientSecret");
        }
    }

    let reset_rotation = body.contains_key("comboStrategy")
        || body.contains_key("comboStickyRoundRobinLimit")
        || body.contains_key("comboStrategies");
    let update_proxy = body.contains_key("outboundProxyEnabled")
        || body.contains_key("outboundProxyUrl")
        || body.contains_key("outboundNoProxy");
    let update_auto_ping =
        body.contains_key("claudeAutoPing") || body.contains_key("codexAutoPing");

    match state.db.update_settings(body).await {
        Ok(updated) => {
            if reset_rotation {
                state.combo_rotation.reset(None);
            }
            if update_proxy {
                state.http.apply_settings_proxy(&updated);
            }
            if update_auto_ping {
                crate::lifecycle::reconfigure_quota_auto_ping(state.clone()).await;
            }
            json_response(
                200,
                &sanitize_settings(updated.0, false),
                &no_store_headers(),
            )
        }
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `GET /api/settings/require-login`.
pub async fn get_require_login(State(state): State<AppState>) -> Response {
    match state.db.get_settings().await {
        Ok(s) => json_response(
            200,
            &json!({
                "requireLogin": s.require_login(),
                "tunnelDashboardAccess": s.get("tunnelDashboardAccess") != Some(&Value::Bool(false)),
                "tunnelUrl": s.str_key("tunnelUrl").unwrap_or(""),
                "tailscaleUrl": s.str_key("tailscaleUrl").unwrap_or(""),
            }),
            &[],
        ),
        Err(_) => json_response(200, &json!({ "requireLogin": true }), &[]),
    }
}

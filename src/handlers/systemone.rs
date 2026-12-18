//! System One decision/extraction endpoint (`POST /v1/systemone`, `/api/v1/systemone`, `/systemone`)
//! (reference: `open-sse/handlers/systemoneCore.js`, `src/sse/handlers/systemone.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::db::usage::UsageEntry;
use crate::error::{error_response, format_provider_error, json_response, unavailable_response};
use crate::executor::providers::generate_opencode_session_id;
use crate::executor::{
    check_and_refresh_token, parse_upstream_error_for_provider,
    persist_refreshed_credentials_to_db, refresh_with_retry, DefaultExecutor, RefreshedCredentials,
};
use crate::registry;
use crate::routing::credentials::{
    clear_account_error, mark_account_unavailable, CredentialLookup,
};
use crate::routing::key_access::get_key_access_context;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::{OriginalUri, State};
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Map, Value};
use std::collections::HashSet;

/// Validate System One payload shape (`state` + `questions` or `fields`).
pub fn validate_systemone_payload(
    body: &Value,
    provider: &str,
    model: &str,
    custom_shape: Option<&str>,
) -> Option<&'static str> {
    if body.get("state").is_none() || body.get("state").is_some_and(Value::is_null) {
        return Some("Missing required field: state");
    }
    let meta = registry::models::find_model(&registry::provider_alias(provider), model);
    let shape = custom_shape
        .or_else(|| meta.and_then(|m| m.extra.get("payloadShape").and_then(Value::as_str)))
        .or(if meta.is_some() {
            Some("questions")
        } else {
            None
        });
    match shape {
        Some("fields") => {
            if !body.get("fields").is_some_and(Value::is_object) {
                return Some("Missing required field: fields");
            }
        }
        Some("questions") => {
            if !body.get("questions").is_some_and(Value::is_object) {
                return Some("Missing required field: questions");
            }
        }
        _ => {
            if !body.get("questions").is_some_and(Value::is_object)
                && !body.get("fields").is_some_and(Value::is_object)
            {
                return Some("Missing required field: questions");
            }
        }
    }
    None
}

/// Resolve System One upstream URL from registry `systemoneConfig` and optional host override.
pub fn build_systemone_url(override_url: Option<&str>, cfg: Option<&Value>) -> Option<String> {
    let base = override_url.map(str::trim).filter(|s| !s.is_empty());
    let cfg_url = cfg.and_then(|c| c.get("baseUrl")).and_then(Value::as_str);
    let cfg_path = cfg.and_then(|c| c.get("path")).and_then(Value::as_str);

    let Some(host_raw) = base else {
        return cfg_url.map(str::to_string);
    };
    let Some(path_raw) = cfg_path else {
        return Some(host_raw.to_string());
    };
    let host = host_raw.trim_end_matches('/');
    let path = path_raw.trim_end_matches('/');
    if host.ends_with(path) {
        return Some(host.to_string());
    }
    if let Some(slash) = path.rfind('/') {
        let prefix = &path[..slash];
        if !prefix.is_empty() && host.ends_with(prefix) {
            return Some(format!("{host}{}", &path[prefix.len()..]));
        }
    }
    Some(format!("{host}{path}"))
}

fn systemone_config(provider: &str) -> Option<Value> {
    let entry = registry::entry(provider)?;
    entry
        .extra
        .get("media")
        .and_then(|m| m.get("systemoneConfig"))
        .or_else(|| entry.extra.get("systemoneConfig"))
        .cloned()
}

/// Resolve custom System One model metadata (`upstreamModelId`, `payloadShape`) from SQLite `customModels`.
async fn lookup_custom_systemone_model(
    state: &AppState,
    provider: &str,
    model: &str,
) -> (Option<String>, Option<String>) {
    let Ok(custom_models) = state.db.get_custom_models().await else {
        return (None, None);
    };
    let alias = registry::provider_alias(provider);
    for entry in custom_models {
        if entry.get("type").and_then(Value::as_str) != Some("systemone") {
            continue;
        }
        let ep = entry
            .get("providerAlias")
            .or_else(|| entry.get("provider"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if ep != provider && ep != alias {
            continue;
        }
        let eid = entry.get("id").and_then(Value::as_str).unwrap_or("");
        if eid != model {
            continue;
        }
        let upstream_id = entry
            .get("upstreamModelId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let shape = entry
            .get("payloadShape")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        return (upstream_id, shape);
    }
    (None, None)
}

/// Resolve `(target_url, body_model)` for System One (`open-sse/handlers/systemoneCore.js:76-119`):
/// `target_url` embeds the RAW `model` (e.g. `@cf/cloudflare/clef`) into `{model}`,
/// whereas `requestBody.model` uses the short upstream selector (e.g. `clef`).
pub fn resolve_systemone_target(
    provider: &str,
    model: &str,
    body: &Value,
    creds: &Credentials,
    cfg: Option<&Value>,
    custom_upstream: Option<String>,
) -> Result<(String, String), (u16, String, Option<i64>)> {
    let mut target_url = build_systemone_url(creds.psd_str("baseUrl"), cfg).ok_or_else(|| {
        (
            400,
            format!("Provider '{provider}' does not support System One."),
            None,
        )
    })?;

    if target_url.contains("{accountId}") {
        let Some(acct) = creds.psd_str("accountId").filter(|s| !s.is_empty()) else {
            return Err((
                400,
                format!("Provider '{provider}' requires accountId in providerSpecificData."),
                None,
            ));
        };
        target_url = target_url.replace("{accountId}", acct);
    }
    if target_url.contains("{model}") {
        target_url = target_url.replace("{model}", model);
    }

    let alias = registry::provider_alias(provider);
    let resolved_upstream = custom_upstream
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let u = registry::models::get_model_upstream_id(&alias, model, Some(body));
            if u.is_empty() {
                model.to_string()
            } else {
                u
            }
        });

    Ok((target_url, resolved_upstream))
}

async fn send_systemone_http(
    state: &AppState,
    target_url: &str,
    provider: &str,
    cfg: Option<&Value>,
    req_body: &Value,
    creds: &Credentials,
) -> Result<reqwest::Response, (u16, String, Option<i64>)> {
    let client = state
        .http
        .client_for(target_url, Some(creds))
        .map_err(|e| (502, e, None))?;
    let mut req = client
        .post(target_url)
        .header("Content-Type", "application/json");
    if let Some(tok) = creds.token() {
        req = req.header("Authorization", format!("Bearer {tok}"));
    }
    if let Some(hdrs) = cfg
        .and_then(|c| c.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in hdrs {
            if let Some(s) = v.as_str() {
                req = req.header(k.as_str(), s);
            }
        }
    }
    if provider == "opencode" || provider == "opencode-zen" {
        req = req.header("x-opencode-session", generate_opencode_session_id());
    }

    tokio::time::timeout(
        state.config.fetch_connect_timeout,
        req.body(serde_json::to_vec(req_body).unwrap_or_default())
            .send(),
    )
    .await
    .map_err(|_| {
        (
            504,
            "System One upstream request timed out".to_string(),
            None,
        )
    })?
    .map_err(|e| {
        (
            502,
            format_provider_error(&e.to_string(), "502", None),
            None,
        )
    })
}

fn apply_refreshed_credentials(creds: &mut Credentials, r: &RefreshedCredentials) {
    if let Some(t) = &r.access_token {
        creds.access_token = Some(t.clone());
    }
    if let Some(t) = &r.refresh_token {
        creds.refresh_token = Some(t.clone());
    }
    if let Some(ct) = &r.copilot_token {
        creds.copilot_token = Some(ct.clone());
        creds
            .provider_specific_data
            .insert("copilotToken".into(), json!(ct.expose()));
    }
    if let Some(exp) = &r.copilot_token_expires_at {
        creds
            .provider_specific_data
            .insert("copilotTokenExpiresAt".into(), json!(exp));
    }
    if let Some(ak) = &r.api_key {
        creds.api_key = Some(ak.clone());
    }
    for (k, v) in &r.psd_updates {
        creds.provider_specific_data.insert(k.clone(), v.clone());
    }
    if let Some(secs) = r.expires_in {
        let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
        creds.expires_at = Some(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string());
    }
}

/// Execute a single System One upstream call for `(provider, model, creds)`.
pub async fn execute_systemone_call(
    state: &AppState,
    provider: &str,
    model: &str,
    body: &Value,
    creds: &Credentials,
) -> Result<(Value, Option<Map<String, Value>>), (u16, String, Option<i64>)> {
    let (custom_upstream, custom_shape) =
        lookup_custom_systemone_model(state, provider, model).await;
    let cfg = systemone_config(provider);
    let (target_url, resolved_upstream) =
        resolve_systemone_target(provider, model, body, creds, cfg.as_ref(), custom_upstream)?;

    if let Some(err) = validate_systemone_payload(body, provider, model, custom_shape.as_deref()) {
        return Err((400, err.to_string(), None));
    }

    let mut req_body = body.clone();
    if let Some(obj) = req_body.as_object_mut() {
        obj.insert("model".into(), json!(resolved_upstream));
    }

    let mut resp =
        send_systemone_http(state, &target_url, provider, cfg.as_ref(), &req_body, creds).await?;

    // Handle 401/403 OAuth refresh + retry once, persisting refreshed tokens to DB
    let executor = DefaultExecutor::new(provider);
    let init_status = resp.status().as_u16();
    if !executor.no_auth && (init_status == 401 || init_status == 403) {
        let mut refreshed_creds = creds.clone();
        if let Some(refreshed) =
            refresh_with_retry(&executor, &state.http, &mut refreshed_creds, 3).await
        {
            if refreshed.has_credential_update() {
                apply_refreshed_credentials(&mut refreshed_creds, &refreshed);
                if let Some(cid) = refreshed_creds
                    .connection_id
                    .as_deref()
                    .filter(|s| !s.is_empty() && *s != "noauth")
                {
                    let _ = persist_refreshed_credentials_to_db(&state.db, cid, &refreshed).await;
                }
                if let Ok(retry_resp) = send_systemone_http(
                    state,
                    &target_url,
                    provider,
                    cfg.as_ref(),
                    &req_body,
                    &refreshed_creds,
                )
                .await
                {
                    resp = retry_resp;
                }
            }
        }
    }

    if !resp.status().is_success() {
        let parsed = parse_upstream_error_for_provider(Some(provider), resp).await;
        return Err((parsed.status_code, parsed.message, parsed.resets_at_ms));
    }

    let mut parsed: Value = resp
        .json()
        .await
        .map_err(|_| (502, format!("Invalid JSON response from {provider}"), None))?;

    // Unwrap Cloudflare `{ result: { answers, ... } }` envelope
    if parsed.get("answers").is_none() {
        if let Some(res) = parsed.get("result").filter(|r| r.get("answers").is_some()) {
            parsed = res.clone();
        }
    }

    let usage = parsed.get("usage").and_then(Value::as_object).map(|u| {
        let prompt_tokens = u
            .get("input_tokens")
            .or_else(|| u.get("prompt_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let completion_tokens = u
            .get("output_tokens")
            .or_else(|| u.get("completion_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut m = Map::new();
        m.insert("prompt_tokens".into(), json!(prompt_tokens));
        m.insert("completion_tokens".into(), json!(completion_tokens));
        m.insert(
            "total_tokens".into(),
            json!(prompt_tokens + completion_tokens),
        );
        m
    });

    Ok((parsed, usage))
}

/// Axum handler for `POST /v1/systemone`, `/api/v1/systemone`, and `/systemone`.
pub async fn handle_systemone(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let api_key = extract_client_api_key(&headers, uri.query());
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

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return error_response(400, "Invalid JSON body", &[]);
    };
    let model_str = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if model_str.is_empty() {
        return error_response(400, "Missing model", &[]);
    }

    let info = match get_model_info(&state.db, &model_str).await {
        Ok(i) => i,
        Err(e) => return error_response(500, &e.to_string(), &[]),
    };
    let Some(provider) = info.provider else {
        return error_response(400, "Invalid model format", &[]);
    };
    let model = info.model;

    // Validate payload shape early before key-access/credential lookup (`systemone.js`)
    let (_, custom_shape) = lookup_custom_systemone_model(&state, &provider, &model).await;
    if let Some(err) = validate_systemone_payload(&body, &provider, &model, custom_shape.as_deref())
    {
        return error_response(400, err, &[]);
    }

    if let Ok(Some(mut ctx)) = get_key_access_context(&state.db, &headers, uri.query()).await {
        if let Ok(Some(denied)) = ctx
            .enforce_resolved(&state.db, &model_str, &provider, &model)
            .await
        {
            return denied;
        }
    }

    let mut excluded = HashSet::new();
    let mut last_status = None;
    let mut last_error = None;

    loop {
        let mut creds = match state
            .credentials
            .get_provider_credentials(&state.db, &provider, &excluded, Some(&model))
            .await
        {
            Ok(CredentialLookup::Found(c)) => *c,
            Ok(CredentialLookup::AllRateLimited {
                retry_after_ms,
                retry_after_human,
                last_error: db_err,
                last_error_code,
            }) => {
                let msg = last_error
                    .or(db_err)
                    .unwrap_or_else(|| "Unavailable".into());
                let status = last_status.or(last_error_code).unwrap_or(503);
                return unavailable_response(
                    status,
                    &format!("[{provider}/{model}] {msg}"),
                    retry_after_ms,
                    &retry_after_human,
                    &[],
                );
            }
            Ok(CredentialLookup::None) => {
                if excluded.is_empty() {
                    return error_response(
                        400,
                        &format!("No credentials for provider: {provider}"),
                        &[],
                    );
                }
                return error_response(
                    last_status.unwrap_or(503),
                    last_error.as_deref().unwrap_or("All accounts unavailable"),
                    &[],
                );
            }
            Err(e) => return error_response(500, &e.to_string(), &[]),
        };

        let conn_id = creds.connection_id.clone().unwrap_or_default();
        check_and_refresh_token(&state.db, &state.http, &provider, &mut creds).await;
        match execute_systemone_call(&state, &provider, &model, &body, &creds).await {
            Ok((response_body, usage)) => {
                if !conn_id.is_empty() && conn_id != "noauth" {
                    let _ = clear_account_error(&state.db, &creds, Some(&model)).await;
                }
                if let Some(tokens) = usage {
                    let db = state.db.clone();
                    let rec = UsageEntry {
                        timestamp: None,
                        provider: Some(provider.clone()),
                        model: Some(model.clone()),
                        connection_id: creds.connection_id.clone(),
                        api_key: api_key.clone(),
                        endpoint: Some(uri.path().to_string()),
                        tokens,
                        cost: 0.0,
                        status: Some("success".into()),
                    };
                    tokio::spawn(async move {
                        let _ = db.save_request_usage(rec).await;
                    });
                }
                return json_response(
                    200,
                    &response_body,
                    &[("access-control-allow-origin".to_string(), "*".to_string())],
                );
            }
            Err((status, err_msg, resets_at_ms)) => {
                let should_fb = if !conn_id.is_empty() && conn_id != "noauth" {
                    mark_account_unavailable(
                        &state.db,
                        &conn_id,
                        status,
                        &err_msg,
                        Some(&provider),
                        Some(&model),
                        resets_at_ms,
                    )
                    .await
                    .map(|(fb, _)| fb)
                    .unwrap_or(false)
                } else {
                    false
                };
                if should_fb {
                    excluded.insert(conn_id);
                    last_status = Some(status);
                    last_error = Some(err_msg);
                    continue;
                }
                return error_response(status, &err_msg, &[]);
            }
        }
    }
}

/// True when `model_str` resolves to a System One provider/model (`payloadShape` / `systemoneConfig`).
pub fn is_systemone_model(provider: &str, model: &str) -> bool {
    if systemone_config(provider).is_none() {
        return false;
    }
    let alias = registry::provider_alias(provider);
    registry::models::get_model_type(&alias, model).as_deref() == Some("systemone")
        || model.to_ascii_lowercase().contains("clef")
        || model.to_ascii_lowercase().contains("jev")
        || model.to_ascii_lowercase().contains("drex")
        || model.to_ascii_lowercase().contains("clairic")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_systemone_state_and_questions() {
        assert_eq!(
            validate_systemone_payload(&json!({}), "opencode", "clef", None),
            Some("Missing required field: state")
        );
        assert_eq!(
            validate_systemone_payload(&json!({ "state": "hello" }), "opencode", "clef", None),
            Some("Missing required field: questions")
        );
        assert_eq!(
            validate_systemone_payload(
                &json!({ "state": "hello", "questions": { "route": ["a", "b"] } }),
                "opencode",
                "clef",
                None
            ),
            None
        );
        assert_eq!(
            validate_systemone_payload(
                &json!({ "state": "hello", "fields": { "topic": "string" } }),
                "cloudflare",
                "clairic",
                Some("fields")
            ),
            None
        );
    }

    #[test]
    fn joins_systemone_override_url_without_doubling_v1() {
        let cfg =
            json!({ "baseUrl": "https://api.example.com/v1/systemone", "path": "/v1/systemone" });
        assert_eq!(
            build_systemone_url(Some("https://my.host/v1"), Some(&cfg)).as_deref(),
            Some("https://my.host/v1/systemone")
        );
        assert_eq!(
            build_systemone_url(Some("https://my.host/v1/systemone/"), Some(&cfg)).as_deref(),
            Some("https://my.host/v1/systemone")
        );
        assert_eq!(
            build_systemone_url(Some("https://my.host"), Some(&cfg)).as_deref(),
            Some("https://my.host/v1/systemone")
        );
    }

    #[test]
    fn cloudflare_url_uses_raw_model_while_body_uses_short_selector() {
        let mut creds = Credentials::default();
        creds
            .provider_specific_data
            .insert("accountId".into(), json!("acct-123"));
        let cfg = systemone_config("cloudflare-ai");
        let (url, body_model) = resolve_systemone_target(
            "cloudflare-ai",
            "@cf/cloudflare/clef",
            &json!({ "state": "hi", "questions": { "ok": { "type": "noul" } } }),
            &creds,
            cfg.as_ref(),
            None,
        )
        .unwrap();
        assert_eq!(
            url,
            "https://api.cloudflare.com/client/v4/accounts/acct-123/ai/run/@cf/cloudflare/clef"
        );
        assert_eq!(body_model, "clef");
    }
}

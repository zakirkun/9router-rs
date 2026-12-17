//! OAuth / token / PAT / cookie credential import endpoints
//! (reference: `src/app/api/oauth/*/route.js`).

use crate::error::json_response;
use crate::registry;
use crate::server::api::providers::to_provider_connection_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Map, Value};

/// Decode unverified JWT payload JSON for extracting display metadata (email, workspace, plan, exp).
fn decode_jwt_payload(token: &str) -> Option<Value> {
    let payload_b64 = token.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| {
            let std_b64 = payload_b64.replace('-', "+").replace('_', "/");
            let pad = (4 - (std_b64.len() % 4)) % 4;
            base64::engine::general_purpose::STANDARD
                .decode(format!("{std_b64}{}", "=".repeat(pad)))
        })
        .ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn extract_codex_claims(token: &str) -> (Option<String>, Map<String, Value>) {
    let mut psd = Map::new();
    psd.insert("authMethod".into(), json!("access_token"));
    let mut email: Option<String> = None;
    if let Some(payload) = decode_jwt_payload(token) {
        let auth = payload.get("https://api.openai.com/auth");
        let profile = payload.get("https://api.openai.com/profile");
        email = profile
            .and_then(|p| p.get("email"))
            .or_else(|| payload.get("email"))
            .or_else(|| payload.get("preferred_username"))
            .and_then(Value::as_str)
            .map(str::to_string);
        if let Some(acct) = auth
            .and_then(|a| a.get("chatgpt_account_id"))
            .and_then(Value::as_str)
        {
            psd.insert("chatgptAccountId".into(), json!(acct));
        }
        if let Some(plan) = auth
            .and_then(|a| a.get("chatgpt_plan_type"))
            .and_then(Value::as_str)
        {
            psd.insert("chatgptPlanType".into(), json!(plan));
        }
        if let Some(exp) = payload.get("exp").and_then(Value::as_i64) {
            psd.insert("jwtExp".into(), json!(exp));
        }
    }
    (email, psd)
}

/// `POST /api/oauth/import` — generic OAuth / token import for any registered provider.
pub async fn generic_oauth_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(raw_provider) = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "provider is required" }), &[]);
    };
    let provider = registry::resolve_provider_alias(raw_provider);
    let access_token = body
        .get("accessToken")
        .or_else(|| body.get("token"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let refresh_token = body
        .get("refreshToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if access_token.is_none() && refresh_token.is_none() {
        return json_response(
            400,
            &json!({ "error": "accessToken or refreshToken is required" }),
            &[],
        );
    }

    let auth_type =
        body.get("authType")
            .and_then(Value::as_str)
            .unwrap_or(if refresh_token.is_some() {
                "oauth"
            } else {
                "access_token"
            });
    let mut data = Map::new();
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!(auth_type));
    if let Some(at) = access_token {
        data.insert("accessToken".into(), json!(at));
    }
    if let Some(rt) = refresh_token {
        data.insert("refreshToken".into(), json!(rt));
    }
    for key in [
        "name",
        "email",
        "expiresAt",
        "projectId",
        "idToken",
        "scope",
    ] {
        if let Some(v) = body.get(key).filter(|v| !v.is_null()) {
            data.insert(key.to_string(), v.clone());
        }
    }
    if let Some(psd) = body.get("providerSpecificData").and_then(Value::as_object) {
        data.insert("providerSpecificData".into(), Value::Object(psd.clone()));
    }
    data.insert("testStatus".into(), json!("active"));
    data.insert("isActive".into(), json!(true));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": to_provider_connection_response(&conn),
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/oauth/codex/import-token` — import a ChatGPT/Codex JWT access token.
pub async fn codex_import_token(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(token) = body
        .get("accessToken")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "Access token is required" }), &[]);
    };
    let (email, psd) = extract_codex_claims(token);
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| email.clone())
        .unwrap_or_else(|| "ChatGPT Access Token".to_string());

    let workspace = psd
        .get("chatgptAccountId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let plan = psd
        .get("chatgptPlanType")
        .and_then(Value::as_str)
        .map(str::to_string);

    let mut data = Map::new();
    data.insert("provider".into(), json!("codex"));
    data.insert("authType".into(), json!("access_token"));
    data.insert("accessToken".into(), json!(token));
    data.insert("name".into(), json!(name));
    if let Some(em) = &email {
        data.insert("email".into(), json!(em));
    }
    if let Some(exp) = psd.get("jwtExp").and_then(Value::as_i64) {
        if let Some(dt) = chrono::DateTime::from_timestamp(exp, 0) {
            data.insert(
                "expiresAt".into(),
                json!(dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
            );
        }
    }
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                    "name": conn.name,
                    "workspace": workspace,
                    "plan": plan,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/oauth/codex/bulk-import` — import multiple ChatGPT/Codex tokens in one request
/// (supports `{ tokens: [...] }`, `{ accounts: [...] }`, or top-level JSON array).
pub async fn codex_bulk_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let items_opt = body
        .as_array()
        .or_else(|| body.get("tokens").and_then(Value::as_array))
        .or_else(|| body.get("accounts").and_then(Value::as_array));
    let Some(items) = items_opt else {
        return json_response(
            400,
            &json!({ "error": "tokens or accounts array is required" }),
            &[],
        );
    };
    let mut imported = Vec::new();
    let mut failed = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let token = item
            .as_str()
            .or_else(|| item.get("accessToken").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(tok) = token else {
            failed.push(json!({ "index": idx, "error": "Empty token" }));
            continue;
        };
        let (email, psd) = extract_codex_claims(tok);
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| email.clone())
            .unwrap_or_else(|| format!("ChatGPT Token {}", idx + 1));
        let mut data = Map::new();
        data.insert("provider".into(), json!("codex"));
        data.insert("authType".into(), json!("access_token"));
        data.insert("accessToken".into(), json!(tok));
        data.insert("name".into(), json!(name));
        if let Some(em) = email {
            data.insert("email".into(), json!(em));
        }
        data.insert("providerSpecificData".into(), Value::Object(psd));
        data.insert("testStatus".into(), json!("active"));
        match state.db.create_provider_connection(data).await {
            Ok(conn) => imported.push(to_provider_connection_response(&conn)),
            Err(e) => failed.push(json!({ "index": idx, "error": e.to_string() })),
        }
    }
    json_response(
        200,
        &json!({
            "success": true,
            "importedCount": imported.len(),
            "failedCount": failed.len(),
            "imported": imported,
            "failed": failed,
        }),
        &[],
    )
}

/// `POST /api/oauth/kiro/api-key` — import a Kiro headless API key.
pub async fn kiro_api_key(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(api_key) = body
        .get("apiKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_response(400, &json!({ "error": "API key is required" }), &[]);
    };
    let region = body
        .get("region")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("us-east-1");
    let email = decode_jwt_payload(api_key)
        .and_then(|p| p.get("email").and_then(Value::as_str).map(str::to_string));
    let expires = (chrono::Utc::now() + chrono::Duration::days(365))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();

    let mut psd = Map::new();
    psd.insert("region".into(), json!(region));
    psd.insert("authMethod".into(), json!("api_key"));
    psd.insert("provider".into(), json!("API Key"));
    if let Some(arn) = body.get("profileArn").and_then(Value::as_str) {
        psd.insert("profileArn".into(), json!(arn));
    }

    let mut data = Map::new();
    data.insert("provider".into(), json!("kiro"));
    data.insert("authType".into(), json!("api_key"));
    data.insert("accessToken".into(), json!(api_key));
    data.insert("expiresAt".into(), json!(expires));
    if let Some(em) = email {
        data.insert("email".into(), json!(em));
    }
    data.insert("providerSpecificData".into(), Value::Object(psd));
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": {
                    "id": conn.id,
                    "provider": conn.provider,
                    "email": conn.email,
                }
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// Shared simple credential importer for Kiro refresh, Cursor, iFlow cookie, GitLab PAT, Zed.
async fn import_provider_token(
    state: &AppState,
    provider: &str,
    auth_type: &str,
    token_field: &str,
    body_bytes: Bytes,
) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let token = body
        .get(token_field)
        .or_else(|| body.get("accessToken"))
        .or_else(|| body.get("token"))
        .or_else(|| body.get("apiKey"))
        .or_else(|| body.get("cookie"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(tok) = token else {
        return json_response(
            400,
            &json!({ "error": format!("{token_field} is required") }),
            &[],
        );
    };

    let mut data = Map::new();
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!(auth_type));
    if auth_type == "apikey" {
        data.insert("apiKey".into(), json!(tok));
    } else {
        data.insert("accessToken".into(), json!(tok));
    }
    if let Some(rt) = body
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        data.insert("refreshToken".into(), json!(rt));
    }
    if let Some(name) = body.get("name").and_then(Value::as_str) {
        data.insert("name".into(), json!(name));
    }
    if let Some(email) = body.get("email").and_then(Value::as_str) {
        data.insert("email".into(), json!(email));
    }
    if let Some(psd) = body.get("providerSpecificData").and_then(Value::as_object) {
        data.insert("providerSpecificData".into(), Value::Object(psd.clone()));
    }
    data.insert("testStatus".into(), json!("active"));

    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "success": true,
                "connection": to_provider_connection_response(&conn),
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/oauth/kiro/import`.
pub async fn kiro_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "kiro", "oauth", "refreshToken", body_bytes).await
}

/// `POST /api/oauth/cursor/import`.
pub async fn cursor_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "cursor", "oauth", "accessToken", body_bytes).await
}

/// `POST /api/oauth/iflow/cookie`.
pub async fn iflow_cookie(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "iflow", "oauth", "cookie", body_bytes).await
}

/// `POST /api/oauth/gitlab/pat`.
pub async fn gitlab_pat(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "gitlab", "apikey", "token", body_bytes).await
}

/// `POST /api/oauth/zed/import`.
pub async fn zed_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "zed", "oauth", "accessToken", body_bytes).await
}

/// `GET /api/oauth/cursor/import` — inspect local Cursor SQLite/token availability.
pub async fn cursor_import_get() -> Response {
    let found = find_local_cli_token("cursor");
    json_response(
        200,
        &json!({ "found": found.is_some(), "provider": "cursor" }),
        &[],
    )
}

/// `POST /api/oauth/grok-cli/bulk-import` — bulk import Grok CLI OAuth/token accounts.
pub async fn grok_cli_bulk_import(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let Some(items) = body
        .as_array()
        .or_else(|| body.get("accounts").and_then(Value::as_array))
        .or_else(|| body.get("tokens").and_then(Value::as_array))
    else {
        return json_response(
            400,
            &json!({ "error": "accounts/tokens array is required" }),
            &[],
        );
    };
    let mut imported = Vec::new();
    let mut failed = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let access = item
            .as_str()
            .or_else(|| {
                item.get("accessToken")
                    .or_else(|| item.get("access_token"))
                    .and_then(Value::as_str)
            })
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let refresh = item
            .get("refreshToken")
            .or_else(|| item.get("refresh_token"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if access.is_none() && refresh.is_none() {
            failed.push(json!({ "index": idx, "error": "Missing token" }));
            continue;
        }
        let mut data = Map::new();
        data.insert("provider".into(), json!("grok-cli"));
        data.insert("authType".into(), json!("oauth"));
        if let Some(a) = access {
            data.insert("accessToken".into(), json!(a));
        }
        if let Some(r) = refresh {
            data.insert("refreshToken".into(), json!(r));
        }
        if let Some(em) = item.get("email").and_then(Value::as_str) {
            data.insert("email".into(), json!(em));
        }
        data.insert("testStatus".into(), json!("active"));
        match state.db.create_provider_connection(data).await {
            Ok(c) => imported.push(to_provider_connection_response(&c)),
            Err(e) => failed.push(json!({ "index": idx, "error": e.to_string() })),
        }
    }
    json_response(
        200,
        &json!({
            "success": true,
            "importedCount": imported.len(),
            "failedCount": failed.len(),
            "imported": imported,
            "failed": failed,
        }),
        &[],
    )
}

/// `POST /api/oauth/kiro/import-cli-proxy` — import Kiro CLI proxy credentials JSON.
pub async fn kiro_import_cli_proxy(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "kiro", "oauth", "refreshToken", body_bytes).await
}

/// `GET /api/oauth/kiro/social-authorize` — build Kiro social OAuth authorization URL.
pub async fn kiro_social_authorize() -> Response {
    let state_tok = uuid::Uuid::new_v4().to_string();
    let url = format!("https://app.kiro.dev/signin?state={state_tok}");
    json_response(200, &json!({ "authUrl": url, "state": state_tok }), &[])
}

/// `POST /api/oauth/kiro/social-exchange` — exchange Kiro social code / token into connection.
pub async fn kiro_social_exchange(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "kiro", "oauth", "accessToken", body_bytes).await
}

/// `POST /api/oauth/xiaomi-mimo/api-key` — import Xiaomi MiMo API key.
pub async fn xiaomi_mimo_api_key(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    import_provider_token(&state, "xiaomi-mimo", "apikey", "apiKey", body_bytes).await
}

/// `POST /api/oauth/xiaomi-mimo/login/start` — browser web-login helper status.
pub async fn xiaomi_mimo_login_start() -> Response {
    json_response(
        200,
        &json!({
            "started": false,
            "requiresExternalBrowser": true,
            "message": "Use /api/oauth/xiaomi-mimo/api-key or /api/oauth/xiaomi-mimo/authorize for headless OAuth/API key import."
        }),
        &[],
    )
}

/// `GET /api/oauth/xiaomi-mimo/login/status`
pub async fn xiaomi_mimo_login_status() -> Response {
    json_response(200, &json!({ "status": "idle", "connected": false }), &[])
}

fn find_local_cli_token(provider: &str) -> Option<(String, Option<String>)> {
    let home = dirs::home_dir()?;
    let candidates: Vec<std::path::PathBuf> = match provider {
        "kiro" => vec![
            home.join(".aws")
                .join("sso")
                .join("cache")
                .join("kiro-auth-token.json"),
            home.join(".kiro").join("auth.json"),
        ],
        "commandcode" => vec![home.join(".commandcode").join("credentials.json")],
        "xiaomi-mimo" => vec![home.join(".mimocode").join("auth.json")],
        "zed" => vec![home.join(".config").join("zed").join("credentials.json")],
        "cursor" => vec![home.join(".cursor").join("auth.json")],
        _ => Vec::new(),
    };
    for path in candidates {
        if let Ok(txt) = std::fs::read_to_string(&path) {
            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                let at = v
                    .get("accessToken")
                    .or_else(|| v.get("access_token"))
                    .or_else(|| v.get("apiKey"))
                    .or_else(|| v.get("token"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let rt = v
                    .get("refreshToken")
                    .or_else(|| v.get("refresh_token"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                if let Some(tok) = at {
                    return Some((tok, rt));
                }
            }
        }
    }
    None
}

/// Local-only `GET /api/oauth/{provider}/auto-import` (`commandcode`, `cursor`, `kiro`, `xiaomi-mimo`, `zed`).
pub async fn local_auto_import(
    State(state): State<AppState>,
    axum::extract::Path(raw_provider): axum::extract::Path<String>,
) -> Response {
    let provider = registry::resolve_provider_alias(&raw_provider);
    let Some((token, refresh)) = find_local_cli_token(&provider) else {
        return json_response(
            200,
            &json!({
                "found": false,
                "provider": provider,
                "message": format!("No local credentials found for {provider}"),
            }),
            &[],
        );
    };
    let mut data = Map::new();
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!("oauth"));
    data.insert("accessToken".into(), json!(token));
    if let Some(rt) = refresh {
        data.insert("refreshToken".into(), json!(rt));
    }
    data.insert("testStatus".into(), json!("active"));
    match state.db.create_provider_connection(data).await {
        Ok(conn) => json_response(
            200,
            &json!({
                "found": true,
                "imported": true,
                "connection": to_provider_connection_response(&conn),
            }),
            &[],
        ),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

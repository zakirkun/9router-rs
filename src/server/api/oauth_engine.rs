//! Dynamic interactive OAuth engine (`GET, POST /api/oauth/{provider}/{action}`)
//! with PKCE S256, RFC 8628 device-code flow, reconnect-in-place, and ephemeral
//! loopback callback proxy server
//! (reference: `src/app/api/oauth/[provider]/[action]/route.js`, `src/lib/oauth/*`).

use crate::error::json_response;
use crate::registry;
use crate::server::api::providers::to_provider_connection_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{OriginalUri, Path, State};
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[derive(Debug, Clone)]
struct OAuthSessionEntry {
    provider: String,
    state: String,
    code_verifier: String,
    redirect_uri: String,
    code: Option<String>,
    error: Option<String>,
    completed: bool,
    connection_id: Option<String>,
}

struct RunningProxy {
    port: u16,
    callback_url: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

static OAUTH_SESSIONS: LazyLock<Mutex<HashMap<String, OAuthSessionEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static RUNNING_PROXIES: LazyLock<Mutex<HashMap<String, RunningProxy>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn rand_b64url(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn s256_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

async fn start_callback_proxy(
    provider: &str,
    preferred_port: Option<u16>,
) -> Result<(u16, String), String> {
    if let Ok(guard) = RUNNING_PROXIES.lock() {
        if let Some(existing) = guard.get(provider) {
            return Ok((existing.port, existing.callback_url.clone()));
        }
    }
    let bind_addr = format!("127.0.0.1:{}", preferred_port.unwrap_or(0));
    let listener = match TcpListener::bind(&bind_addr).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("Failed to bind local OAuth callback server: {e}"))?,
    };
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to inspect callback addr: {e}"))?
        .port();
    let callback_url = format!("http://localhost:{port}/callback");
    let (tx, mut rx) = oneshot::channel::<()>();
    let prov = provider.to_string();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req_line = String::from_utf8_lossy(&buf[..n])
                        .lines()
                        .next()
                        .unwrap_or("")
                        .to_string();
                    if let Some(path_q) = req_line.split_whitespace().nth(1) {
                        if let Some((_, query)) = path_q.split_once('?') {
                            let qmap: HashMap<String, String> =
                                url::form_urlencoded::parse(query.as_bytes())
                                    .into_owned()
                                    .collect();
                            let st = qmap.get("state").cloned().unwrap_or_default();
                            let code = qmap.get("code").cloned();
                            let err = qmap.get("error").cloned();
                            if let Ok(mut sessions) = OAUTH_SESSIONS.lock() {
                                let target_key = if sessions.contains_key(&st) {
                                    Some(st)
                                } else {
                                    sessions
                                        .iter()
                                        .find(|(_, e)| e.provider == prov && !e.completed)
                                        .map(|(k, _)| k.clone())
                                };
                                if let Some(k) = target_key {
                                    if let Some(entry) = sessions.get_mut(&k) {
                                        entry.code = code;
                                        entry.error = err;
                                        entry.completed = true;
                                    }
                                }
                            }
                        }
                    }
                    let html = "<!doctype html><html><body style=\"font-family:sans-serif;padding:40px;text-align:center\"><h2>Authorization received</h2><p>You can close this tab and return to 9Router.</p></body></html>";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    );
                    let _ = stream.write_all(resp.as_bytes()).await;
                }
            }
        }
    });

    if let Ok(mut guard) = RUNNING_PROXIES.lock() {
        guard.insert(
            provider.to_string(),
            RunningProxy {
                port,
                callback_url: callback_url.clone(),
                shutdown_tx: Some(tx),
            },
        );
    }
    Ok((port, callback_url))
}

fn stop_callback_proxy(provider: &str) {
    if let Ok(mut guard) = RUNNING_PROXIES.lock() {
        if let Some(mut proxy) = guard.remove(provider) {
            if let Some(tx) = proxy.shutdown_tx.take() {
                let _ = tx.send(());
            }
        }
    }
}

async fn save_oauth_connection(
    state: &AppState,
    provider: &str,
    mut data: Map<String, Value>,
    reconnect_id: Option<&str>,
) -> Result<crate::db::Connection, String> {
    if let Some(cid) = reconnect_id.filter(|s| !s.is_empty()) {
        let existing = state
            .db
            .get_provider_connection_by_id(cid)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Connection to reconnect not found".to_string())?;
        if existing.provider != provider {
            return Err("Connection to reconnect does not belong to this provider".to_string());
        }
        data.remove("provider");
        data.remove("name");
        data.remove("priority");
        data.remove("isActive");
        if let Some(Value::Object(new_psd)) = data.remove("providerSpecificData") {
            let mut merged = existing.provider_specific_data();
            for (k, v) in new_psd {
                merged.insert(k, v);
            }
            data.insert("providerSpecificData".into(), Value::Object(merged));
        }
        data.insert("testStatus".into(), json!("active"));
        return state
            .db
            .update_provider_connection(cid, data)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Failed to update connection".to_string());
    }
    data.insert("provider".into(), json!(provider));
    data.insert("authType".into(), json!("oauth"));
    data.insert("isActive".into(), json!(true));
    data.insert("testStatus".into(), json!("active"));
    state
        .db
        .create_provider_connection(data)
        .await
        .map_err(|e| e.to_string())
}

/// `GET /api/oauth/{provider}/{action}` (`authorize`, `device-code`, `poll-status`, `ide-status`, `lease-status`).
pub async fn oauth_action_get(
    State(state): State<AppState>,
    Path((raw_provider, action)): Path<(String, String)>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let provider = registry::resolve_provider_alias(&raw_provider);
    let q: HashMap<String, String> = uri
        .query()
        .map(|s| {
            url::form_urlencoded::parse(s.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let oauth_cfg = registry::oauth_config(&provider);
    let transport = registry::transport(&provider);

    match action.as_str() {
        "authorize" => {
            let auth_url_base = oauth_cfg
                .and_then(|o| o.get("authorizeUrl").or_else(|| o.get("authUrl")))
                .and_then(Value::as_str)
                .unwrap_or("");
            if auth_url_base.is_empty() {
                return json_response(
                    400,
                    &json!({ "error": format!("Provider '{provider}' does not configure an authorizeUrl") }),
                    &[],
                );
            }
            let client_id = q
                .get("clientId")
                .cloned()
                .or_else(|| transport.and_then(|t| t.client_id.clone()))
                .or_else(|| {
                    oauth_cfg
                        .and_then(|o| o.get("clientId"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let redirect_uri = q
                .get("redirect_uri")
                .cloned()
                .unwrap_or_else(|| "http://localhost:8080/callback".to_string());
            let scope = oauth_cfg
                .and_then(|o| o.get("scope").or_else(|| o.get("scopes")))
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    Value::Array(a) => a
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                    _ => String::new(),
                })
                .unwrap_or_default();

            let state_tok = q.get("state").cloned().unwrap_or_else(|| rand_b64url(24));
            let verifier = rand_b64url(32);
            let challenge = s256_challenge(&verifier);

            let Ok(mut url) = url::Url::parse(auth_url_base) else {
                return json_response(
                    500,
                    &json!({ "error": "Invalid provider authorizeUrl" }),
                    &[],
                );
            };
            url.query_pairs_mut()
                .append_pair("response_type", "code")
                .append_pair("client_id", &client_id)
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("state", &state_tok)
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
            if !scope.is_empty() {
                url.query_pairs_mut().append_pair("scope", &scope);
            }

            if let Ok(mut guard) = OAUTH_SESSIONS.lock() {
                guard.insert(
                    state_tok.clone(),
                    OAuthSessionEntry {
                        provider: provider.clone(),
                        state: state_tok.clone(),
                        code_verifier: verifier.clone(),
                        redirect_uri: redirect_uri.clone(),
                        code: None,
                        error: None,
                        completed: false,
                        connection_id: None,
                    },
                );
            }
            json_response(
                200,
                &json!({
                    "authUrl": url.as_str(),
                    "authorizeUrl": url.as_str(),
                    "state": state_tok,
                    "codeVerifier": verifier,
                    "codeChallenge": challenge,
                    "redirectUri": redirect_uri,
                }),
                &[],
            )
        }
        "device-code" => {
            let device_url = oauth_cfg
                .and_then(|o| o.get("deviceCodeUrl"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if device_url.is_empty() {
                return json_response(
                    400,
                    &json!({ "error": format!("Provider '{provider}' does not support device-code OAuth") }),
                    &[],
                );
            }
            let client_id = transport
                .and_then(|t| t.client_id.clone())
                .or_else(|| {
                    oauth_cfg
                        .and_then(|o| o.get("clientId"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let scope = oauth_cfg
                .and_then(|o| o.get("scope"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let client = match state.http.client_for(device_url, None) {
                Ok(c) => c,
                Err(e) => return json_response(502, &json!({ "error": e }), &[]),
            };
            let mut form = vec![("client_id", client_id.as_str())];
            if !scope.is_empty() {
                form.push(("scope", scope));
            }
            match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(device_url)
                    .header("Accept", "application/json")
                    .form(&form)
                    .send(),
            )
            .await
            {
                Ok(Ok(resp)) => {
                    let st = resp.status().as_u16();
                    let body: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                    json_response(st, &body, &[])
                }
                Ok(Err(e)) => json_response(502, &json!({ "error": e.to_string() }), &[]),
                Err(_) => json_response(
                    504,
                    &json!({ "error": "Device code request timed out" }),
                    &[],
                ),
            }
        }
        "poll-status" => {
            let st = q.get("state").cloned().unwrap_or_default();
            let entry = OAUTH_SESSIONS.lock().ok().and_then(|g| g.get(&st).cloned());
            match entry {
                Some(s) => json_response(
                    200,
                    &json!({
                        "status": if s.error.is_some() { "error" } else if s.completed { "completed" } else { "pending" },
                        "state": s.state,
                        "code": s.code,
                        "error": s.error,
                        "connectionId": s.connection_id,
                    }),
                    &[],
                ),
                None => json_response(200, &json!({ "status": "not_found" }), &[]),
            }
        }
        "ide-status" | "lease-status" => json_response(
            200,
            &json!({
                "provider": provider,
                "installed": false,
                "available": false,
            }),
            &[],
        ),
        _ => json_response(
            400,
            &json!({ "error": format!("Unsupported OAuth GET action: {action}") }),
            &[],
        ),
    }
}

/// `POST /api/oauth/{provider}/{action}` (`exchange`, `poll`, `start-proxy`, `stop-proxy`,
/// `register-session`, `manual-code`, `lease-connect`).
pub async fn oauth_action_post(
    State(state): State<AppState>,
    Path((raw_provider, action)): Path<(String, String)>,
    body_bytes: Bytes,
) -> Response {
    let provider = registry::resolve_provider_alias(&raw_provider);
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let oauth_cfg = registry::oauth_config(&provider);
    let transport = registry::transport(&provider);
    let reconnect_id = body
        .get("reconnectConnectionId")
        .and_then(Value::as_str)
        .map(str::to_string);

    match action.as_str() {
        "start-proxy" => {
            let preferred_port = body.get("port").and_then(Value::as_u64).map(|p| p as u16);
            match start_callback_proxy(&provider, preferred_port).await {
                Ok((port, callback_url)) => json_response(
                    200,
                    &json!({ "success": true, "port": port, "callbackUrl": callback_url }),
                    &[],
                ),
                Err(e) => json_response(500, &json!({ "success": false, "error": e }), &[]),
            }
        }
        "stop-proxy" => {
            stop_callback_proxy(&provider);
            json_response(200, &json!({ "success": true }), &[])
        }
        "register-session" => {
            let st = body
                .get("state")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| rand_b64url(16));
            let verifier = body
                .get("codeVerifier")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let redirect_uri = body
                .get("redirectUri")
                .and_then(Value::as_str)
                .unwrap_or("http://localhost:8080/callback")
                .to_string();
            if let Ok(mut guard) = OAUTH_SESSIONS.lock() {
                guard.insert(
                    st.clone(),
                    OAuthSessionEntry {
                        provider,
                        state: st.clone(),
                        code_verifier: verifier,
                        redirect_uri,
                        code: None,
                        error: None,
                        completed: false,
                        connection_id: None,
                    },
                );
            }
            json_response(200, &json!({ "success": true, "state": st }), &[])
        }
        "exchange" | "manual-code" => {
            let Some(code) = body
                .get("code")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    400,
                    &json!({ "error": "Authorization code is required" }),
                    &[],
                );
            };
            let st = body.get("state").and_then(Value::as_str).unwrap_or("");
            let session = OAUTH_SESSIONS.lock().ok().and_then(|g| g.get(st).cloned());
            let redirect_uri = body
                .get("redirectUri")
                .or_else(|| body.get("redirect_uri"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| session.as_ref().map(|s| s.redirect_uri.clone()))
                .unwrap_or_else(|| "http://localhost:8080/callback".to_string());
            let code_verifier = body
                .get("codeVerifier")
                .or_else(|| body.get("code_verifier"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| session.as_ref().map(|s| s.code_verifier.clone()))
                .unwrap_or_default();

            let token_url = oauth_cfg
                .and_then(|o| o.get("tokenUrl"))
                .and_then(Value::as_str)
                .or_else(|| transport.and_then(|t| t.token_url.as_deref()))
                .unwrap_or("");
            if token_url.is_empty() {
                return json_response(
                    400,
                    &json!({ "error": format!("Provider '{provider}' has no tokenUrl") }),
                    &[],
                );
            }
            let client_id = transport
                .and_then(|t| t.client_id.clone())
                .or_else(|| {
                    oauth_cfg
                        .and_then(|o| o.get("clientId"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let client_secret = transport.and_then(|t| t.client_secret.clone());

            let client = match state.http.client_for(token_url, None) {
                Ok(c) => c,
                Err(e) => return json_response(502, &json!({ "error": e }), &[]),
            };
            let mut form = vec![
                ("grant_type", "authorization_code".to_string()),
                ("code", code.to_string()),
                ("redirect_uri", redirect_uri),
                ("client_id", client_id),
            ];
            if !code_verifier.is_empty() {
                form.push(("code_verifier", code_verifier));
            }
            if let Some(cs) = client_secret.filter(|s| !s.is_empty()) {
                form.push(("client_secret", cs));
            }

            let resp = match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&form)
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
                Err(_) => {
                    return json_response(504, &json!({ "error": "Token exchange timed out" }), &[])
                }
            };
            let status = resp.status().as_u16();
            let tok: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if !(200..300).contains(&status) {
                return json_response(status, &json!({ "error": tok }), &[]);
            }
            let Some(access_token) = tok
                .get("access_token")
                .or_else(|| tok.get("accessToken"))
                .and_then(Value::as_str)
            else {
                return json_response(
                    502,
                    &json!({ "error": "No access_token in OAuth response" }),
                    &[],
                );
            };
            let mut data = Map::new();
            data.insert("accessToken".into(), json!(access_token));
            if let Some(rt) = tok
                .get("refresh_token")
                .or_else(|| tok.get("refreshToken"))
                .and_then(Value::as_str)
            {
                data.insert("refreshToken".into(), json!(rt));
            }
            if let Some(idt) = tok.get("id_token").and_then(Value::as_str) {
                data.insert("idToken".into(), json!(idt));
            }
            if let Some(secs) = tok.get("expires_in").and_then(Value::as_i64) {
                let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
                data.insert(
                    "expiresAt".into(),
                    json!(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
                );
            }
            if let Some(name) = body.get("name").and_then(Value::as_str) {
                data.insert("name".into(), json!(name));
            }
            stop_callback_proxy(&provider);
            match save_oauth_connection(&state, &provider, data, reconnect_id.as_deref()).await {
                Ok(conn) => json_response(
                    200,
                    &json!({ "success": true, "connection": to_provider_connection_response(&conn) }),
                    &[],
                ),
                Err(e) => json_response(400, &json!({ "error": e }), &[]),
            }
        }
        "poll" => {
            let Some(device_code) = body
                .get("deviceCode")
                .or_else(|| body.get("device_code"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return json_response(400, &json!({ "error": "deviceCode is required" }), &[]);
            };
            let token_url = oauth_cfg
                .and_then(|o| o.get("tokenUrl"))
                .and_then(Value::as_str)
                .or_else(|| transport.and_then(|t| t.token_url.as_deref()))
                .unwrap_or("");
            if token_url.is_empty() {
                return json_response(
                    400,
                    &json!({ "error": format!("Provider '{provider}' has no tokenUrl") }),
                    &[],
                );
            }
            let client_id = transport
                .and_then(|t| t.client_id.clone())
                .or_else(|| {
                    oauth_cfg
                        .and_then(|o| o.get("clientId"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            let client = match state.http.client_for(token_url, None) {
                Ok(c) => c,
                Err(e) => return json_response(502, &json!({ "error": e }), &[]),
            };
            let resp = match tokio::time::timeout(
                Duration::from_secs(20),
                client
                    .post(token_url)
                    .header("Accept", "application/json")
                    .form(&[
                        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                        ("device_code", device_code),
                        ("client_id", client_id.as_str()),
                    ])
                    .send(),
            )
            .await
            {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return json_response(502, &json!({ "error": e.to_string() }), &[]),
                Err(_) => {
                    return json_response(504, &json!({ "error": "Device poll timed out" }), &[])
                }
            };
            let tok: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if let Some(err) = tok.get("error").and_then(Value::as_str) {
                let pending = matches!(err, "authorization_pending" | "slow_down");
                return json_response(
                    200,
                    &json!({
                        "success": false,
                        "pending": pending,
                        "error": err,
                        "errorDescription": tok.get("error_description"),
                    }),
                    &[],
                );
            }
            let Some(access_token) = tok.get("access_token").and_then(Value::as_str) else {
                return json_response(200, &json!({ "success": false, "pending": true }), &[]);
            };
            let mut data = Map::new();
            data.insert("accessToken".into(), json!(access_token));
            if let Some(rt) = tok.get("refresh_token").and_then(Value::as_str) {
                data.insert("refreshToken".into(), json!(rt));
            }
            if let Some(secs) = tok.get("expires_in").and_then(Value::as_i64) {
                let exp = chrono::Utc::now() + chrono::Duration::seconds(secs);
                data.insert(
                    "expiresAt".into(),
                    json!(exp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()),
                );
            }
            match save_oauth_connection(&state, &provider, data, reconnect_id.as_deref()).await {
                Ok(conn) => json_response(
                    200,
                    &json!({
                        "success": true,
                        "pending": false,
                        "connection": to_provider_connection_response(&conn),
                    }),
                    &[],
                ),
                Err(e) => json_response(400, &json!({ "error": e }), &[]),
            }
        }
        _ => json_response(
            400,
            &json!({ "error": format!("Unsupported OAuth POST action: {action}") }),
            &[],
        ),
    }
}

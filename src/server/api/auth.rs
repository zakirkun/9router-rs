//! Dashboard authentication endpoints: `/api/auth/{login,logout,status}`
//! (reference: `src/app/api/auth/{login,logout,status}/route.js`).

use crate::auth::session::{
    build_auth_cookie, build_clear_cookie, create_token, extract_cookie, should_use_secure_cookie,
    verify_password, verify_token, AUTH_COOKIE_NAME,
};
use crate::error::json_response;
use crate::server::peer::PeerInfo;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::Response;
use serde_json::{json, Value};

const RESET_HINT: &str =
    "Forgot password? Reset to default via 9Router CLI → Settings → Reset Password to Default.";

fn is_tunnel_request(headers: &HeaderMap, settings: &crate::db::Settings) -> bool {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    let matches_key = |key: &str| {
        settings
            .str_key(key)
            .and_then(|u| url::Url::parse(u).ok())
            .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
            .is_some_and(|h| !h.is_empty() && h == host)
    };
    matches_key("tunnelUrl") || matches_key("tailscaleUrl")
}

/// `POST /api/auth/login`.
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::Extension(peer): axum::Extension<PeerInfo>,
    body_bytes: Bytes,
) -> Response {
    let lock = state.login_limiter.check_lock(&peer.client_ip);
    if lock.locked {
        return json_response(
            429,
            &json!({
                "error": format!("Too many failed attempts. Try again in {}s. {RESET_HINT}", lock.retry_after_secs),
                "retryAfter": lock.retry_after_secs,
                "resetHint": RESET_HINT,
            }),
            &[("retry-after".to_string(), lock.retry_after_secs.to_string())],
        );
    }

    let Ok(body) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let password = body.get("password").and_then(Value::as_str).unwrap_or("");

    let settings = match state.db.get_settings().await {
        Ok(s) => s,
        Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
    };

    if is_tunnel_request(&headers, &settings) && !settings.tunnel_dashboard_access() {
        return json_response(
            403,
            &json!({ "error": "Dashboard access via tunnel is disabled" }),
            &[],
        );
    }

    // SSO-only lockout matching reference `src/app/api/auth/login/route.js`
    let auth_mode = settings.str_key("authMode").unwrap_or("password");
    let sso_type = settings.str_key("ssoType").unwrap_or("oidc");
    let oidc_configured = settings
        .str_key("oidcIssuerUrl")
        .is_some_and(|s| !s.is_empty())
        && settings
            .str_key("oidcClientId")
            .is_some_and(|s| !s.is_empty())
        && settings
            .str_key("oidcClientSecret")
            .is_some_and(|s| !s.is_empty());
    let saml_configured = settings
        .str_key("samlEntryPoint")
        .is_some_and(|s| !s.is_empty())
        && settings
            .str_key("samlIssuer")
            .is_some_and(|s| !s.is_empty())
        && settings.str_key("samlCert").is_some_and(|s| !s.is_empty());
    if matches!(auth_mode, "sso" | "saml" | "oidc") {
        let use_saml = auth_mode == "saml" || (auth_mode == "sso" && sso_type == "saml");
        let use_oidc = auth_mode == "oidc" || (auth_mode == "sso" && sso_type == "oidc");
        if use_saml && saml_configured {
            return json_response(
                403,
                &json!({ "error": "Password login is disabled. Use SAML SSO sign in." }),
                &[],
            );
        }
        if use_oidc && oidc_configured {
            return json_response(
                403,
                &json!({ "error": "Password login is disabled. Use OIDC sign in." }),
                &[],
            );
        }
    }

    let is_valid = verify_password(&state.config, &settings, password).await;
    if is_valid {
        state.login_limiter.record_success(&peer.client_ip);
        let must_change_password = settings.password_hash().is_none()
            && state.config.initial_password_env.is_none()
            && !peer.is_local_request(&headers);
        if must_change_password {
            return json_response(
                403,
                &json!({
                    "success": false,
                    "error": "Default password must be changed before remote access. Change it from the local machine (or set INITIAL_PASSWORD).",
                    "mustChangePassword": true,
                }),
                &[("cache-control".to_string(), "no-store".to_string())],
            );
        }

        let token = match create_token(state.config.jwt_secret.expose()) {
            Ok(t) => t,
            Err(e) => return json_response(500, &json!({ "error": e.to_string() }), &[]),
        };
        let secure = should_use_secure_cookie(&state.config, &headers);
        let cookie = build_auth_cookie(&token, secure);
        return json_response(
            200,
            &json!({ "success": true, "mustChangePassword": false }),
            &[
                ("cache-control".to_string(), "no-store".to_string()),
                ("set-cookie".to_string(), cookie),
            ],
        );
    }

    let remaining = state.login_limiter.record_fail(&peer.client_ip);
    let post_lock = state.login_limiter.check_lock(&peer.client_ip);
    if post_lock.locked {
        return json_response(
            429,
            &json!({
                "error": format!("Too many failed attempts. Try again in {}s. {RESET_HINT}", post_lock.retry_after_secs),
                "retryAfter": post_lock.retry_after_secs,
                "resetHint": RESET_HINT,
            }),
            &[(
                "retry-after".to_string(),
                post_lock.retry_after_secs.to_string(),
            )],
        );
    }

    json_response(
        401,
        &json!({
            "error": format!("Invalid password. {remaining} attempt(s) left before lockout."),
            "remainingBeforeLock": remaining,
        }),
        &[],
    )
}

/// `POST /api/auth/reset-password` (local-only, enforced by `dashboardGuard`).
pub async fn reset_password(State(state): State<AppState>) -> Response {
    let mut patch = serde_json::Map::new();
    patch.insert("password".into(), Value::Null);
    match state.db.update_settings(patch).await {
        Ok(_) => json_response(200, &json!({ "success": true }), &[]),
        Err(e) => json_response(500, &json!({ "error": e.to_string() }), &[]),
    }
}

/// `POST /api/auth/logout`.
pub async fn logout() -> Response {
    let mut resp = json_response(
        200,
        &json!({ "success": true }),
        &[("cache-control".to_string(), "no-store".to_string())],
    );
    let h = resp.headers_mut();
    for name in [
        AUTH_COOKIE_NAME,
        "oidc_state",
        "oidc_nonce",
        "oidc_code_verifier",
        "saml_state",
    ] {
        if let Ok(hv) = HeaderValue::from_str(&build_clear_cookie(name)) {
            h.append(header::SET_COOKIE, hv);
        }
    }
    resp
}

/// `GET /api/auth/status`.
pub async fn status(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let session = extract_cookie(&headers, AUTH_COOKIE_NAME)
        .and_then(|tok| verify_token(state.config.jwt_secret.expose(), &tok));

    let require_login = settings.require_login();
    let auth_mode = settings.str_key("authMode").unwrap_or("password");
    let sso_type = settings.str_key("ssoType").unwrap_or("oidc");
    let oidc_configured = settings
        .str_key("oidcIssuerUrl")
        .is_some_and(|s| !s.is_empty())
        && settings
            .str_key("oidcClientId")
            .is_some_and(|s| !s.is_empty())
        && settings
            .str_key("oidcClientSecret")
            .is_some_and(|s| !s.is_empty());
    let saml_configured = settings
        .str_key("samlEntryPoint")
        .is_some_and(|s| !s.is_empty())
        && settings.str_key("samlCert").is_some_and(|s| !s.is_empty());

    let oidc_name = session
        .as_ref()
        .and_then(|s| s.oidc_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let oidc_email = session
        .as_ref()
        .and_then(|s| s.oidc_email.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let saml_name = session
        .as_ref()
        .and_then(|s| s.saml_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let saml_email = session
        .as_ref()
        .and_then(|s| s.saml_email.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let is_saml = session.as_ref().and_then(|s| s.saml) == Some(true);
    let is_oidc = session.as_ref().and_then(|s| s.oidc) == Some(true);
    let display_name = saml_name
        .or(saml_email)
        .or(oidc_name)
        .or(oidc_email)
        .unwrap_or(if is_saml {
            "SAML user"
        } else if is_oidc {
            "OIDC user"
        } else {
            "Password user"
        });
    let login_method = if is_saml {
        "SAML"
    } else if is_oidc {
        "OIDC"
    } else {
        "Password"
    };

    let oidc_label = settings
        .str_key("oidcLoginLabel")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sign in with OIDC");
    let saml_label = settings
        .str_key("samlLoginLabel")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Sign in with SAML SSO");

    json_response(
        200,
        &json!({
            "requireLogin": require_login,
            "authMode": auth_mode,
            "ssoType": sso_type,
            "oidcConfigured": oidc_configured,
            "oidcLoginLabel": oidc_label,
            "samlConfigured": saml_configured,
            "samlLoginLabel": saml_label,
            "hasPassword": settings.password_hash().is_some(),
            "displayName": display_name,
            "loginMethod": login_method,
            "authenticated": session.is_some(),
            "oidcName": oidc_name,
            "oidcEmail": oidc_email,
            "oidcLogin": is_oidc,
            "samlName": saml_name,
            "samlEmail": saml_email,
            "samlLogin": is_saml,
        }),
        &[],
    )
}

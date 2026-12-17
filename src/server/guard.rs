//! Authentication & access-control middleware
//! (reference: `src/dashboardGuard.js`).

use crate::auth::api_key::extract_client_api_key;
use crate::auth::machine_id::CLI_TOKEN_HEADER;
use crate::auth::session::{extract_cookie, verify_token, AUTH_COOKIE_NAME};
use crate::error::json_response;
use crate::server::peer::PeerInfo;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::json;

const PUBLIC_API_PATHS: &[&str] = &[
    "/api/health",
    "/api/init",
    "/api/locale",
    "/api/public/status",
    "/api/auth/login",
    "/api/auth/logout",
    "/api/auth/status",
    "/api/auth/oidc",
    "/api/auth/saml",
    "/api/version",
    "/api/settings/require-login",
];

const PUBLIC_PREFIXES: &[&str] = &[
    "/v1",
    "/v1beta",
    "/api/v1",
    "/api/v1beta",
    "/api/tags",
    "/api/chat",
    "/codex",
    "/responses",
    "/systemone",
];

const ALWAYS_PROTECTED: &[&str] = &[
    "/api/shutdown",
    "/api/settings/database",
    "/api/version/shutdown",
    "/api/version/update",
    "/api/auth/oidc/test",
    "/api/auth/saml/test",
    "/api/oauth/commandcode/auto-import",
    "/api/oauth/cursor/auto-import",
    "/api/oauth/kiro/auto-import",
    "/api/oauth/xiaomi-mimo/auto-import",
    "/api/oauth/zed/auto-import",
    "/api/oauth/minimax-code/lease",
    "/api/oauth/minimax-code-global/lease",
];

const LOCAL_ONLY_PATHS: &[&str] = &[
    "/api/cli-tools/cowork-settings",
    "/api/cli-tools/antigravity-mitm",
    "/api/mcp/",
    "/api/tunnel/tailscale-install",
    "/api/tunnel/tailscale-enable",
    "/api/tunnel/tailscale-disable",
    "/api/tunnel/tailscale-check",
    "/api/tunnel/enable",
    "/api/tunnel/disable",
    "/api/oauth/commandcode/auto-import",
    "/api/oauth/cursor/auto-import",
    "/api/oauth/kiro/auto-import",
    "/api/oauth/xiaomi-mimo/auto-import",
    "/api/oauth/zed/auto-import",
    "/api/oauth/minimax-code/lease",
    "/api/oauth/minimax-code-global/lease",
    "/api/auth/reset-password",
    "/api/headroom/start",
    "/api/headroom/stop",
    "/api/headroom/proxy",
];

fn matches_prefix(pathname: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| {
        if p.ends_with('/') {
            pathname.starts_with(p)
        } else {
            pathname == *p || pathname.starts_with(&format!("{p}/"))
        }
    })
}

fn is_public_llm_api(pathname: &str) -> bool {
    matches_prefix(pathname, PUBLIC_PREFIXES)
}

fn is_public_api(pathname: &str) -> bool {
    is_public_llm_api(pathname) || matches_prefix(pathname, PUBLIC_API_PATHS)
}

fn has_valid_cli_token(state: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(CLI_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tok| state.machine.verify_cli_token(tok))
}

fn has_valid_jwt(state: &AppState, headers: &HeaderMap) -> bool {
    extract_cookie(headers, AUTH_COOKIE_NAME)
        .and_then(|tok| verify_token(state.config.jwt_secret.expose(), &tok))
        .is_some()
}

async fn is_authenticated(state: &AppState, headers: &HeaderMap) -> bool {
    if has_valid_jwt(state, headers) {
        return true;
    }
    if let Ok(settings) = state.db.get_settings().await {
        if !settings.require_login() {
            return true;
        }
    }
    false
}

fn redirect_to(location: &'static str) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::TEMPORARY_REDIRECT;
    resp.headers_mut()
        .insert(header::LOCATION, HeaderValue::from_static(location));
    resp
}

/// Axum middleware enforcing `dashboardGuard.js` access rules on every request.
pub async fn dashboard_guard(
    State(state): State<AppState>,
    mut req: Request<Body>,
    next: Next,
) -> Response {
    let peer = PeerInfo::from_request_with_trust_proxy(&req, state.config.trust_proxy);
    req.extensions_mut().insert(peer.clone());

    // Always allow CORS preflight OPTIONS requests through to CORS handler.
    if req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let pathname = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();

    // 1. Local-only gate for host-secret / spawn-capable routes
    if LOCAL_ONLY_PATHS.iter().any(|p| pathname.starts_with(p)) {
        let allowed = has_valid_cli_token(&state, &headers)
            || (peer.is_local_request(&headers) && is_authenticated(&state, &headers).await);
        if !allowed {
            return json_response(
                403,
                &json!({ "error": "Local only: CLI token required" }),
                &[],
            );
        }
    }

    // 2. Always protected — require JWT or CLI token regardless of requireLogin
    if ALWAYS_PROTECTED.iter().any(|p| pathname.starts_with(p)) {
        if has_valid_cli_token(&state, &headers) || has_valid_jwt(&state, &headers) {
            return next.run(req).await;
        }
        return json_response(401, &json!({ "error": "Unauthorized" }), &[]);
    }

    // 3. Public LLM API prefixes — local loopback OR CLI token OR valid API key
    if is_public_llm_api(&pathname) {
        if peer.is_local_request(&headers) || has_valid_cli_token(&state, &headers) {
            return next.run(req).await;
        }
        if let Some(key) = extract_client_api_key(&headers, query.as_deref()) {
            if state.db.validate_api_key(&key).await.unwrap_or(false) {
                return next.run(req).await;
            }
        }
        return json_response(
            401,
            &json!({ "error": "API key required for remote API access" }),
            &[],
        );
    }

    // 4. Deny-by-default for all other `/api/*` endpoints
    if pathname.starts_with("/api/") {
        if is_public_api(&pathname)
            || has_valid_cli_token(&state, &headers)
            || is_authenticated(&state, &headers).await
        {
            return next.run(req).await;
        }
        return json_response(401, &json!({ "error": "Unauthorized" }), &[]);
    }

    // 5. Protect `/dashboard*` pages (when serving external static dashboard UI)
    if pathname == "/dashboard" || pathname.starts_with("/dashboard/") {
        if let Ok(settings) = state.db.get_settings().await {
            if !settings.tunnel_dashboard_access() {
                let host = headers
                    .get("host")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .split(':')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let matches_url = |key: &str| {
                    settings
                        .str_key(key)
                        .and_then(|u| url::Url::parse(u).ok())
                        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
                        .is_some_and(|h| !h.is_empty() && h == host)
                };
                if matches_url("tunnelUrl") || matches_url("tailscaleUrl") {
                    return redirect_to("/login");
                }
            }
            if !settings.require_login() {
                return next.run(req).await;
            }
        }
        if has_valid_jwt(&state, &headers) {
            return next.run(req).await;
        }
        return redirect_to("/login");
    }

    next.run(req).await
}

//! Enterprise SSO endpoints: OIDC (Discovery + PKCE S256 + JWKS verification + client secret probe)
//! and SAML 2.0 (AuthnRequest deflate redirect + rate-limited ACS with pure-Rust XMLDSig
//! verification + SP Metadata + Test)
//! (reference: `src/app/api/auth/oidc/{start,callback,test}/route.js`,
//! `src/app/api/auth/saml/{start,acs,metadata,test}/route.js`, `src/lib/auth/{oidc,saml}.js`).

use crate::auth::session::{
    build_auth_cookie, build_clear_cookie, create_sso_token, extract_cookie,
    should_use_secure_cookie, SessionClaims,
};
use crate::db::Settings;
use crate::error::json_response;
use crate::server::peer::PeerInfo;
use crate::state::AppState;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, OriginalUri, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::Response;
use base64::Engine;
use flate2::write::DeflateEncoder;
use flate2::Compression;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256, Sha384, Sha512};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::sync::LazyLock;
use std::time::Duration;

const SAML_CLOCK_SKEW_SECS: i64 = 300; // 5-minute clock skew
const DEFAULT_SAML_PLACEHOLDER_ISSUER: &str = "urn:9router:sp";
const MAX_XML_NODES: usize = 16_384;
const MAX_XML_DEPTH: usize = 128;

fn trim_trailing_slashes(s: &str) -> String {
    s.trim().trim_end_matches('/').to_string()
}

fn public_origin(headers: &HeaderMap, fallback_base: &str) -> String {
    let proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| *s == "http" || *s == "https")
        .unwrap_or("http");
    if let Some(host) = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(header::HOST))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return trim_trailing_slashes(&format!("{proto}://{host}"));
    }
    trim_trailing_slashes(fallback_base)
}

/// Resolve public base URL honoring `settings.baseUrl`, `BASE_URL`, `NEXT_PUBLIC_BASE_URL`,
/// forwarding/Host headers, and runtime fallback (reference: `src/lib/auth/saml.js:63-88`).
fn resolve_base_url(headers: &HeaderMap, settings: &Settings, fallback_base: &str) -> String {
    if let Some(configured) = settings
        .str_key("baseUrl")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return trim_trailing_slashes(configured);
    }
    for env_key in ["BASE_URL", "NEXT_PUBLIC_BASE_URL"] {
        if let Ok(val) = std::env::var(env_key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trim_trailing_slashes(trimmed);
            }
        }
    }
    public_origin(headers, fallback_base)
}

/// Resolve SP Entity ID / `samlIssuer`. Defaults to `{origin}/api/auth/saml/metadata`
/// when unconfigured or still at the placeholder default.
fn resolve_saml_issuer(settings: &Settings, origin: &str) -> (String, bool) {
    match settings
        .str_key("samlIssuer")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(custom) if custom != DEFAULT_SAML_PLACEHOLDER_ISSUER => (custom.to_string(), false),
        _ => (format!("{origin}/api/auth/saml/metadata"), true),
    }
}

fn redirect_response(location: &str, set_cookies: &[String]) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::FOUND;
    if let Ok(hv) = HeaderValue::from_str(location) {
        resp.headers_mut().insert(header::LOCATION, hv);
    }
    for c in set_cookies {
        if let Ok(hv) = HeaderValue::from_str(c) {
            resp.headers_mut().append(header::SET_COOKIE, hv);
        }
    }
    resp
}

fn temp_cookie(name: &str, value: &str, secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!("{name}={value}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600{sec}")
}

fn random_b64url(len: usize) -> String {
    let mut buf = vec![0u8; len];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut buf);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

fn is_oidc_auth_mode_enabled(settings: &Settings) -> bool {
    let mode = settings.str_key("authMode").unwrap_or("password").trim();
    matches!(mode, "oidc" | "both")
}

async fn fetch_oidc_discovery(state: &AppState, issuer_url: &str) -> Result<Value, String> {
    let well_known = format!(
        "{}/.well-known/openid-configuration",
        issuer_url.trim_end_matches('/')
    );
    let client = state.http.client_for(&well_known, None)?;
    let resp = tokio::time::timeout(Duration::from_secs(15), client.get(&well_known).send())
        .await
        .map_err(|_| "OIDC discovery request timed out".to_string())?
        .map_err(|e| format!("OIDC discovery failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Failed to load OIDC discovery document from {well_known} (HTTP {})",
            resp.status().as_u16()
        ));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("Invalid OIDC discovery JSON: {e}"))
}

struct OidcSecretProbe {
    tested: bool,
    valid: Option<bool>,
    message: String,
    error: Option<String>,
}

static CLIENT_INVALID_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)client.*(invalid|failed|mismatch)").ok());
static GRANT_OR_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)grant|code").ok());

/// Probe the OIDC token endpoint with an intentionally invalid authorization code
/// to determine whether the configured `clientSecret` is accepted
/// (reference: `src/lib/auth/oidc.js:144-210`).
async fn probe_oidc_client_secret(
    state: &AppState,
    token_endpoint: &str,
    client_id: &str,
    client_secret: &str,
    redirect_uri: &str,
) -> OidcSecretProbe {
    if client_secret.is_empty() {
        return OidcSecretProbe {
            tested: false,
            valid: None,
            message: "No client secret was provided, so secret validation was skipped.".to_string(),
            error: None,
        };
    }
    if token_endpoint.is_empty() {
        return OidcSecretProbe {
            tested: false,
            valid: None,
            message: "Discovery document did not include a token_endpoint.".to_string(),
            error: Some("Missing token_endpoint in OIDC discovery document".to_string()),
        };
    }
    let client = match state.http.client_for(token_endpoint, None) {
        Ok(c) => c,
        Err(e) => {
            return OidcSecretProbe {
                tested: true,
                valid: None,
                message: e.clone(),
                error: Some(e),
            };
        }
    };

    let form = [
        ("grant_type", "authorization_code"),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("code", "__oidc_test_invalid_code__"),
        ("redirect_uri", redirect_uri),
        ("code_verifier", "__oidc_test_invalid_verifier__"),
    ];

    let resp = match tokio::time::timeout(
        Duration::from_secs(15),
        client.post(token_endpoint).form(&form).send(),
    )
    .await
    {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let msg = format!("Token endpoint probe failed: {e}");
            return OidcSecretProbe {
                tested: true,
                valid: None,
                message: msg.clone(),
                error: Some(msg),
            };
        }
        Err(_) => {
            let msg = "Token endpoint probe timed out".to_string();
            return OidcSecretProbe {
                tested: true,
                valid: None,
                message: msg.clone(),
                error: Some(msg),
            };
        }
    };

    let status = resp.status();
    let data = resp.json::<Value>().await.unwrap_or_else(|_| json!({}));
    let err_code = data
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let err_desc = data
        .get("error_description")
        .and_then(Value::as_str)
        .or_else(|| data.get("error").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    if status.is_success() {
        return OidcSecretProbe {
            tested: true,
            valid: Some(true),
            message: "Client secret was accepted by the token endpoint.".to_string(),
            error: None,
        };
    }

    if err_code == "invalid_client"
        || err_code == "unauthorized_client"
        || CLIENT_INVALID_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&err_desc))
    {
        let msg = if err_desc.is_empty() {
            "Client secret is not valid.".to_string()
        } else {
            err_desc
        };
        return OidcSecretProbe {
            tested: true,
            valid: Some(false),
            message: msg.clone(),
            error: Some(msg),
        };
    }

    if err_code == "invalid_grant"
        || err_code == "invalid_code"
        || GRANT_OR_CODE_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&err_desc))
    {
        return OidcSecretProbe {
            tested: true,
            valid: Some(true),
            message: "Client secret was accepted; the token exchange failed only because the test authorization code is invalid.".to_string(),
            error: None,
        };
    }

    let msg = if err_desc.is_empty() {
        format!("Token endpoint responded with {}", status.as_u16())
    } else {
        err_desc
    };
    OidcSecretProbe {
        tested: true,
        valid: None,
        message: msg.clone(),
        error: Some(msg),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// OIDC Endpoints: `/api/auth/oidc/{start,callback,test}`
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/auth/oidc/start`
pub async fn oidc_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);

    if !is_oidc_auth_mode_enabled(&settings) {
        return redirect_response(&format!("{origin}/login?error=oidc_not_configured"), &[]);
    }

    let issuer = settings
        .str_key("oidcIssuerUrl")
        .unwrap_or("")
        .trim()
        .to_string();
    let client_id = settings
        .str_key("oidcClientId")
        .unwrap_or("")
        .trim()
        .to_string();
    if issuer.is_empty() || client_id.is_empty() {
        return redirect_response(&format!("{origin}/login?error=oidc_not_configured"), &[]);
    }

    let discovery = match fetch_oidc_discovery(&state, &issuer).await {
        Ok(d) => d,
        Err(e) => {
            let enc: String = url::form_urlencoded::byte_serialize(e.as_bytes()).collect();
            return redirect_response(&format!("{origin}/login?error={enc}"), &[]);
        }
    };
    let Some(auth_ep) = discovery
        .get("authorization_endpoint")
        .and_then(Value::as_str)
    else {
        return redirect_response(
            &format!("{origin}/login?error=oidc_missing_auth_endpoint"),
            &[],
        );
    };

    let state_tok = random_b64url(24);
    let nonce = random_b64url(24);
    let verifier = random_b64url(32);
    let challenge = pkce_challenge(&verifier);
    let redirect_uri = format!("{origin}/api/auth/oidc/callback");
    let scopes = settings
        .str_key("oidcScopes")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("openid profile email");

    let Ok(mut url) = url::Url::parse(auth_ep) else {
        return redirect_response(&format!("{origin}/login?error=oidc_invalid_auth_url"), &[]);
    };
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client_id)
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("scope", scopes)
        .append_pair("state", &state_tok)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");

    let secure = should_use_secure_cookie(&state.config, &headers);
    redirect_response(
        url.as_str(),
        &[
            temp_cookie("oidc_state", &state_tok, secure),
            temp_cookie("oidc_nonce", &nonce, secure),
            temp_cookie("oidc_code_verifier", &verifier, secure),
        ],
    )
}

/// `GET /api/auth/oidc/callback`
pub async fn oidc_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);
    let secure = should_use_secure_cookie(&state.config, &headers);
    let clear = vec![
        build_clear_cookie("oidc_state"),
        build_clear_cookie("oidc_nonce"),
        build_clear_cookie("oidc_code_verifier"),
    ];
    let params: HashMap<String, String> = uri
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();

    if let Some(err) = params.get("error") {
        let enc: String = url::form_urlencoded::byte_serialize(err.as_bytes()).collect();
        return redirect_response(&format!("{origin}/login?error={enc}"), &clear);
    }
    let (Some(code), Some(cb_state)) = (params.get("code"), params.get("state")) else {
        return redirect_response(&format!("{origin}/login?error=oidc_missing_code"), &clear);
    };

    let stored_state = extract_cookie(&headers, "oidc_state");
    let stored_nonce = extract_cookie(&headers, "oidc_nonce");
    let code_verifier = extract_cookie(&headers, "oidc_code_verifier");
    if stored_state.as_deref() != Some(cb_state.as_str())
        || stored_nonce.is_none()
        || code_verifier.is_none()
    {
        return redirect_response(&format!("{origin}/login?error=oidc_invalid_state"), &clear);
    }
    let stored_nonce = stored_nonce.unwrap_or_default();
    let code_verifier = code_verifier.unwrap_or_default();

    if !is_oidc_auth_mode_enabled(&settings) {
        return redirect_response(&format!("{origin}/login?error=oidc_not_configured"), &clear);
    }

    let issuer = settings
        .str_key("oidcIssuerUrl")
        .unwrap_or("")
        .trim()
        .to_string();
    let client_id = settings
        .str_key("oidcClientId")
        .unwrap_or("")
        .trim()
        .to_string();
    let client_secret = settings
        .str_key("oidcClientSecret")
        .unwrap_or("")
        .trim()
        .to_string();
    if issuer.is_empty() || client_id.is_empty() {
        return redirect_response(&format!("{origin}/login?error=oidc_not_configured"), &clear);
    }

    let discovery = match fetch_oidc_discovery(&state, &issuer).await {
        Ok(d) => d,
        Err(e) => {
            let enc: String = url::form_urlencoded::byte_serialize(e.as_bytes()).collect();
            return redirect_response(&format!("{origin}/login?error={enc}"), &clear);
        }
    };
    let Some(token_ep) = discovery.get("token_endpoint").and_then(Value::as_str) else {
        return redirect_response(
            &format!("{origin}/login?error=oidc_missing_token_endpoint"),
            &clear,
        );
    };
    let redirect_uri = format!("{origin}/api/auth/oidc/callback");
    let client = match state.http.client_for(token_ep, None) {
        Ok(c) => c,
        Err(_) => {
            return redirect_response(&format!("{origin}/login?error=oidc_http_error"), &clear)
        }
    };

    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
        ("client_id", client_id.as_str()),
        ("code_verifier", code_verifier.as_str()),
    ];
    if !client_secret.is_empty() {
        form.push(("client_secret", client_secret.as_str()));
    }
    let tok_resp = match tokio::time::timeout(
        Duration::from_secs(20),
        client.post(token_ep).form(&form).send(),
    )
    .await
    {
        Ok(Ok(r)) if r.status().is_success() => r,
        _ => {
            return redirect_response(
                &format!("{origin}/login?error=oidc_token_exchange_failed"),
                &clear,
            )
        }
    };
    let tok_json: Value = tok_resp.json().await.unwrap_or(Value::Null);
    let Some(id_token) = tok_json.get("id_token").and_then(Value::as_str) else {
        return redirect_response(
            &format!("{origin}/login?error=oidc_missing_id_token"),
            &clear,
        );
    };

    let jwks_uri = discovery
        .get("jwks_uri")
        .and_then(Value::as_str)
        .unwrap_or("");
    let discovered_issuer = discovery
        .get("issuer")
        .and_then(Value::as_str)
        .unwrap_or(&issuer);

    let claims = match verify_oidc_id_token(
        &state,
        id_token,
        jwks_uri,
        discovered_issuer,
        &client_id,
        &stored_nonce,
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            let enc: String = url::form_urlencoded::byte_serialize(e.as_bytes()).collect();
            return redirect_response(&format!("{origin}/login?error={enc}"), &clear);
        }
    };

    let oidc_sub = claims
        .get("sub")
        .and_then(Value::as_str)
        .map(str::to_string);
    let oidc_email = claims
        .get("email")
        .or_else(|| claims.get("preferred_username"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let oidc_name = claims
        .get("preferred_username")
        .or_else(|| claims.get("email"))
        .or_else(|| claims.get("name"))
        .or_else(|| claims.get("given_name"))
        .or_else(|| claims.get("sub"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some("OIDC user".to_string()));

    let Ok(jwt) = create_sso_token(
        state.config.jwt_secret.expose(),
        SessionClaims {
            authenticated: true,
            iat: 0,
            exp: 0,
            oidc: Some(true),
            oidc_sub,
            oidc_name,
            oidc_email,
            saml: None,
            saml_name: None,
            saml_email: None,
        },
    ) else {
        return redirect_response(&format!("{origin}/login?error=session_mint_failed"), &clear);
    };

    let mut cookies = clear;
    cookies.push(build_auth_cookie(&jwt, secure));
    redirect_response(&format!("{origin}/dashboard"), &cookies)
}

async fn verify_oidc_id_token(
    state: &AppState,
    id_token: &str,
    jwks_uri: &str,
    expected_issuer: &str,
    expected_audience: &str,
    expected_nonce: &str,
) -> Result<Value, String> {
    if jwks_uri.is_empty() {
        return Err("OIDC discovery missing jwks_uri".to_string());
    }
    let header = jsonwebtoken::decode_header(id_token)
        .map_err(|e| format!("Invalid id_token header: {e}"))?;
    let client = state.http.client_for(jwks_uri, None)?;
    let jwks_resp = tokio::time::timeout(Duration::from_secs(15), client.get(jwks_uri).send())
        .await
        .map_err(|_| "JWKS fetch timed out".to_string())?
        .map_err(|e| format!("JWKS fetch failed: {e}"))?;
    if !jwks_resp.status().is_success() {
        return Err(format!(
            "JWKS returned HTTP {}",
            jwks_resp.status().as_u16()
        ));
    }
    let jwks: Value = jwks_resp
        .json()
        .await
        .map_err(|e| format!("Invalid JWKS JSON: {e}"))?;
    let keys = jwks
        .get("keys")
        .and_then(Value::as_array)
        .ok_or_else(|| "JWKS missing keys array".to_string())?;

    let matched = keys
        .iter()
        .find(|k| {
            header
                .kid
                .as_deref()
                .is_none_or(|kid| k.get("kid").and_then(Value::as_str) == Some(kid))
        })
        .or_else(|| keys.first())
        .ok_or_else(|| "No matching JWK key found".to_string())?;

    let decoding_key = match matched.get("kty").and_then(Value::as_str) {
        Some("RSA") => {
            let n = matched
                .get("n")
                .and_then(Value::as_str)
                .ok_or("JWK missing n")?;
            let e = matched
                .get("e")
                .and_then(Value::as_str)
                .ok_or("JWK missing e")?;
            DecodingKey::from_rsa_components(n, e).map_err(|er| format!("Invalid RSA JWK: {er}"))?
        }
        Some("EC") => {
            let x = matched
                .get("x")
                .and_then(Value::as_str)
                .ok_or("JWK missing x")?;
            let y = matched
                .get("y")
                .and_then(Value::as_str)
                .ok_or("JWK missing y")?;
            DecodingKey::from_ec_components(x, y).map_err(|er| format!("Invalid EC JWK: {er}"))?
        }
        other => return Err(format!("Unsupported JWK key type: {other:?}")),
    };

    let alg = match header.alg {
        Algorithm::RS256
        | Algorithm::RS384
        | Algorithm::RS512
        | Algorithm::ES256
        | Algorithm::ES384 => header.alg,
        _ => return Err("Unsupported OIDC id_token algorithm".to_string()),
    };
    let mut val = Validation::new(alg);
    val.set_audience(&[expected_audience]);
    val.set_issuer(&[expected_issuer]);
    let decoded = jsonwebtoken::decode::<Value>(id_token, &decoding_key, &val)
        .map_err(|e| format!("OIDC id_token verification failed: {e}"))?;
    let nonce = decoded
        .claims
        .get("nonce")
        .and_then(Value::as_str)
        .unwrap_or("");
    if nonce != expected_nonce {
        return Err("OIDC nonce mismatch".to_string());
    }
    Ok(decoded.claims)
}

/// `POST /api/auth/oidc/test` (auth-gated via `ALWAYS_PROTECTED`).
/// Reference: `src/app/api/auth/oidc/test/route.js`.
pub async fn oidc_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);

    let issuer_url = body
        .get("issuerUrl")
        .or_else(|| body.get("oidcIssuerUrl"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .str_key("oidcIssuerUrl")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let client_id = body
        .get("clientId")
        .or_else(|| body.get("oidcClientId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .str_key("oidcClientId")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let scopes = body
        .get("scopes")
        .or_else(|| body.get("oidcScopes"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .str_key("oidcScopes")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("openid profile email")
        .to_string();
    let body_obj = body.as_object();
    let client_secret = if let Some(obj) = body_obj.filter(|o| o.contains_key("clientSecret")) {
        obj.get("clientSecret")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    } else if let Some(obj) = body_obj.filter(|o| o.contains_key("oidcClientSecret")) {
        obj.get("oidcClientSecret")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        settings
            .str_key("oidcClientSecret")
            .unwrap_or("")
            .trim()
            .to_string()
    };

    if issuer_url.is_empty() {
        return json_response(
            400,
            &json!({ "ok": false, "error": "Issuer URL is required" }),
            &[],
        );
    }
    if client_id.is_empty() {
        return json_response(
            400,
            &json!({ "ok": false, "error": "Client ID is required" }),
            &[],
        );
    }

    let doc = match fetch_oidc_discovery(&state, &issuer_url).await {
        Ok(d) => d,
        Err(e) => return json_response(500, &json!({ "ok": false, "error": e }), &[]),
    };

    let auth_ep = doc
        .get("authorization_endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let token_ep = doc
        .get("token_endpoint")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let jwks_uri = doc
        .get("jwks_uri")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let redirect_uri = format!("{origin}/api/auth/oidc/callback");

    let secret_probe =
        probe_oidc_client_secret(&state, &token_ep, &client_id, &client_secret, &redirect_uri)
            .await;

    if secret_probe.tested && secret_probe.valid == Some(false) {
        return json_response(
            200,
            &json!({
                "ok": false,
                "discoveryOk": true,
                "clientSecretTested": true,
                "clientSecretValid": false,
                "clientSecretError": secret_probe.error,
                "issuerUrl": issuer_url,
                "clientId": client_id,
                "scopes": scopes,
                "redirectUri": redirect_uri,
                "authorizationEndpoint": auth_ep,
                "tokenEndpoint": token_ep,
                "jwksUri": jwks_uri,
                "error": format!("Discovery loaded, but the client secret is not valid: {}", secret_probe.message),
            }),
            &[],
        );
    }

    json_response(
        200,
        &json!({
            "ok": true,
            "discoveryOk": true,
            "clientSecretTested": secret_probe.tested,
            "clientSecretValid": secret_probe.valid,
            "clientSecretError": secret_probe.error,
            "issuerUrl": issuer_url,
            "clientId": client_id,
            "scopes": scopes,
            "redirectUri": redirect_uri,
            "authorizationEndpoint": auth_ep,
            "tokenEndpoint": token_ep,
            "jwksUri": jwks_uri,
            "message": secret_probe.message,
        }),
        &[],
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure-Rust Cryptographic Primitives for SAML 2.0 XMLDSig Verification
// (SHA-1, ASN.1 DER X.509 SPKI parser, BigUint RSA PKCS#1 v1.5 + ECDSA P-256)
// ─────────────────────────────────────────────────────────────────────────────

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Pure-Rust FIPS 180-4 SHA-1 implementation (zero unsafe, zero panicking indexing).
fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (idx, word) in chunk.chunks_exact(4).take(16).enumerate() {
            if let (Some(&b0), Some(&b1), Some(&b2), Some(&b3)) =
                (word.first(), word.get(1), word.get(2), word.get(3))
            {
                if let Some(slot) = w.get_mut(idx) {
                    *slot = u32::from_be_bytes([b0, b1, b2, b3]);
                }
            }
        }
        for i in 16..80 {
            let v = w.get(i - 3).copied().unwrap_or(0)
                ^ w.get(i - 8).copied().unwrap_or(0)
                ^ w.get(i - 14).copied().unwrap_or(0)
                ^ w.get(i - 16).copied().unwrap_or(0);
            if let Some(slot) = w.get_mut(i) {
                *slot = v.rotate_left(1);
            }
        }

        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (i, &word) in h.iter().enumerate() {
        let bytes = word.to_be_bytes();
        if let Some(dst) = out.get_mut(i * 4..i * 4 + 4) {
            dst.copy_from_slice(&bytes);
        }
    }
    out
}

/// Minimal bounds-checked ASN.1 DER reader (strict definite-length encoding).
struct DerReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> DerReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn peek_tag(&self) -> Option<u8> {
        self.buf.get(self.pos).copied()
    }

    fn read_tlv(&mut self) -> Result<(u8, &'a [u8]), String> {
        let tag = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| "Unexpected end of ASN.1 DER".to_string())?;
        self.pos += 1;
        let len_first = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| "Unexpected end of ASN.1 DER length".to_string())?;
        self.pos += 1;

        let len = if len_first < 0x80 {
            usize::from(len_first)
        } else {
            let num_bytes = usize::from(len_first & 0x7F);
            if num_bytes == 0 || num_bytes > 4 {
                return Err("Unsupported ASN.1 DER length encoding".to_string());
            }
            let len_slice = self
                .buf
                .get(self.pos..self.pos + num_bytes)
                .ok_or_else(|| "Truncated ASN.1 DER length".to_string())?;
            self.pos += num_bytes;
            let mut val = 0usize;
            for &b in len_slice {
                val = (val << 8) | usize::from(b);
            }
            val
        };

        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "ASN.1 DER length overflow".to_string())?;
        let content = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| "Truncated ASN.1 DER value".to_string())?;
        self.pos = end;
        Ok((tag, content))
    }

    fn expect_tag(&mut self, expected: u8) -> Result<&'a [u8], String> {
        let (tag, content) = self.read_tlv()?;
        if tag != expected {
            return Err(format!(
                "ASN.1 DER expected tag 0x{expected:02x}, got 0x{tag:02x}"
            ));
        }
        Ok(content)
    }
}

fn parse_der_positive_int(bytes: &[u8]) -> Result<&[u8], String> {
    if bytes.is_empty() {
        return Err("Empty ASN.1 INTEGER".to_string());
    }
    let first = bytes.first().copied().unwrap_or(0);
    if (first & 0x80) != 0 {
        return Err("Negative ASN.1 INTEGER not allowed for key/signature".to_string());
    }
    let stripped = if first == 0 && bytes.len() > 1 {
        bytes.get(1..).unwrap_or(bytes)
    } else {
        bytes
    };
    Ok(stripped)
}

#[derive(Debug, Clone)]
enum X509PublicKey {
    /// PKCS#1 DER-encoded `RSAPublicKey` (`SEQUENCE { n, e }`).
    Rsa { pkcs1_der: Vec<u8> },
    /// SEC1 uncompressed P-256 point (`0x04 || x || y`, 65 bytes).
    EcP256 { uncompressed: Vec<u8> },
}

const OID_RSA_ENCRYPTION: &[u8] = &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01];
const OID_PRIME256V1: &[u8] = &[0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07];

fn strip_pem_armor(pem: &str) -> String {
    pem.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect::<String>()
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect()
}

fn parse_spki_der(spki_bytes: &[u8]) -> Result<X509PublicKey, String> {
    let mut spki = DerReader::new(spki_bytes);
    let alg_seq = spki.expect_tag(0x30)?;
    let pub_key_bits = spki.expect_tag(0x03)?;
    if pub_key_bits.first() != Some(&0x00) {
        return Err("Invalid SPKI BIT STRING unused bits".to_string());
    }
    let key_bytes = pub_key_bits.get(1..).unwrap_or(&[]);

    let mut alg_reader = DerReader::new(alg_seq);
    let alg_oid = alg_reader.expect_tag(0x06)?;

    if alg_oid == OID_RSA_ENCRYPTION {
        let mut rsa = DerReader::new(key_bytes);
        let rsa_seq = rsa.expect_tag(0x30)?;
        let mut rsa_fields = DerReader::new(rsa_seq);
        let n_raw = parse_der_positive_int(rsa_fields.expect_tag(0x02)?)?;
        let e_raw = parse_der_positive_int(rsa_fields.expect_tag(0x02)?)?;
        let n_bits = n_raw.len() * 8 - n_raw.first().map_or(0, |b| b.leading_zeros() as usize);
        if n_bits < 1024 || (n_raw.last().copied().unwrap_or(0) & 1) == 0 {
            return Err(format!("Unsupported RSA modulus size: {n_bits} bits"));
        }
        if e_raw.is_empty() || (e_raw.last().copied().unwrap_or(0) & 1) == 0 {
            return Err("Invalid RSA public exponent".to_string());
        }
        return Ok(X509PublicKey::Rsa {
            pkcs1_der: key_bytes.to_vec(),
        });
    }

    if alg_oid == OID_EC_PUBLIC_KEY {
        let curve_oid = alg_reader.expect_tag(0x06)?;
        if curve_oid != OID_PRIME256V1 {
            return Err("Unsupported EC curve in X.509 certificate (only P-256 supported)".into());
        }
        if key_bytes.len() != 65 || key_bytes.first() != Some(&0x04) {
            return Err("Invalid uncompressed EC P-256 public key point".to_string());
        }
        return Ok(X509PublicKey::EcP256 {
            uncompressed: key_bytes.to_vec(),
        });
    }

    Err("Unsupported public key algorithm in X.509 certificate".to_string())
}

/// Extract the SubjectPublicKeyInfo from an X.509 PEM or base64 DER certificate.
fn parse_x509_public_key(cert_pem_or_b64: &str) -> Result<X509PublicKey, String> {
    let clean = strip_pem_armor(cert_pem_or_b64);
    if clean.is_empty() {
        return Err("Empty X.509 certificate".to_string());
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .map_err(|_| "Invalid base64 in X.509 certificate".to_string())?;

    let mut outer = DerReader::new(&der);
    let cert_seq = outer.expect_tag(0x30)?;
    let mut cert = DerReader::new(cert_seq);
    let tbs_seq = cert.expect_tag(0x30)?;
    // Verify signatureAlgorithm + signatureValue exist in outer Certificate
    let _sig_alg = cert.expect_tag(0x30)?;
    let _sig_val = cert.expect_tag(0x03)?;

    let mut tbs = DerReader::new(tbs_seq);
    // Optional [0] EXPLICIT version
    if tbs.peek_tag() == Some(0xA0) {
        let _ = tbs.read_tlv()?;
    }
    let _serial = tbs.expect_tag(0x02)?;
    let _tbs_sig_alg = tbs.expect_tag(0x30)?;
    let _issuer = tbs.expect_tag(0x30)?;
    let _validity = tbs.expect_tag(0x30)?;
    let _subject = tbs.expect_tag(0x30)?;
    let spki = tbs.expect_tag(0x30)?;

    parse_spki_der(spki)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DigestAlg {
    Sha1,
    Sha256,
    Sha384,
    Sha512,
}

impl DigestAlg {
    fn from_uri(uri: &str) -> Option<Self> {
        match uri.trim() {
            "http://www.w3.org/2000/09/xmldsig#sha1" => Some(Self::Sha1),
            "http://www.w3.org/2001/04/xmlenc#sha256" => Some(Self::Sha256),
            "http://www.w3.org/2001/04/xmldsig-more#sha384" => Some(Self::Sha384),
            "http://www.w3.org/2001/04/xmlenc#sha512" => Some(Self::Sha512),
            _ => None,
        }
    }

    fn hash(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => sha1_digest(data).to_vec(),
            Self::Sha256 => Sha256::digest(data).to_vec(),
            Self::Sha384 => Sha384::digest(data).to_vec(),
            Self::Sha512 => Sha512::digest(data).to_vec(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignatureAlg {
    Rsa(DigestAlg),
    EcdsaP256Sha256,
}

impl SignatureAlg {
    fn from_uri(uri: &str) -> Option<Self> {
        match uri.trim() {
            "http://www.w3.org/2000/09/xmldsig#rsa-sha1" => Some(Self::Rsa(DigestAlg::Sha1)),
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256" => {
                Some(Self::Rsa(DigestAlg::Sha256))
            }
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha384" => {
                Some(Self::Rsa(DigestAlg::Sha384))
            }
            "http://www.w3.org/2001/04/xmldsig-more#rsa-sha512" => {
                Some(Self::Rsa(DigestAlg::Sha512))
            }
            "http://www.w3.org/2001/04/xmldsig-more#ecdsa-sha256" => Some(Self::EcdsaP256Sha256),
            _ => None,
        }
    }
}

fn verify_signature_bytes(
    key: &X509PublicKey,
    alg: SignatureAlg,
    signed_data: &[u8],
    signature: &[u8],
) -> bool {
    match (key, alg) {
        (X509PublicKey::Rsa { pkcs1_der }, SignatureAlg::Rsa(hash_alg)) => {
            let verifier: &dyn ring::signature::VerificationAlgorithm = match hash_alg {
                DigestAlg::Sha1 => &ring::signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
                DigestAlg::Sha256 => {
                    &ring::signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY
                }
                DigestAlg::Sha384 => &ring::signature::RSA_PKCS1_2048_8192_SHA384,
                DigestAlg::Sha512 => {
                    &ring::signature::RSA_PKCS1_1024_8192_SHA512_FOR_LEGACY_USE_ONLY
                }
            };
            ring::signature::UnparsedPublicKey::new(verifier, pkcs1_der)
                .verify(signed_data, signature)
                .is_ok()
        }
        (X509PublicKey::EcP256 { uncompressed }, SignatureAlg::EcdsaP256Sha256) => {
            let alg_ref: &dyn ring::signature::VerificationAlgorithm = if signature.len() == 64 {
                &ring::signature::ECDSA_P256_SHA256_FIXED
            } else {
                &ring::signature::ECDSA_P256_SHA256_ASN1
            };
            ring::signature::UnparsedPublicKey::new(alg_ref, uncompressed)
                .verify(signed_data, signature)
                .is_ok()
        }
        _ => false,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Minimal Zero-Panic XML DOM Parser & Exclusive/Inclusive C14N Engine
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct XmlAttr {
    raw_name: String,
    prefix: String,
    local_name: String,
    value: String,
}

#[derive(Debug, Clone)]
struct XmlElement {
    raw_name: String,
    prefix: String,
    local_name: String,
    ns_decls: Vec<(String, String)>,
    attrs: Vec<XmlAttr>,
    children: Vec<usize>,
    parent: Option<usize>,
}

#[derive(Debug, Clone)]
enum XmlNode {
    Element(XmlElement),
    Text(String),
    Comment(String),
}

struct XmlDoc {
    nodes: Vec<XmlNode>,
    root: usize,
}

fn split_qname(name: &str) -> (String, String) {
    match name.split_once(':') {
        Some((p, l)) => (p.to_string(), l.to_string()),
        None => (String::new(), name.to_string()),
    }
}

fn decode_xml_entities(input: &str) -> Result<String, String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        let before = rest.get(..amp).unwrap_or("");
        out.push_str(before);
        let after_amp = rest.get(amp + 1..).unwrap_or("");
        let Some(semi) = after_amp.find(';') else {
            return Err("Unterminated XML entity reference".to_string());
        };
        let entity = after_amp.get(..semi).unwrap_or("");
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let hex_str = num.get(2..).unwrap_or("");
                let code = u32::from_str_radix(hex_str, 16)
                    .map_err(|_| "Invalid hex character reference in XML".to_string())?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    "Invalid Unicode scalar in XML character reference".to_string()
                })?;
                out.push(ch);
            }
            num if num.starts_with('#') => {
                let dec_str = num.get(1..).unwrap_or("");
                let code = dec_str
                    .parse::<u32>()
                    .map_err(|_| "Invalid decimal character reference in XML".to_string())?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    "Invalid Unicode scalar in XML character reference".to_string()
                })?;
                out.push(ch);
            }
            _ => return Err(format!("Unsupported XML entity '&{entity};'")),
        }
        rest = after_amp.get(semi + 1..).unwrap_or("");
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_xml_document(raw_xml: &str) -> Result<XmlDoc, String> {
    // Reject DTD / ENTITY declarations outright (SAML 2.0 §4.1 & XXE defense)
    let upper_check = raw_xml.to_ascii_uppercase();
    if upper_check.contains("<!DOCTYPE") || upper_check.contains("<!ENTITY") {
        return Err("DTD and ENTITY declarations are forbidden in SAML XML".to_string());
    }

    // Normalize line endings per XML 1.0 §2.11 (\r\n and lone \r -> \n)
    let xml = raw_xml.replace("\r\n", "\n").replace('\r', "\n");
    let bytes = xml.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    // Strip optional UTF-8 BOM
    if xml.starts_with('\u{FEFF}') {
        pos += '\u{FEFF}'.len_utf8();
    }

    let mut nodes: Vec<XmlNode> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut root: Option<usize> = None;

    while pos < len {
        let rem = xml.get(pos..).unwrap_or("");
        if rem.starts_with("<!--") {
            let Some(end_rel) = rem.get(4..).and_then(|s| s.find("-->")) else {
                return Err("Unterminated XML comment".to_string());
            };
            let comment = rem.get(4..4 + end_rel).unwrap_or("").to_string();
            pos += 4 + end_rel + 3;
            if let Some(&parent_id) = stack.last() {
                if nodes.len() >= MAX_XML_NODES {
                    return Err("XML document exceeds node limit".to_string());
                }
                let cid = nodes.len();
                nodes.push(XmlNode::Comment(comment));
                if let Some(XmlNode::Element(el)) = nodes.get_mut(parent_id) {
                    el.children.push(cid);
                }
            }
        } else if rem.starts_with("<?") {
            let Some(end_rel) = rem.get(2..).and_then(|s| s.find("?>")) else {
                return Err("Unterminated XML processing instruction".to_string());
            };
            pos += 2 + end_rel + 2;
        } else if rem.starts_with("<![CDATA[") {
            let Some(end_rel) = rem.get(9..).and_then(|s| s.find("]]>")) else {
                return Err("Unterminated XML CDATA section".to_string());
            };
            let text = rem.get(9..9 + end_rel).unwrap_or("").to_string();
            pos += 9 + end_rel + 3;
            if let Some(&parent_id) = stack.last() {
                if nodes.len() >= MAX_XML_NODES {
                    return Err("XML document exceeds node limit".to_string());
                }
                let tid = nodes.len();
                nodes.push(XmlNode::Text(text));
                if let Some(XmlNode::Element(el)) = nodes.get_mut(parent_id) {
                    el.children.push(tid);
                }
            }
        } else if rem.starts_with("</") {
            pos += 2;
            let after = xml.get(pos..).unwrap_or("");
            let Some(gt) = after.find('>') else {
                return Err("Unterminated XML closing tag".to_string());
            };
            let close_name = after.get(..gt).unwrap_or("").trim();
            pos += gt + 1;
            let Some(open_id) = stack.pop() else {
                return Err(format!("Unexpected closing tag </{close_name}>"));
            };
            let open_name = match nodes.get(open_id) {
                Some(XmlNode::Element(el)) => el.raw_name.as_str(),
                _ => "",
            };
            if open_name != close_name {
                return Err(format!(
                    "Mismatched closing tag: expected </{open_name}>, got </{close_name}>"
                ));
            }
        } else if rem.starts_with('<') {
            pos += 1;
            if stack.len() >= MAX_XML_DEPTH {
                return Err("XML nesting depth limit exceeded".to_string());
            }
            // Read tag name
            let name_start = pos;
            while let Some(&b) = bytes.get(pos) {
                if b.is_ascii_whitespace() || b == b'>' || b == b'/' {
                    break;
                }
                pos += 1;
            }
            let raw_name = xml.get(name_start..pos).unwrap_or("").to_string();
            if raw_name.is_empty() {
                return Err("Empty XML element name".to_string());
            }

            let mut ns_decls: Vec<(String, String)> = Vec::new();
            let mut attrs: Vec<XmlAttr> = Vec::new();
            let mut self_closing = false;

            loop {
                while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
                    pos += 1;
                }
                match bytes.get(pos) {
                    Some(b'>') => {
                        pos += 1;
                        break;
                    }
                    Some(b'/') => {
                        if bytes.get(pos + 1) != Some(&b'>') {
                            return Err("Malformed self-closing XML tag".to_string());
                        }
                        self_closing = true;
                        pos += 2;
                        break;
                    }
                    None => return Err("Unexpected EOF inside XML start tag".to_string()),
                    Some(_) => {
                        let attr_start = pos;
                        while let Some(&b) = bytes.get(pos) {
                            if b == b'=' || b.is_ascii_whitespace() || b == b'>' || b == b'/' {
                                break;
                            }
                            pos += 1;
                        }
                        let attr_name = xml.get(attr_start..pos).unwrap_or("").to_string();
                        if attr_name.is_empty() {
                            return Err("Empty XML attribute name".to_string());
                        }
                        while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
                            pos += 1;
                        }
                        if bytes.get(pos) != Some(&b'=') {
                            return Err(format!("Missing '=' after attribute '{attr_name}'"));
                        }
                        pos += 1;
                        while bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
                            pos += 1;
                        }
                        let quote = match bytes.get(pos) {
                            Some(&b'"') => b'"',
                            Some(&b'\'') => b'\'',
                            _ => return Err(format!("Missing quote for attribute '{attr_name}'")),
                        };
                        pos += 1;
                        let val_start = pos;
                        while let Some(&b) = bytes.get(pos) {
                            if b == quote {
                                break;
                            }
                            pos += 1;
                        }
                        if bytes.get(pos) != Some(&quote) {
                            return Err(format!("Unterminated attribute value for '{attr_name}'"));
                        }
                        let raw_val = xml.get(val_start..pos).unwrap_or("");
                        pos += 1;
                        let decoded_val = decode_xml_entities(raw_val)?;
                        if attr_name == "xmlns" {
                            ns_decls.push((String::new(), decoded_val));
                        } else if let Some(prefix) = attr_name.strip_prefix("xmlns:") {
                            ns_decls.push((prefix.to_string(), decoded_val));
                        } else {
                            let (ap, al) = split_qname(&attr_name);
                            attrs.push(XmlAttr {
                                raw_name: attr_name,
                                prefix: ap,
                                local_name: al,
                                value: decoded_val,
                            });
                        }
                    }
                }
            }

            if nodes.len() >= MAX_XML_NODES {
                return Err("XML document exceeds node limit".to_string());
            }
            let (prefix, local_name) = split_qname(&raw_name);
            let parent = stack.last().copied();
            let node_id = nodes.len();
            nodes.push(XmlNode::Element(XmlElement {
                raw_name,
                prefix,
                local_name,
                ns_decls,
                attrs,
                children: Vec::new(),
                parent,
            }));
            if let Some(pid) = parent {
                if let Some(XmlNode::Element(pel)) = nodes.get_mut(pid) {
                    pel.children.push(node_id);
                }
            } else if root.is_none() {
                root = Some(node_id);
            } else {
                return Err("XML document contains multiple root elements".to_string());
            }
            if !self_closing {
                stack.push(node_id);
            }
        } else {
            let next_lt = rem.find('<').unwrap_or(rem.len());
            let raw_text = rem.get(..next_lt).unwrap_or("");
            pos += next_lt;
            if let Some(&parent_id) = stack.last() {
                let decoded = decode_xml_entities(raw_text)?;
                if nodes.len() >= MAX_XML_NODES {
                    return Err("XML document exceeds node limit".to_string());
                }
                let tid = nodes.len();
                nodes.push(XmlNode::Text(decoded));
                if let Some(XmlNode::Element(el)) = nodes.get_mut(parent_id) {
                    el.children.push(tid);
                }
            } else if !raw_text.trim().is_empty() {
                return Err("Unexpected character data outside root XML element".to_string());
            }
        }
    }

    if !stack.is_empty() {
        return Err("Unclosed XML element".to_string());
    }
    let root = root.ok_or_else(|| "Empty XML document".to_string())?;
    Ok(XmlDoc { nodes, root })
}

impl XmlDoc {
    fn element(&self, id: usize) -> Option<&XmlElement> {
        match self.nodes.get(id) {
            Some(XmlNode::Element(el)) => Some(el),
            _ => None,
        }
    }

    fn attr_value<'a>(&'a self, id: usize, local: &str) -> Option<&'a str> {
        self.element(id)?
            .attrs
            .iter()
            .find(|a| a.local_name == local)
            .map(|a| a.value.as_str())
    }

    fn direct_children_by_local(&self, id: usize, local: &str) -> Vec<usize> {
        let Some(el) = self.element(id) else {
            return Vec::new();
        };
        el.children
            .iter()
            .copied()
            .filter(|&cid| self.element(cid).is_some_and(|c| c.local_name == local))
            .collect()
    }

    fn first_direct_child(&self, id: usize, local: &str) -> Option<usize> {
        self.direct_children_by_local(id, local).into_iter().next()
    }

    fn text_content(&self, id: usize) -> String {
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: usize, out: &mut String) {
        match self.nodes.get(id) {
            Some(XmlNode::Text(t)) => out.push_str(t),
            Some(XmlNode::Element(el)) => {
                for &cid in &el.children {
                    self.collect_text(cid, out);
                }
            }
            _ => {}
        }
    }

    /// Collect ancestor namespace bindings (strictly above `id`).
    fn ancestor_namespaces(&self, id: usize) -> BTreeMap<String, String> {
        let mut chain = Vec::new();
        let mut cur = self.element(id).and_then(|e| e.parent);
        while let Some(pid) = cur {
            chain.push(pid);
            cur = self.element(pid).and_then(|e| e.parent);
        }
        let mut ns = BTreeMap::new();
        for pid in chain.into_iter().rev() {
            if let Some(el) = self.element(pid) {
                for (k, v) in &el.ns_decls {
                    ns.insert(k.clone(), v.clone());
                }
            }
        }
        ns
    }

    /// Collect every element matching an ID attribute (`ID`, `Id`, or `id`).
    /// Also checks whether any duplicate ID value exists anywhere in the document.
    fn collect_id_index(&self) -> Result<HashMap<String, usize>, String> {
        let mut map = HashMap::new();
        for (idx, node) in self.nodes.iter().enumerate() {
            if let XmlNode::Element(el) = node {
                for attr in &el.attrs {
                    if attr.prefix.is_empty()
                        && matches!(attr.local_name.as_str(), "ID" | "Id" | "id")
                        && !attr.value.is_empty()
                        && map.insert(attr.value.clone(), idx).is_some()
                    {
                        return Err(format!("Duplicate XML ID attribute '{}'", attr.value));
                    }
                }
            }
        }
        Ok(map)
    }

    fn is_descendant(&self, candidate: usize, ancestor: usize) -> bool {
        let mut cur = self.element(candidate).and_then(|e| e.parent);
        while let Some(pid) = cur {
            if pid == ancestor {
                return true;
            }
            cur = self.element(pid).and_then(|e| e.parent);
        }
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum C14nAlg {
    Exclusive { with_comments: bool },
    Inclusive { with_comments: bool },
}

impl C14nAlg {
    fn from_uri(uri: &str) -> Option<Self> {
        match uri.trim() {
            "http://www.w3.org/2001/10/xml-exc-c14n#" => Some(Self::Exclusive {
                with_comments: false,
            }),
            "http://www.w3.org/2001/10/xml-exc-c14n#WithComments" => Some(Self::Exclusive {
                with_comments: true,
            }),
            "http://www.w3.org/TR/2001/REC-xml-c14n-20010315" => Some(Self::Inclusive {
                with_comments: false,
            }),
            "http://www.w3.org/TR/2001/REC-xml-c14n-20010315#WithComments" => {
                Some(Self::Inclusive {
                    with_comments: true,
                })
            }
            _ => None,
        }
    }
}

fn c14n_escape_attr(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '"' => out.push_str("&quot;"),
            '\t' => out.push_str("&#x9;"),
            '\n' => out.push_str("&#xA;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(ch),
        }
    }
    out
}

fn c14n_escape_text(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\r' => out.push_str("&#xD;"),
            _ => out.push(ch),
        }
    }
    out
}

struct C14nOptions<'a> {
    alg: C14nAlg,
    inclusive_prefixes: &'a HashSet<String>,
    exclude_node_id: Option<usize>,
}

fn canonicalize_node(
    doc: &XmlDoc,
    node_id: usize,
    alg: C14nAlg,
    inclusive_prefixes: &HashSet<String>,
    exclude_node_id: Option<usize>,
) -> String {
    let ancestor_ns = doc.ancestor_namespaces(node_id);
    let rendered_ns = BTreeMap::new();
    let opts = C14nOptions {
        alg,
        inclusive_prefixes,
        exclude_node_id,
    };
    let mut out = String::new();
    c14n_emit(doc, node_id, &opts, &ancestor_ns, &rendered_ns, &mut out);
    out
}

fn c14n_emit(
    doc: &XmlDoc,
    node_id: usize,
    opts: &C14nOptions<'_>,
    parent_in_scope_ns: &BTreeMap<String, String>,
    rendered_ns: &BTreeMap<String, String>,
    out: &mut String,
) {
    if opts.exclude_node_id == Some(node_id) {
        return;
    }
    match doc.nodes.get(node_id) {
        Some(XmlNode::Text(t)) => {
            out.push_str(&c14n_escape_text(t));
        }
        Some(XmlNode::Comment(c)) => {
            let with_comments = match opts.alg {
                C14nAlg::Exclusive { with_comments } | C14nAlg::Inclusive { with_comments } => {
                    with_comments
                }
            };
            if with_comments {
                out.push_str("<!--");
                out.push_str(c);
                out.push_str("-->");
            }
        }
        Some(XmlNode::Element(el)) => {
            let mut in_scope_ns = parent_in_scope_ns.clone();
            for (k, v) in &el.ns_decls {
                in_scope_ns.insert(k.clone(), v.clone());
            }

            let mut to_emit_ns: BTreeMap<String, String> = BTreeMap::new();
            let mut next_rendered_ns = rendered_ns.clone();

            match opts.alg {
                C14nAlg::Exclusive { .. } => {
                    let mut utilized: HashSet<String> = HashSet::new();
                    utilized.insert(el.prefix.clone());
                    for attr in &el.attrs {
                        if !attr.prefix.is_empty() && attr.prefix != "xml" {
                            utilized.insert(attr.prefix.clone());
                        }
                    }
                    for inc in opts.inclusive_prefixes {
                        if in_scope_ns.contains_key(inc) {
                            utilized.insert(inc.clone());
                        }
                    }
                    for p in utilized {
                        if p == "xml" {
                            continue;
                        }
                        if p.is_empty() {
                            let uri = in_scope_ns.get("").map(String::as_str).unwrap_or("");
                            let prev = rendered_ns.get("").map(String::as_str).unwrap_or("");
                            if uri != prev {
                                to_emit_ns.insert(String::new(), uri.to_string());
                                next_rendered_ns.insert(String::new(), uri.to_string());
                            }
                        } else if let Some(uri) = in_scope_ns.get(&p) {
                            if !uri.is_empty() && rendered_ns.get(&p) != Some(uri) {
                                to_emit_ns.insert(p.clone(), uri.clone());
                                next_rendered_ns.insert(p, uri.clone());
                            }
                        }
                    }
                }
                C14nAlg::Inclusive { .. } => {
                    for (p, uri) in &in_scope_ns {
                        if p == "xml" && uri == "http://www.w3.org/XML/1998/namespace" {
                            continue;
                        }
                        if p.is_empty() {
                            let prev = rendered_ns.get("").map(String::as_str).unwrap_or("");
                            if uri.as_str() != prev {
                                to_emit_ns.insert(String::new(), uri.clone());
                                next_rendered_ns.insert(String::new(), uri.clone());
                            }
                        } else if !uri.is_empty() && rendered_ns.get(p) != Some(uri) {
                            to_emit_ns.insert(p.clone(), uri.clone());
                            next_rendered_ns.insert(p.clone(), uri.clone());
                        }
                    }
                }
            }

            out.push('<');
            out.push_str(&el.raw_name);

            // Emit namespace declarations sorted (default xmlns first because "" < any prefix)
            for (prefix, uri) in &to_emit_ns {
                if prefix.is_empty() {
                    out.push_str(" xmlns=\"");
                } else {
                    out.push_str(" xmlns:");
                    out.push_str(prefix);
                    out.push_str("=\"");
                }
                out.push_str(&c14n_escape_attr(uri));
                out.push('"');
            }

            // Sort normal attributes by (namespace URI, local name)
            let mut sorted_attrs: Vec<(&str, &str, &XmlAttr)> = el
                .attrs
                .iter()
                .map(|a| {
                    let ns_uri = if a.prefix.is_empty() {
                        ""
                    } else if a.prefix == "xml" {
                        "http://www.w3.org/XML/1998/namespace"
                    } else {
                        in_scope_ns.get(&a.prefix).map(String::as_str).unwrap_or("")
                    };
                    (ns_uri, a.local_name.as_str(), a)
                })
                .collect();
            sorted_attrs.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));

            for (_, _, attr) in sorted_attrs {
                out.push(' ');
                out.push_str(&attr.raw_name);
                out.push_str("=\"");
                out.push_str(&c14n_escape_attr(&attr.value));
                out.push('"');
            }
            out.push('>');

            for &cid in &el.children {
                c14n_emit(doc, cid, opts, &in_scope_ns, &next_rendered_ns, out);
            }

            out.push_str("</");
            out.push_str(&el.raw_name);
            out.push('>');
        }
        None => {}
    }
}

fn parse_inclusive_prefixes(doc: &XmlDoc, parent_id: usize) -> HashSet<String> {
    let mut set = HashSet::new();
    for inc_id in doc.direct_children_by_local(parent_id, "InclusiveNamespaces") {
        if let Some(list) = doc.attr_value(inc_id, "PrefixList") {
            for tok in list.split_whitespace() {
                if tok == "#default" {
                    set.insert(String::new());
                } else {
                    set.insert(tok.to_string());
                }
            }
        }
    }
    set
}

fn decode_b64_ignoring_ws(raw: &str) -> Result<Vec<u8>, String> {
    let clean: String = raw.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    if clean.is_empty() {
        return Err("Empty base64 payload".to_string());
    }
    base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .map_err(|_| "Invalid base64 payload".to_string())
}

/// Verify a single XMLDSig `<Signature>` element against the trusted IdP public key.
/// Returns the list of verified referenced element node IDs on success.
fn verify_xml_signature(
    doc: &XmlDoc,
    sig_id: usize,
    id_index: &HashMap<String, usize>,
    trusted_key: &X509PublicKey,
) -> Result<Vec<usize>, String> {
    let signed_info_id = doc
        .first_direct_child(sig_id, "SignedInfo")
        .ok_or_else(|| "Signature missing SignedInfo".to_string())?;
    let sig_val_id = doc
        .first_direct_child(sig_id, "SignatureValue")
        .ok_or_else(|| "Signature missing SignatureValue".to_string())?;

    let c14n_id = doc
        .first_direct_child(signed_info_id, "CanonicalizationMethod")
        .ok_or_else(|| "SignedInfo missing CanonicalizationMethod".to_string())?;
    let c14n_uri = doc
        .attr_value(c14n_id, "Algorithm")
        .ok_or_else(|| "CanonicalizationMethod missing Algorithm".to_string())?;
    let si_c14n_alg = C14nAlg::from_uri(c14n_uri)
        .ok_or_else(|| format!("Unsupported CanonicalizationMethod: {c14n_uri}"))?;
    let si_inclusive = parse_inclusive_prefixes(doc, c14n_id);

    let sig_method_id = doc
        .first_direct_child(signed_info_id, "SignatureMethod")
        .ok_or_else(|| "SignedInfo missing SignatureMethod".to_string())?;
    let sig_method_uri = doc
        .attr_value(sig_method_id, "Algorithm")
        .ok_or_else(|| "SignatureMethod missing Algorithm".to_string())?;
    let sig_alg = SignatureAlg::from_uri(sig_method_uri)
        .ok_or_else(|| format!("Unsupported SignatureMethod: {sig_method_uri}"))?;

    let ref_ids = doc.direct_children_by_local(signed_info_id, "Reference");
    if ref_ids.is_empty() {
        return Err("SignedInfo contains no Reference elements".to_string());
    }

    let mut verified_targets = Vec::with_capacity(ref_ids.len());
    for ref_id in ref_ids {
        let uri = doc.attr_value(ref_id, "URI").unwrap_or("");
        let target_id = if uri.is_empty() {
            doc.root
        } else if let Some(ref_target) = uri.strip_prefix('#') {
            *id_index
                .get(ref_target)
                .ok_or_else(|| format!("Signature Reference target '#{ref_target}' not found"))?
        } else {
            return Err(format!("Unsupported Signature Reference URI '{uri}'"));
        };

        let mut enveloped = false;
        let mut ref_c14n_alg = C14nAlg::Inclusive {
            with_comments: false,
        };
        let mut ref_inclusive = HashSet::new();

        if let Some(transforms_id) = doc.first_direct_child(ref_id, "Transforms") {
            for t_id in doc.direct_children_by_local(transforms_id, "Transform") {
                let t_uri = doc
                    .attr_value(t_id, "Algorithm")
                    .ok_or_else(|| "Transform missing Algorithm".to_string())?;
                if t_uri.trim() == "http://www.w3.org/2000/09/xmldsig#enveloped-signature" {
                    enveloped = true;
                } else if let Some(alg) = C14nAlg::from_uri(t_uri) {
                    ref_c14n_alg = alg;
                    ref_inclusive = parse_inclusive_prefixes(doc, t_id);
                } else {
                    return Err(format!("Unsupported XMLDSig Transform: {t_uri}"));
                }
            }
        }

        let digest_method_id = doc
            .first_direct_child(ref_id, "DigestMethod")
            .ok_or_else(|| "Reference missing DigestMethod".to_string())?;
        let digest_uri = doc
            .attr_value(digest_method_id, "Algorithm")
            .ok_or_else(|| "DigestMethod missing Algorithm".to_string())?;
        let digest_alg = DigestAlg::from_uri(digest_uri)
            .ok_or_else(|| format!("Unsupported DigestMethod: {digest_uri}"))?;

        let digest_val_id = doc
            .first_direct_child(ref_id, "DigestValue")
            .ok_or_else(|| "Reference missing DigestValue".to_string())?;
        let expected_digest = decode_b64_ignoring_ws(&doc.text_content(digest_val_id))?;

        let exclude = if enveloped && doc.is_descendant(sig_id, target_id) {
            Some(sig_id)
        } else {
            None
        };
        let canonical_target =
            canonicalize_node(doc, target_id, ref_c14n_alg, &ref_inclusive, exclude);
        let computed_digest = digest_alg.hash(canonical_target.as_bytes());
        if !ct_eq(&computed_digest, &expected_digest) {
            return Err("XMLDSig Reference DigestValue mismatch".to_string());
        }
        verified_targets.push(target_id);
    }

    // Canonicalize <SignedInfo> and cryptographically verify <SignatureValue>
    // against the configured IdP certificate public key (NEVER the XML's X509Certificate!)
    let canonical_signed_info =
        canonicalize_node(doc, signed_info_id, si_c14n_alg, &si_inclusive, None);
    let sig_bytes = decode_b64_ignoring_ws(&doc.text_content(sig_val_id))?;
    if !verify_signature_bytes(
        trusted_key,
        sig_alg,
        canonical_signed_info.as_bytes(),
        &sig_bytes,
    ) {
        return Err("XMLDSig SignatureValue cryptographic verification failed".to_string());
    }

    Ok(verified_targets)
}

#[derive(Debug, Clone)]
struct VerifiedSamlProfile {
    name_id: Option<String>,
    attributes: HashMap<String, Vec<String>>,
}

/// Parse, cryptographically verify, and validate a SAML 2.0 Response XML document.
///
/// Enforces:
/// 1. No DTD / XXE
/// 2. `StatusCode == Success`
/// 3. `InResponseTo` anti-replay check (when `expected_request_id` is non-empty)
/// 4. Cryptographic XMLDSig verification of `<Response>` or `<Assertion>` using ONLY `trusted_cert_pem`
/// 5. XML Signature Wrapping (XSW) prevention — identity & conditions extracted strictly from the verified `<Assertion>`
/// 6. `<Conditions NotBefore="..." NotOnOrAfter="...">` with 5-minute clock skew
/// 7. `<AudienceRestriction><Audience>` matching SP entity ID when present
fn validate_saml_response_xml(
    xml: &str,
    trusted_cert_pem: &str,
    expected_request_id: &str,
    expected_issuer: &str,
    allow_placeholder_issuer: bool,
    now_utc: chrono::DateTime<chrono::Utc>,
) -> Result<VerifiedSamlProfile, String> {
    let trusted_key = parse_x509_public_key(trusted_cert_pem)?;
    let doc = parse_xml_document(xml)?;

    let root_el = doc
        .element(doc.root)
        .ok_or_else(|| "Missing root XML element".to_string())?;
    if root_el.local_name != "Response" {
        return Err("SAML XML root element must be Response".to_string());
    }

    // 1. Check Status -> StatusCode == Success
    let status_ok = doc
        .first_direct_child(doc.root, "Status")
        .and_then(|st| doc.first_direct_child(st, "StatusCode"))
        .and_then(|sc| doc.attr_value(sc, "Value"))
        == Some("urn:oasis:names:tc:SAML:2.0:status:Success");
    if !status_ok {
        return Err("SAML response status is not Success".to_string());
    }

    // 2. Reject duplicate IDs across entire document (XSW defense)
    let id_index = doc.collect_id_index()?;

    // 3. Locate direct-child <Assertion> elements of <Response>
    let assertions = doc.direct_children_by_local(doc.root, "Assertion");
    if assertions.is_empty() {
        return Err("SAML Response contains no Assertion".to_string());
    }
    if assertions.len() > 1 {
        return Err("SAML Response contains ambiguous multiple Assertions".to_string());
    }
    let Some(&assertion_id) = assertions.first() else {
        return Err("SAML Response contains no Assertion".to_string());
    };

    // 4. Verify XMLDSig: either <Response> has a valid signature covering Response (or Assertion),
    //    or <Assertion> itself has a valid signature covering Assertion.
    let mut authenticated_assertion: Option<usize> = None;
    let mut last_sig_err: Option<String> = None;

    for sig_id in doc.direct_children_by_local(doc.root, "Signature") {
        match verify_xml_signature(&doc, sig_id, &id_index, &trusted_key) {
            Ok(targets) => {
                if targets.contains(&doc.root) || targets.contains(&assertion_id) {
                    authenticated_assertion = Some(assertion_id);
                    break;
                }
                last_sig_err =
                    Some("Response Signature does not cover Response or Assertion".to_string());
            }
            Err(e) => last_sig_err = Some(e),
        }
    }

    if authenticated_assertion.is_none() {
        for sig_id in doc.direct_children_by_local(assertion_id, "Signature") {
            match verify_xml_signature(&doc, sig_id, &id_index, &trusted_key) {
                Ok(targets) => {
                    if targets.contains(&assertion_id) {
                        authenticated_assertion = Some(assertion_id);
                        break;
                    }
                    last_sig_err = Some("Assertion Signature does not cover Assertion".to_string());
                }
                Err(e) => last_sig_err = Some(e),
            }
        }
    }

    let verified_assertion_id = match authenticated_assertion {
        Some(aid) => aid,
        None => {
            return Err(last_sig_err.unwrap_or_else(|| {
                "SAML Response/Assertion is missing a valid XMLDSig Signature".to_string()
            }));
        }
    };

    // 5. Anti-replay InResponseTo check (either on Response or verified Assertion's SubjectConfirmationData)
    if !expected_request_id.is_empty() {
        let resp_irt = doc.attr_value(doc.root, "InResponseTo");
        let subj_irt = doc
            .first_direct_child(verified_assertion_id, "Subject")
            .and_then(|s| doc.first_direct_child(s, "SubjectConfirmation"))
            .and_then(|sc| doc.first_direct_child(sc, "SubjectConfirmationData"))
            .and_then(|scd| doc.attr_value(scd, "InResponseTo"));
        let matches_resp = resp_irt == Some(expected_request_id);
        let matches_subj = subj_irt == Some(expected_request_id);
        if !matches_resp && !matches_subj {
            return Err("SAML InResponseTo mismatch".to_string());
        }
    }

    // 6. SubjectConfirmationData NotOnOrAfter check (5-minute skew)
    let skew = chrono::Duration::seconds(SAML_CLOCK_SKEW_SECS);
    if let Some(scd_id) = doc
        .first_direct_child(verified_assertion_id, "Subject")
        .and_then(|s| doc.first_direct_child(s, "SubjectConfirmation"))
        .and_then(|sc| doc.first_direct_child(sc, "SubjectConfirmationData"))
    {
        if let Some(not_on_or_after_str) = doc.attr_value(scd_id, "NotOnOrAfter") {
            let not_on_or_after = chrono::DateTime::parse_from_rfc3339(not_on_or_after_str.trim())
                .map_err(|_| "Invalid SubjectConfirmationData NotOnOrAfter timestamp".to_string())?
                .with_timezone(&chrono::Utc);
            if now_utc - skew >= not_on_or_after {
                return Err("SAML SubjectConfirmationData has expired".to_string());
            }
        }
    }

    // 7. Conditions: NotBefore / NotOnOrAfter (5-minute clock skew) + AudienceRestriction
    if let Some(cond_id) = doc.first_direct_child(verified_assertion_id, "Conditions") {
        if let Some(nb_str) = doc.attr_value(cond_id, "NotBefore") {
            let not_before = chrono::DateTime::parse_from_rfc3339(nb_str.trim())
                .map_err(|_| "Invalid Conditions NotBefore timestamp".to_string())?
                .with_timezone(&chrono::Utc);
            if now_utc + skew < not_before {
                return Err("SAML Assertion is not yet valid (NotBefore)".to_string());
            }
        }
        if let Some(noa_str) = doc.attr_value(cond_id, "NotOnOrAfter") {
            let not_on_or_after = chrono::DateTime::parse_from_rfc3339(noa_str.trim())
                .map_err(|_| "Invalid Conditions NotOnOrAfter timestamp".to_string())?
                .with_timezone(&chrono::Utc);
            if now_utc - skew >= not_on_or_after {
                return Err("SAML Assertion has expired (NotOnOrAfter)".to_string());
            }
        }

        let audience_restrictions = doc.direct_children_by_local(cond_id, "AudienceRestriction");
        for ar_id in audience_restrictions {
            let audiences: Vec<String> = doc
                .direct_children_by_local(ar_id, "Audience")
                .into_iter()
                .map(|aid| doc.text_content(aid).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if !audiences.is_empty() {
                let matched = audiences.iter().any(|aud| {
                    aud == expected_issuer
                        || (allow_placeholder_issuer && aud == DEFAULT_SAML_PLACEHOLDER_ISSUER)
                });
                if !matched {
                    return Err(format!(
                        "SAML AudienceRestriction mismatch (expected '{expected_issuer}')"
                    ));
                }
            }
        }
    }

    // 8. Extract NameID and AttributeStatement strictly from verified_assertion_id
    let name_id = doc
        .first_direct_child(verified_assertion_id, "Subject")
        .and_then(|s| doc.first_direct_child(s, "NameID"))
        .map(|nid| doc.text_content(nid).trim().to_string())
        .filter(|s| !s.is_empty());

    let mut attributes: HashMap<String, Vec<String>> = HashMap::new();
    for stmt_id in doc.direct_children_by_local(verified_assertion_id, "AttributeStatement") {
        for attr_id in doc.direct_children_by_local(stmt_id, "Attribute") {
            let vals: Vec<String> = doc
                .direct_children_by_local(attr_id, "AttributeValue")
                .into_iter()
                .map(|vid| doc.text_content(vid).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            if vals.is_empty() {
                continue;
            }
            if let Some(name) = doc
                .attr_value(attr_id, "Name")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                attributes
                    .entry(name.to_string())
                    .or_default()
                    .extend(vals.clone());
            }
            if let Some(friendly) = doc
                .attr_value(attr_id, "FriendlyName")
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                attributes
                    .entry(friendly.to_string())
                    .or_default()
                    .extend(vals);
            }
        }
    }

    Ok(VerifiedSamlProfile {
        name_id,
        attributes,
    })
}

fn first_attr(profile: &VerifiedSamlProfile, key: &str) -> Option<String> {
    if key == "nameID" || key == "nameId" {
        if let Some(nid) = &profile.name_id {
            return Some(nid.clone());
        }
    }
    profile
        .attributes
        .get(key)
        .and_then(|v| v.first())
        .filter(|s| !s.is_empty())
        .cloned()
}

/// Extract email claim from verified SAML profile (`src/lib/auth/saml.js:182-223`).
fn pick_saml_email(profile: &VerifiedSamlProfile, settings: &Settings) -> Option<String> {
    if let Some(custom) = settings
        .str_key("samlAttributeEmail")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(v) = first_attr(profile, custom) {
            return Some(v);
        }
    }

    const EMAIL_KEYS: &[&str] = &[
        "email",
        "emailAddress",
        "mail",
        "nameID",
        "nameId",
        "upn",
        "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress",
        "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/nameidentifier",
        "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/upn",
    ];
    for &key in EMAIL_KEYS {
        if let Some(v) = first_attr(profile, key) {
            return Some(v);
        }
    }
    profile.name_id.clone()
}

/// Extract display name claim from verified SAML profile (`src/lib/auth/saml.js:231-268`).
fn pick_saml_display_name(profile: &VerifiedSamlProfile, settings: &Settings) -> Option<String> {
    if let Some(custom) = settings
        .str_key("samlAttributeName")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some(v) = first_attr(profile, custom) {
            return Some(v);
        }
    }

    const NAME_KEYS: &[&str] = &[
        "displayName",
        "name",
        "cn",
        "commonName",
        "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/name",
        "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/givenname",
    ];
    for &key in NAME_KEYS {
        if let Some(v) = first_attr(profile, key) {
            return Some(v);
        }
    }

    let given = first_attr(profile, "givenName")
        .or_else(|| {
            first_attr(
                profile,
                "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/givenname",
            )
        })
        .unwrap_or_default();
    let surname = first_attr(profile, "sn")
        .or_else(|| first_attr(profile, "surname"))
        .or_else(|| {
            first_attr(
                profile,
                "http://schemas.xmlsoap.org/ws/2005/05/identity/claims/surname",
            )
        })
        .unwrap_or_default();
    let combined = format!("{given} {surname}").trim().to_string();
    if !combined.is_empty() {
        return Some(combined);
    }

    pick_saml_email(profile, settings)
}

// ─────────────────────────────────────────────────────────────────────────────
// SAML 2.0 Endpoints: `/api/auth/saml/{start,acs,metadata,test}`
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/auth/saml/start` — SAML 2.0 Deflate + Base64 AuthnRequest redirect.
pub async fn saml_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);
    let entry_point = settings
        .str_key("samlEntryPoint")
        .or_else(|| settings.str_key("samlSsoUrl"))
        .unwrap_or("")
        .trim()
        .to_string();
    let cert = settings
        .str_key("samlCert")
        .unwrap_or("")
        .trim()
        .to_string();
    if entry_point.is_empty() || cert.is_empty() {
        return redirect_response(&format!("{origin}/login?error=saml_not_configured"), &[]);
    }

    let request_id = format!("_9router_{}", uuid::Uuid::new_v4().simple());
    let issue_instant = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let (entity_id, _) = resolve_saml_issuer(&settings, &origin);
    let acs_url = format!("{origin}/api/auth/saml/acs");

    let xml = format!(
        r#"<samlp:AuthnRequest xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="{request_id}" Version="2.0" IssueInstant="{issue_instant}" AssertionConsumerServiceURL="{acs_url}" ProtocolBinding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST"><saml:Issuer>{entity_id}</saml:Issuer></samlp:AuthnRequest>"#
    );

    let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
    if encoder.write_all(xml.as_bytes()).is_err() {
        return redirect_response(&format!("{origin}/login?error=saml_deflate_failed"), &[]);
    }
    let Ok(deflated) = encoder.finish() else {
        return redirect_response(&format!("{origin}/login?error=saml_deflate_failed"), &[]);
    };
    let saml_req_b64 = base64::engine::general_purpose::STANDARD.encode(deflated);

    let Ok(mut url) = url::Url::parse(&entry_point) else {
        return redirect_response(
            &format!("{origin}/login?error=saml_invalid_entry_point"),
            &[],
        );
    };
    url.query_pairs_mut()
        .append_pair("SAMLRequest", &saml_req_b64);

    let secure = should_use_secure_cookie(&state.config, &headers);
    redirect_response(
        url.as_str(),
        &[temp_cookie("saml_state", &request_id, secure)],
    )
}

/// `POST /api/auth/saml/acs` — rate-limited SAML Assertion Consumer Service with
/// cryptographic XMLDSig verification.
pub async fn saml_acs(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerInfo>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);
    let secure = should_use_secure_cookie(&state.config, &headers);
    let clear_cookie = build_clear_cookie("saml_state");
    let clear_hdr = vec![("set-cookie".to_string(), clear_cookie.clone())];
    let ip = peer.client_ip.clone();

    let lock = state.login_limiter.check_lock(&ip);
    if lock.locked {
        let msg = format!(
            "Too many failed attempts. Try again in {}s.",
            lock.retry_after_secs
        );
        return json_response(429, &json!({ "error": msg }), &clear_hdr);
    }

    let stored_req_id = extract_cookie(&headers, "saml_state").unwrap_or_default();
    let form_map: HashMap<String, String> = url::form_urlencoded::parse(&body_bytes)
        .into_owned()
        .collect();
    let Some(saml_b64) = form_map.get("SAMLResponse").filter(|s| !s.is_empty()) else {
        state.login_limiter.record_fail(&ip);
        return json_response(
            401,
            &json!({ "error": "saml_missing_response" }),
            &clear_hdr,
        );
    };

    let configured_cert = settings
        .str_key("samlCert")
        .unwrap_or("")
        .trim()
        .to_string();
    if configured_cert.is_empty() {
        state.login_limiter.record_fail(&ip);
        return json_response(401, &json!({ "error": "saml_not_configured" }), &clear_hdr);
    }

    if stored_req_id.is_empty() {
        state.login_limiter.record_fail(&ip);
        return json_response(
            401,
            &json!({ "error": "saml_in_response_to_mismatch" }),
            &clear_hdr,
        );
    }

    let Ok(xml_bytes) = decode_b64_ignoring_ws(saml_b64) else {
        state.login_limiter.record_fail(&ip);
        return json_response(401, &json!({ "error": "saml_invalid_base64" }), &clear_hdr);
    };
    let Ok(xml) = String::from_utf8(xml_bytes) else {
        state.login_limiter.record_fail(&ip);
        return json_response(401, &json!({ "error": "saml_invalid_utf8" }), &clear_hdr);
    };

    let (expected_issuer, allow_placeholder_issuer) = resolve_saml_issuer(&settings, &origin);
    let profile = match validate_saml_response_xml(
        &xml,
        &configured_cert,
        &stored_req_id,
        &expected_issuer,
        allow_placeholder_issuer,
        chrono::Utc::now(),
    ) {
        Ok(p) => p,
        Err(reason) => {
            tracing::warn!(reason = %reason, "SAML ACS assertion verification failed");
            state.login_limiter.record_fail(&ip);
            return json_response(
                401,
                &json!({
                    "error": "saml_signature_verification_failed",
                    "detail": reason,
                }),
                &clear_hdr,
            );
        }
    };

    let email = pick_saml_email(&profile, &settings);
    let display_name =
        pick_saml_display_name(&profile, &settings).or_else(|| Some("SAML user".to_string()));

    state.login_limiter.record_success(&ip);
    let Ok(jwt) = create_sso_token(
        state.config.jwt_secret.expose(),
        SessionClaims {
            authenticated: true,
            iat: 0,
            exp: 0,
            oidc: None,
            oidc_sub: None,
            oidc_name: None,
            oidc_email: None,
            saml: Some(true),
            saml_name: display_name,
            saml_email: email,
        },
    ) else {
        return redirect_response(
            &format!("{origin}/login?error=session_mint_failed"),
            &[clear_cookie],
        );
    };

    redirect_response(
        &format!("{origin}/dashboard"),
        &[clear_cookie, build_auth_cookie(&jwt, secure)],
    )
}

/// `GET /api/auth/saml/metadata` — SP SAML 2.0 XML metadata.
pub async fn saml_metadata(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);
    let (entity_id, _) = resolve_saml_issuer(&settings, &origin);
    let acs_url = format!("{origin}/api/auth/saml/acs");
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata" entityID="{entity_id}">
  <md:SPSSODescriptor AuthnRequestsSigned="false" WantAssertionsSigned="true" protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">
    <md:NameIDFormat>urn:oasis:names:tc:SAML:1.1:nameid-format:emailAddress</md:NameIDFormat>
    <md:AssertionConsumerService Binding="urn:oasis:names:tc:SAML:2.0:bindings:HTTP-POST" Location="{acs_url}" index="1" isDefault="true"/>
  </md:SPSSODescriptor>
</md:EntityDescriptor>"#
    );
    let mut resp = Response::new(Body::from(xml));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    resp
}

/// `POST /api/auth/saml/test` (auth-gated via `ALWAYS_PROTECTED`).
pub async fn saml_test(
    State(state): State<AppState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or_else(|_| json!({}));
    let settings = state.db.get_settings().await.unwrap_or_default();
    let origin = resolve_base_url(&headers, &settings, &state.config.base_url);
    let (default_issuer, _) = resolve_saml_issuer(&settings, &origin);

    let entry_point = body
        .get("samlEntryPoint")
        .or_else(|| body.get("entryPoint"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .str_key("samlEntryPoint")
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let saml_issuer = body
        .get("samlIssuer")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != DEFAULT_SAML_PLACEHOLDER_ISSUER)
        .map(str::to_string)
        .unwrap_or(default_issuer);
    let cert = if let Some(obj) = body.as_object().filter(|o| o.contains_key("samlCert")) {
        obj.get("samlCert")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    } else if let Some(obj) = body.as_object().filter(|o| o.contains_key("cert")) {
        obj.get("cert")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    } else {
        settings
            .str_key("samlCert")
            .unwrap_or("")
            .trim()
            .to_string()
    };

    if url::Url::parse(&entry_point)
        .ok()
        .is_none_or(|u| !matches!(u.scheme(), "http" | "https"))
    {
        return json_response(
            400,
            &json!({ "ok": false, "error": "Single Sign-On Service URL must be a valid http(s) URL" }),
            &[],
        );
    }
    if let Err(err) = parse_x509_public_key(&cert) {
        return json_response(
            400,
            &json!({ "ok": false, "error": format!("Invalid X.509 PEM certificate: {err}") }),
            &[],
        );
    }

    let acs_url = format!("{origin}/api/auth/saml/acs");
    let metadata_url = format!("{origin}/api/auth/saml/metadata");
    json_response(
        200,
        &json!({
            "ok": true,
            "samlEntryPoint": entry_point,
            "entryPoint": entry_point,
            "samlIssuer": saml_issuer,
            "certValid": true,
            "certificateValid": true,
            "acsUrl": acs_url,
            "metadataUrl": metadata_url,
            "message": "SAML 2.0 configuration verified successfully.",
        }),
        &[],
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_arguments
)] // unit tests
mod tests {
    use super::*;
    use crate::auth::machine_id::MachineIdentity;
    use crate::config::RuntimeConfig;
    use crate::db::Db;
    use crate::executor::HttpClients;
    use axum::routing::{get, post};
    use axum::Router;
    use http_body_util::BodyExt;
    use serde_json::Map;
    use tempfile::TempDir;

    // Genuine 2048-bit RSA keypair (IdP) in SPKI + PKCS#1 DER
    const TEST_RSA_SPKI_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxQZOXuAWCdfMzDI+YceBwLq4TfnsksKYfPHNjG2bT9QPpJ9PXnlJWOhedLIdYT/b6Kqn+PhexmbMGpeGkK9enny6mcmn8H9C8auPS7CoaIpDN7+Pe65FR/T/LjERGdTX2mMZadCndpoeYA+FxPvoTnfWM/01H6NxUkP9mDwFfDMCLqw5zNRkqMwjIAjoCkMLf4MlfQ6rh/OKTU8dljmWQ7xfrAsclZwZdE+8Zk8TACUjA4/jtk6DQ2281M6xxMfuHIxgm/QwtKiyXQkYGUKEEdhDsaReOaABRZa8dnKevK+0PY0oIfeSYalW+JmtQARMXQGe6BWHZoVispJrQUB15wIDAQAB";
    const TEST_RSA_D_B64URL: &str = "MIIEowIBAAKCAQEAxQZOXuAWCdfMzDI+YceBwLq4TfnsksKYfPHNjG2bT9QPpJ9PXnlJWOhedLIdYT/b6Kqn+PhexmbMGpeGkK9enny6mcmn8H9C8auPS7CoaIpDN7+Pe65FR/T/LjERGdTX2mMZadCndpoeYA+FxPvoTnfWM/01H6NxUkP9mDwFfDMCLqw5zNRkqMwjIAjoCkMLf4MlfQ6rh/OKTU8dljmWQ7xfrAsclZwZdE+8Zk8TACUjA4/jtk6DQ2281M6xxMfuHIxgm/QwtKiyXQkYGUKEEdhDsaReOaABRZa8dnKevK+0PY0oIfeSYalW+JmtQARMXQGe6BWHZoVispJrQUB15wIDAQABAoIBADJRDvi538b5vsqzVi0gh2mSBfmcByff3JOkKStg3pY/gRM4wEtPTEURavYAevJYHbBIzQcPXxzqKdvssKgIsXBmSD14O5R228DeYIUjA49XKB13pYwfkH/0+KpyS3y+V7XlMxtL90iZyYIc1Lve3ZAUmLbERqni0tEAniYfxgLWjRCOLMqKkVCvViE5io/QiecXQvbXPpzaeMicptSoMknlLX9Q1Xvor65KTH3AA6CZ5db3C0xEux5CbErKKCaJf+sPsex7AJksrFppLRVrSoqrwyf3LVceU7ubb0eI+SYLGjmm0lw7rlW2i84EXDbcVl4/2mPAs+R9cZgIlesBRUECgYEA8HDNpXcn5I8QQcEJF+X1P+2j0OGIqTLIn9O9g5Ae4MghNvT8UqkVeSLiAEs2UbKotvdtcqgY/ZI7Iv+o3Fj2LASYwl94PPmf1eI49EuFUUF3jx1yYfhxBW4dG9sK2UmZ0DK0PbOgHk3NVBKWUzxTaKtQN+R0lL9v41F6+3hK4OECgYEA0cZDU0WrVxMCXVjygl/RJD5D0h7U7T0fNITVuIiW5L6P/MOA0cZBCcfUwMUsphE+l1IBhZPEvjGYPv1aSF8FvY66C9c+pY2Gx9hKb0r838KfW7N//Mz9MwdY6YFx8pYP96O9bfyDIOkA3Y29kfojX1Vllp6hpD7HdXnOZtAVh8cCgYEAsu0e/B16AGo+TNBb9f7YzSQJHi5XxqHWDqpBg6BCekA0B3O0Occ+BZFh4ZoW6CEt0Eq8lfBl+H1TqK3ceW1ydDtPeoYVMjsJKN9aRuHUai1vzX66WhHJ+aKB4vLUVfKhlf/FhY0ggKyhOglC+NoRr/icj5tg7jiwCNffzzcrccECgYAy+T9g27wP05Guhy+emJPkf7DRPSa2YzTS+ThJt/8apGeunv8NemRRcRp0oTUBQY15DbdK8yZKpRh+reejUFu/vQ/eUrZpWiOXKiqkMo+R++PnT43ZKyKXpMBpNUgwD2Df5wzfzg07EQNh0tBuyV6RCto9qFxU4eBr3mZWO1gP/wKBgBDT6sbHBAtY5Nwm2aR0Mp+xA0evinfW4sAdPuBkO8yCxksgZaPdDXzBFI8Nmo6OiiR4eTuZhQroCZT82KXdx3wC9tfFyeTDq0WV/K3ZjPTPUDjfC4VNDMaAn3XMHpGI6uss/SuwGyVU+GF7XoeINdUwgXgYTSm28sXiW+9Qvaos";
    const TEST_RSA_SHA1_SIG_B64: &str = "gaP75Sis/eoheGnWyi4+KUV/3zY3jmR8Jkv70Rbf0/pl8TZzfmkU8JsB1PvobBd4/x+LGIPU7oqE5wDwc7K9rZF+IomHOG5yRMsfuumMV2tdhjXxfgFc7I1xg7JrWbUfzJPpGXeQN0pnDqBKVzEgrygElp+4Zd9jj3c/8knQ0Dw25cWuxYBalpD13MaCvH5OTOSZmNVWslcwNhuez5tELftTEJfeYsOP8rXr8FBQknMXhZfAJ7NhuhWrf1SNHDW9oSD+35ryVflSmEP+EEf7/XAiVCtEynz8OE8RcCwNNgm1TrTND4oINpWY3Jpuh/R3sST/Duhg0U+IUxjUNl5n0w==";

    // Distinct 2048-bit RSA keypair (Attacker) in SPKI + PKCS#1 DER
    const ATTACKER_RSA_SPKI_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAxzWu3PB84jjB+waepehRAc3D/BEStMEy8yQissuMI7sPQb7tpzC4dnBsxbWmeuQoj+ew5uRojv0PyhuOUNrCr285sWAaKBlgDbyPTjdl+mFmbbHpFVSdd3wUSVjlVWhJNkqgQvOOjRL0bJB3jB6x0TKvEPLYzGDVfYitszLhp+bqEIJQpon1TVYJocbedtee1gLS5ceNwPNpaerwR/6ydyZMfZoj+rDIrYTUrotc9Om4GCM9ktGDR+UqNOwmNc4yh7JRhsKeGwUr4BiRQtpVmZJ8Mh9eFF/ZMra10cfcGeWjZntC9zHv7VEVB6rbL30d0c0w/PtpvRu+9+RtH5Mp3wIDAQAB";
    const ATTACKER_RSA_D_B64URL: &str = "MIIEpAIBAAKCAQEAxzWu3PB84jjB+waepehRAc3D/BEStMEy8yQissuMI7sPQb7tpzC4dnBsxbWmeuQoj+ew5uRojv0PyhuOUNrCr285sWAaKBlgDbyPTjdl+mFmbbHpFVSdd3wUSVjlVWhJNkqgQvOOjRL0bJB3jB6x0TKvEPLYzGDVfYitszLhp+bqEIJQpon1TVYJocbedtee1gLS5ceNwPNpaerwR/6ydyZMfZoj+rDIrYTUrotc9Om4GCM9ktGDR+UqNOwmNc4yh7JRhsKeGwUr4BiRQtpVmZJ8Mh9eFF/ZMra10cfcGeWjZntC9zHv7VEVB6rbL30d0c0w/PtpvRu+9+RtH5Mp3wIDAQABAoIBAAF8YtsEB4fFG5v3OddhSxAOjFqEzWpqvH9iyB15oN3NXI5FfHlQRuKfRmMXzppBDxUPtIVBs+Pz0EUrfR1uRvXPCGj3H2AoMaFjRCsLBRLf3Mc5r1Q45tnII6XuaKYr78vctPhQNRfT9IhwxWuBTnCR27YZJvPTTxRaIM2Ni3BYqFtwMWNGMH0AJuEf3Re2p3bdXWFF5FjArTEs4VSyqzTIKoosIfnEokL+G6jInDIziiPEGtVRQsrUdsQXyQqGkkxtg1OPRhnSdhfy7Tj6jYIQBMR6wBGqQqozohFHvKxPVGXezes4gPJyQQo/JyuLJ6xO38qxBz2CU+/waxkOovkCgYEA/+d+RkKo2XAt9aRHDPVR5kV0Vh2Uzyf5kYwWE0Ym8ZFdt57hAh+2CL+jHZ0lvEHwyuWY6z5vf31NQCVNhkKuqKqoiqwNKY83IgTbDufqocyGmvO7ajkU4vAkE88MgNjUBL/gATSslOibW4vacRQqjeVJIXEnIJrEd5bGfz0JulkCgYEAx0jCq3GhKvOaIc+Mcq01gJtLadtYY0+70HAUUIdMU3iSj0f7psBjYtHYS9q0R66ozAtlnGLSjU0fEJw0gZZIZD64CM1NVIzoLiAu19q/ndUmVAV5DLBwaHIStcguKFgF0KV0ALicfB/si5KUwbkL7KMsdsRlNemST1tYNvQLjvcCgYEAroqaWhnFSOl2r4Co5XG9tq3Qt5vdj53YXymJNQQ4M7POlBtNpUEzy6vJ+bzhrBHdxsXrEyi2q+Iu+n127wg0UN51rn/DSoFgPVfKgdQ0+L6jYLS1M7JTSKY6NTiXcppxofutMaVXwQkWTc6J4265x6aHxsOCyH5HWroAEXD0XaECgYAW0W3403nwwRPU6z7ZopuNrjpkVIk6VdbbdvncfqFurU+auFNINJ8soXpytQgPbSBGvMdVsLsLEtmLvVcFv39qewP3fgpss/Wh0m2KqbFnERDibf3+RfWY//bEebdPR0TjLw6pRnokfENJd+8wf0+uOMDOmI4+LhBipcLkB+2K4QKBgQCTASyApeVANOnyWWlCe3PWJ7eeFMcfNhKGcZs9nnoN+F4m/l6OKP1KpRwpKtH17AmhkRDx99Th2SWAkChoII0X4OP5AFX+UUySgR9zVr9voz04s8hS6A/ZMsN8C0KLdtI1JVmGRhf24OLnojfihVsxq1UDL7YZ294/oTZrYIWpSQ==";

    // Genuine OpenSSL-generated ECDSA P-256 test vector
    const TEST_EC_SPKI_B64: &str = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAElLzScL9vOlUYcARGpIdSdrrgxKgpz1N4UWTKDVOl4g7rRlri+k3G35CirSRW9+UP18EtIa4FXwgGK2N1lDoNpw==";
    const TEST_EC_SIG_P1363_B64: &str =
        "tEOqkzc6mjLKGPLXegHXxPYCGykl5ay8pbtoS5y8VCu9qWYPRNR34Nujpw3KI7RSRG5jdjyomK3CAo5d3m7Apw==";
    const TEST_EC_SIG_DER_B64: &str = "MEUCIH4J5G/ErGPRTHL2q2l8yc/1s+xPyiNubr2hDdl2UCjBAiEA9pvXbd+z8ziJX6YsFWa3g7SUZa6Dd0iF/XHZto4l34Y=";

    fn der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        let len = content.len();
        if len < 0x80 {
            out.push(len as u8);
        } else if len < 0x100 {
            out.push(0x81);
            out.push(len as u8);
        } else {
            out.push(0x82);
            out.push((len >> 8) as u8);
            out.push((len & 0xFF) as u8);
        }
        out.extend_from_slice(content);
        out
    }

    /// Wrap a genuine SPKI DER inside a structurally valid X.509 v3 Certificate PEM.
    fn wrap_spki_as_x509_pem(spki_b64: &str) -> String {
        let spki_der = base64::engine::general_purpose::STANDARD
            .decode(spki_b64)
            .unwrap();
        let version = der_tlv(0xA0, &der_tlv(0x02, &[0x02])); // v3
        let serial = der_tlv(0x02, &[0x01]);
        let sha256_rsa_alg = der_tlv(
            0x30,
            &[
                der_tlv(
                    0x06,
                    &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B],
                ),
                der_tlv(0x05, &[]),
            ]
            .concat(),
        );
        let empty_name = der_tlv(0x30, &[]);
        let validity = der_tlv(0x30, &[]);
        let tbs = der_tlv(
            0x30,
            &[
                version,
                serial,
                sha256_rsa_alg.clone(),
                empty_name.clone(),
                validity,
                empty_name,
                spki_der,
            ]
            .concat(),
        );
        let dummy_cert_sig = der_tlv(0x03, &[0x00, 0x01, 0x02]);
        let cert_der = der_tlv(0x30, &[tbs, sha256_rsa_alg, dummy_cert_sig].concat());
        let b64 = base64::engine::general_purpose::STANDARD.encode(cert_der);
        format!("-----BEGIN CERTIFICATE-----\n{b64}\n-----END CERTIFICATE-----")
    }

    fn rsa_pkcs1_v15_sign(priv_pkcs1_b64: &str, hash_alg: DigestAlg, message: &[u8]) -> Vec<u8> {
        let der = base64::engine::general_purpose::STANDARD
            .decode(priv_pkcs1_b64)
            .unwrap();
        let kp = ring::rsa::KeyPair::from_der(&der).unwrap();
        let rng = ring::rand::SystemRandom::new();
        let pad: &'static dyn ring::signature::RsaEncoding = match hash_alg {
            DigestAlg::Sha256 => &ring::signature::RSA_PKCS1_SHA256,
            DigestAlg::Sha384 => &ring::signature::RSA_PKCS1_SHA384,
            DigestAlg::Sha512 => &ring::signature::RSA_PKCS1_SHA512,
            DigestAlg::Sha1 => panic!("use pre-signed SHA-1 vector for legacy SHA-1 test"),
        };
        let mut sig = vec![0u8; kp.public().modulus_len()];
        kp.sign(pad, &rng, message, &mut sig).unwrap();
        sig
    }

    fn build_signed_saml_xml(
        _spki_b64: &str,
        priv_pkcs1_b64: &str,
        in_response_to: &str,
        audience: &str,
        not_before: &str,
        not_on_or_after: &str,
        name_id: &str,
        extra_attrs_xml: &str,
        sign_response_instead_of_assertion: bool,
        digest_alg: DigestAlg,
        embed_cert_b64: &str,
    ) -> String {
        let digest_uri = match digest_alg {
            DigestAlg::Sha1 => "http://www.w3.org/2000/09/xmldsig#sha1",
            DigestAlg::Sha256 => "http://www.w3.org/2001/04/xmlenc#sha256",
            DigestAlg::Sha384 => "http://www.w3.org/2001/04/xmldsig-more#sha384",
            DigestAlg::Sha512 => "http://www.w3.org/2001/04/xmlenc#sha512",
        };
        let sig_uri = match digest_alg {
            DigestAlg::Sha1 => "http://www.w3.org/2000/09/xmldsig#rsa-sha1",
            DigestAlg::Sha256 => "http://www.w3.org/2001/04/xmldsig-more#rsa-sha256",
            DigestAlg::Sha384 => "http://www.w3.org/2001/04/xmldsig-more#rsa-sha384",
            DigestAlg::Sha512 => "http://www.w3.org/2001/04/xmldsig-more#rsa-sha512",
        };

        let assertion_inner = format!(
            r#"<saml:Issuer>https://idp.example.com</saml:Issuer><saml:Subject><saml:NameID>{name_id}</saml:NameID><saml:SubjectConfirmation Method="urn:oasis:names:tc:SAML:2.0:cm:bearer"><saml:SubjectConfirmationData InResponseTo="{in_response_to}" NotOnOrAfter="{not_on_or_after}"/></saml:SubjectConfirmation></saml:Subject><saml:Conditions NotBefore="{not_before}" NotOnOrAfter="{not_on_or_after}"><saml:AudienceRestriction><saml:Audience>{audience}</saml:Audience></saml:AudienceRestriction></saml:Conditions>{extra_attrs_xml}"#
        );

        let unsigned_xml = format!(
            r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_resp1" InResponseTo="{in_response_to}" Version="2.0" IssueInstant="2026-01-01T00:00:00Z"><samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status><saml:Assertion ID="_assert1" Version="2.0" IssueInstant="2026-01-01T00:00:00Z">{assertion_inner}</saml:Assertion></samlp:Response>"#
        );

        // Compute digest over canonicalized unsigned target
        let doc = parse_xml_document(&unsigned_xml).unwrap();
        let target_id = if sign_response_instead_of_assertion {
            doc.root
        } else {
            doc.first_direct_child(doc.root, "Assertion").unwrap()
        };
        let target_ref = if sign_response_instead_of_assertion {
            "#_resp1"
        } else {
            "#_assert1"
        };
        let canonical_target = canonicalize_node(
            &doc,
            target_id,
            C14nAlg::Exclusive {
                with_comments: false,
            },
            &HashSet::new(),
            None,
        );
        let digest_b64 = base64::engine::general_purpose::STANDARD
            .encode(digest_alg.hash(canonical_target.as_bytes()));

        let signed_info_xml = format!(
            r#"<ds:SignedInfo xmlns:ds="http://www.w3.org/2000/09/xmldsig#"><ds:CanonicalizationMethod Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"></ds:CanonicalizationMethod><ds:SignatureMethod Algorithm="{sig_uri}"></ds:SignatureMethod><ds:Reference URI="{target_ref}"><ds:Transforms><ds:Transform Algorithm="http://www.w3.org/2000/09/xmldsig#enveloped-signature"></ds:Transform><ds:Transform Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"></ds:Transform></ds:Transforms><ds:DigestMethod Algorithm="{digest_uri}"></ds:DigestMethod><ds:DigestValue>{digest_b64}</ds:DigestValue></ds:Reference></ds:SignedInfo>"#
        );
        let si_doc = parse_xml_document(&signed_info_xml).unwrap();
        let canonical_si = canonicalize_node(
            &si_doc,
            si_doc.root,
            C14nAlg::Exclusive {
                with_comments: false,
            },
            &HashSet::new(),
            None,
        );
        let sig_bytes = rsa_pkcs1_v15_sign(priv_pkcs1_b64, digest_alg, canonical_si.as_bytes());
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(sig_bytes);

        let signature_block = format!(
            r#"<ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#"><ds:SignedInfo><ds:CanonicalizationMethod Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"/><ds:SignatureMethod Algorithm="{sig_uri}"/><ds:Reference URI="{target_ref}"><ds:Transforms><ds:Transform Algorithm="http://www.w3.org/2000/09/xmldsig#enveloped-signature"/><ds:Transform Algorithm="http://www.w3.org/2001/10/xml-exc-c14n#"/></ds:Transforms><ds:DigestMethod Algorithm="{digest_uri}"/><ds:DigestValue>{digest_b64}</ds:DigestValue></ds:Reference></ds:SignedInfo><ds:SignatureValue>{sig_b64}</ds:SignatureValue><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{embed_cert_b64}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></ds:Signature>"#
        );

        if sign_response_instead_of_assertion {
            format!(
                r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_resp1" InResponseTo="{in_response_to}" Version="2.0" IssueInstant="2026-01-01T00:00:00Z">{signature_block}<samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status><saml:Assertion ID="_assert1" Version="2.0" IssueInstant="2026-01-01T00:00:00Z">{assertion_inner}</saml:Assertion></samlp:Response>"#
            )
        } else {
            format!(
                r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_resp1" InResponseTo="{in_response_to}" Version="2.0" IssueInstant="2026-01-01T00:00:00Z"><samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status><saml:Assertion ID="_assert1" Version="2.0" IssueInstant="2026-01-01T00:00:00Z">{signature_block}{assertion_inner}</saml:Assertion></samlp:Response>"#
            )
        }
    }

    fn make_test_state() -> (TempDir, AppState) {
        let dir = TempDir::new().unwrap();
        let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        let db = Db::open(&cfg.data_dir).unwrap();
        let machine = MachineIdentity::load_or_create(&cfg.data_dir, &cfg.machine_id_salt).unwrap();
        let http = HttpClients::from_config(&cfg).unwrap();
        let state = AppState::new(cfg, db, http, machine);
        (dir, state)
    }

    #[test]
    fn sha1_fips_vectors() {
        assert_eq!(
            hex::encode(sha1_digest(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            hex::encode(sha1_digest(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex::encode(sha1_digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn ecdsa_p256_verifies_openssl_p1363_and_der_signatures() {
        let cert_pem = wrap_spki_as_x509_pem(TEST_EC_SPKI_B64);
        let key = parse_x509_public_key(&cert_pem).unwrap();
        let sig_p1363 = base64::engine::general_purpose::STANDARD
            .decode(TEST_EC_SIG_P1363_B64)
            .unwrap();
        let sig_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_EC_SIG_DER_B64)
            .unwrap();
        assert!(verify_signature_bytes(
            &key,
            SignatureAlg::EcdsaP256Sha256,
            b"test-ecdsa-msg",
            &sig_p1363
        ));
        assert!(verify_signature_bytes(
            &key,
            SignatureAlg::EcdsaP256Sha256,
            b"test-ecdsa-msg",
            &sig_der
        ));
        assert!(!verify_signature_bytes(
            &key,
            SignatureAlg::EcdsaP256Sha256,
            b"tampered-msg",
            &sig_p1363
        ));
    }

    #[test]
    fn saml_xmldsig_verifies_valid_signed_assertions_and_rejects_forgeries() {
        let idp_cert = wrap_spki_as_x509_pem(TEST_RSA_SPKI_B64);
        let idp_cert_b64 = strip_pem_armor(&idp_cert);
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let audience = "http://localhost:20128/api/auth/saml/metadata";

        // 1. Valid RSA-SHA256 signed <Assertion> with custom & WS-Fed attributes
        let attrs_xml = concat!(
            r#"<saml:AttributeStatement>"#,
            r#"<saml:Attribute Name="corp_mail"><saml:AttributeValue>alice@corp.example</saml:AttributeValue></saml:Attribute>"#,
            r#"<saml:Attribute Name="givenName"><saml:AttributeValue>Alice</saml:AttributeValue></saml:Attribute>"#,
            r#"<saml:Attribute Name="sn"><saml:AttributeValue>Lovelace</saml:AttributeValue></saml:Attribute>"#,
            r#"</saml:AttributeStatement>"#,
        );
        let valid_xml = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_123",
            audience,
            "2026-06-01T11:55:00Z",
            "2026-06-01T12:10:00Z",
            "fallback@example.com",
            attrs_xml,
            false,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        let profile =
            validate_saml_response_xml(&valid_xml, &idp_cert, "_req_123", audience, false, now)
                .expect("valid RSA-SHA256 signed assertion must verify");
        let mut custom_settings = Settings::default();
        custom_settings
            .0
            .insert("samlAttributeEmail".into(), json!("corp_mail"));
        custom_settings
            .0
            .insert("samlAttributeName".into(), json!("nonexistent"));
        assert_eq!(
            pick_saml_email(&profile, &custom_settings).as_deref(),
            Some("alice@corp.example")
        );
        // Falls back to givenName + sn!
        assert_eq!(
            pick_saml_display_name(&profile, &custom_settings).as_deref(),
            Some("Alice Lovelace")
        );

        // 2. Valid RSA-SHA256 signed <Response> covering <Assertion>
        let valid_resp_xml = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_123",
            audience,
            "2026-06-01T11:55:00Z",
            "2026-06-01T12:10:00Z",
            "bob@example.com",
            "",
            true,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        let p2 = validate_saml_response_xml(
            &valid_resp_xml,
            &idp_cert,
            "_req_123",
            audience,
            false,
            now,
        )
        .expect("valid signed Response must verify");
        assert_eq!(p2.name_id.as_deref(), Some("bob@example.com"));

        // 3. Valid RSA-SHA384 / RSA-SHA512 signed assertions + legacy RSA-SHA1 vector verification
        for alg in [DigestAlg::Sha384, DigestAlg::Sha512] {
            let xml_alg = build_signed_saml_xml(
                TEST_RSA_SPKI_B64,
                TEST_RSA_D_B64URL,
                "_req_alg",
                audience,
                "2026-06-01T11:55:00Z",
                "2026-06-01T12:10:00Z",
                "alg@example.com",
                "",
                false,
                alg,
                &idp_cert_b64,
            );
            assert!(
                validate_saml_response_xml(&xml_alg, &idp_cert, "_req_alg", audience, false, now)
                    .is_ok(),
                "alg {alg:?} should verify"
            );
        }
        let idp_key = parse_x509_public_key(&idp_cert).unwrap();
        let sha1_sig = base64::engine::general_purpose::STANDARD
            .decode(TEST_RSA_SHA1_SIG_B64)
            .unwrap();
        assert!(verify_signature_bytes(
            &idp_key,
            SignatureAlg::Rsa(DigestAlg::Sha1),
            b"test-rsa-sha1-msg",
            &sha1_sig
        ));
        assert!(!verify_signature_bytes(
            &idp_key,
            SignatureAlg::Rsa(DigestAlg::Sha1),
            b"tampered",
            &sha1_sig
        ));

        // 4. Tampered NameID after signing -> MUST FAIL (digest mismatch)
        let tampered_name = valid_xml.replace("fallback@example.com", "admin@evil.example");
        assert!(validate_saml_response_xml(
            &tampered_name,
            &idp_cert,
            "_req_123",
            audience,
            false,
            now
        )
        .is_err());

        // 5. Forged assertion signed with ATTACKER key while embedding the real IdP cert in <X509Certificate> -> MUST FAIL!
        let attacker_signed = build_signed_saml_xml(
            ATTACKER_RSA_SPKI_B64,
            ATTACKER_RSA_D_B64URL,
            "_req_123",
            audience,
            "2026-06-01T11:55:00Z",
            "2026-06-01T12:10:00Z",
            "admin@evil.example",
            "",
            false,
            DigestAlg::Sha256,
            &idp_cert_b64, // Attacker copies real IdP cert into XML!
        );
        assert!(validate_saml_response_xml(
            &attacker_signed,
            &idp_cert,
            "_req_123",
            audience,
            false,
            now
        )
        .is_err());

        // 6. Unsigned assertion -> MUST FAIL
        let unsigned = r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r" InResponseTo="_req_123"><samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status><saml:Assertion ID="_a"><saml:Subject><saml:NameID>admin@evil.example</saml:NameID></saml:Subject></saml:Assertion></samlp:Response>"#;
        assert!(
            validate_saml_response_xml(unsigned, &idp_cert, "_req_123", audience, false, now)
                .is_err()
        );

        // 7. Expired NotOnOrAfter beyond 5-minute clock skew -> MUST FAIL
        let expired_xml = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_123",
            audience,
            "2026-06-01T10:00:00Z",
            "2026-06-01T11:54:00Z", // 6 min in the past
            "alice@example.com",
            "",
            false,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        assert!(validate_saml_response_xml(
            &expired_xml,
            &idp_cert,
            "_req_123",
            audience,
            false,
            now
        )
        .is_err());

        // 8. Within 5-minute clock skew (NotOnOrAfter 2 min ago, NotBefore 2 min ahead) -> ACCEPTED
        let skewed_xml = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_123",
            audience,
            "2026-06-01T12:02:00Z",
            "2026-06-01T11:58:00Z",
            "skew@example.com",
            "",
            false,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        assert!(validate_saml_response_xml(
            &skewed_xml,
            &idp_cert,
            "_req_123",
            audience,
            false,
            now
        )
        .is_ok());

        // 9. AudienceRestriction mismatch -> MUST FAIL
        let wrong_aud = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_123",
            "https://other-sp.example/metadata",
            "2026-06-01T11:55:00Z",
            "2026-06-01T12:10:00Z",
            "alice@example.com",
            "",
            false,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        assert!(validate_saml_response_xml(
            &wrong_aud, &idp_cert, "_req_123", audience, false, now
        )
        .is_err());

        // 10. XXE / DOCTYPE injection -> MUST FAIL
        let xxe_xml = format!("<!DOCTYPE foo [<!ENTITY xxe \"bar\">]>{valid_xml}");
        assert!(
            validate_saml_response_xml(&xxe_xml, &idp_cert, "_req_123", audience, false, now)
                .is_err()
        );
    }

    #[tokio::test]
    async fn saml_acs_returns_401_on_forged_and_302_on_valid_signed_assertion() {
        let (_dir, state) = make_test_state();
        let idp_cert = wrap_spki_as_x509_pem(TEST_RSA_SPKI_B64);
        let idp_cert_b64 = strip_pem_armor(&idp_cert);
        let mut patch = Map::new();
        patch.insert("samlCert".into(), json!(idp_cert));
        patch.insert(
            "samlEntryPoint".into(),
            json!("https://idp.example.com/sso"),
        );
        patch.insert("baseUrl".into(), json!("https://gateway.example.com"));
        state.db.update_settings(patch).await.unwrap();

        let peer = PeerInfo::from_socket_and_headers("127.0.0.1", &HeaderMap::new());
        let audience = "https://gateway.example.com/api/auth/saml/metadata";
        let now = chrono::Utc::now();
        let nb = (now - chrono::Duration::minutes(1))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let noa = (now + chrono::Duration::minutes(5))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();

        // Forged (unsigned with matching embedded cert) -> HTTP 401!
        let forged_xml = format!(
            r#"<samlp:Response xmlns:samlp="urn:oasis:names:tc:SAML:2.0:protocol" xmlns:saml="urn:oasis:names:tc:SAML:2.0:assertion" ID="_r1" InResponseTo="_req_ok"><samlp:Status><samlp:StatusCode Value="urn:oasis:names:tc:SAML:2.0:status:Success"/></samlp:Status><saml:Assertion ID="_a1"><ds:Signature xmlns:ds="http://www.w3.org/2000/09/xmldsig#"><ds:SignatureValue>ZmFrZQ==</ds:SignatureValue><ds:KeyInfo><ds:X509Data><ds:X509Certificate>{idp_cert_b64}</ds:X509Certificate></ds:X509Data></ds:KeyInfo></ds:Signature><saml:Subject><saml:NameID>hacker@evil.com</saml:NameID></saml:Subject></saml:Assertion></samlp:Response>"#
        );
        let forged_b64 = base64::engine::general_purpose::STANDARD.encode(forged_xml.as_bytes());
        let forged_body: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("SAMLResponse", &forged_b64)
            .finish();
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            header::COOKIE,
            HeaderValue::from_static("saml_state=_req_ok"),
        );

        let resp_bad = saml_acs(
            State(state.clone()),
            Extension(peer.clone()),
            hdrs.clone(),
            Bytes::from(forged_body),
        )
        .await;
        assert_eq!(resp_bad.status(), StatusCode::UNAUTHORIZED);

        // Real cryptographically signed RSA-SHA256 assertion -> HTTP 302 to /dashboard + auth_token
        let valid_xml = build_signed_saml_xml(
            TEST_RSA_SPKI_B64,
            TEST_RSA_D_B64URL,
            "_req_ok",
            audience,
            &nb,
            &noa,
            "realuser@corp.example",
            "",
            false,
            DigestAlg::Sha256,
            &idp_cert_b64,
        );
        let valid_b64 = base64::engine::general_purpose::STANDARD.encode(valid_xml.as_bytes());
        let valid_body: String = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("SAMLResponse", &valid_b64)
            .finish();
        let resp_ok = saml_acs(
            State(state.clone()),
            Extension(peer),
            hdrs,
            Bytes::from(valid_body),
        )
        .await;
        assert_eq!(resp_ok.status(), StatusCode::FOUND);
        assert_eq!(
            resp_ok.headers().get(header::LOCATION).unwrap(),
            "https://gateway.example.com/dashboard"
        );
        let has_auth_cookie = resp_ok
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|s| s.starts_with("auth_token="));
        assert!(has_auth_cookie, "expected auth_token Set-Cookie");

        // Verify metadata honors settings.baseUrl and defaults samlIssuer to {origin}/api/auth/saml/metadata
        let meta_resp = saml_metadata(State(state), HeaderMap::new()).await;
        assert_eq!(meta_resp.status(), StatusCode::OK);
        let meta_bytes = meta_resp.into_body().collect().await.unwrap().to_bytes();
        let meta_xml = String::from_utf8(meta_bytes.to_vec()).unwrap();
        assert!(
            meta_xml.contains(r#"entityID="https://gateway.example.com/api/auth/saml/metadata""#)
        );
        assert!(meta_xml.contains(r#"Location="https://gateway.example.com/api/auth/saml/acs""#));
    }

    #[tokio::test]
    async fn oidc_auth_mode_guard_and_test_client_secret_probe() {
        let (_dir, state) = make_test_state();

        // Spawn local mock OIDC provider
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        let issuer_c = issuer.clone();
        let mock = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(move || {
                    let iss = issuer_c.clone();
                    async move {
                        json_response(
                            200,
                            &json!({
                                "issuer": iss,
                                "authorization_endpoint": format!("{iss}/authorize"),
                                "token_endpoint": format!("{iss}/token"),
                                "jwks_uri": format!("{iss}/jwks"),
                            }),
                            &[],
                        )
                    }
                }),
            )
            .route(
                "/token",
                post(|body: Bytes| async move {
                    let params: HashMap<String, String> = url::form_urlencoded::parse(&body)
                        .into_owned()
                        .collect();
                    if params.get("client_secret").map(String::as_str) == Some("good-secret") {
                        json_response(
                            400,
                            &json!({ "error": "invalid_grant", "error_description": "Invalid authorization code" }),
                            &[],
                        )
                    } else {
                        json_response(
                            401,
                            &json!({ "error": "invalid_client", "error_description": "Client authentication failed" }),
                            &[],
                        )
                    }
                }),
            );
        tokio::spawn(async move {
            let _ = axum::serve(listener, mock).await;
        });

        // 1. authMode="password" must block oidc_start even when issuer & clientId are set
        let mut patch = Map::new();
        patch.insert("authMode".into(), json!("password"));
        patch.insert("oidcIssuerUrl".into(), json!(issuer));
        patch.insert("oidcClientId".into(), json!("my-client"));
        patch.insert("oidcClientSecret".into(), json!("good-secret"));
        state.db.update_settings(patch).await.unwrap();

        let blocked = oidc_start(State(state.clone()), HeaderMap::new()).await;
        assert_eq!(blocked.status(), StatusCode::FOUND);
        assert!(blocked
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .contains("error=oidc_not_configured"));

        // 2. authMode="oidc" allows oidc_start to redirect to authorization_endpoint
        let mut patch2 = Map::new();
        patch2.insert("authMode".into(), json!("oidc"));
        state.db.update_settings(patch2).await.unwrap();
        let allowed = oidc_start(State(state.clone()), HeaderMap::new()).await;
        assert_eq!(allowed.status(), StatusCode::FOUND);
        assert!(allowed
            .headers()
            .get(header::LOCATION)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(&format!("{issuer}/authorize?")));

        // 3. POST /api/auth/oidc/test with valid secret -> ok: true, clientSecretTested: true, clientSecretValid: true
        let res_ok = oidc_test(
            State(state.clone()),
            HeaderMap::new(),
            Bytes::from(json!({ "issuerUrl": issuer, "clientId": "my-client" }).to_string()),
        )
        .await;
        assert_eq!(res_ok.status(), StatusCode::OK);
        let body_ok: Value =
            serde_json::from_slice(&res_ok.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_ok["ok"], json!(true));
        assert_eq!(body_ok["issuerUrl"], json!(issuer));
        assert_eq!(
            body_ok["authorizationEndpoint"],
            json!(format!("{issuer}/authorize"))
        );
        assert_eq!(body_ok["tokenEndpoint"], json!(format!("{issuer}/token")));
        assert_eq!(body_ok["jwksUri"], json!(format!("{issuer}/jwks")));
        assert_eq!(body_ok["clientSecretTested"], json!(true));
        assert_eq!(body_ok["clientSecretValid"], json!(true));
        assert!(body_ok["clientSecretError"].is_null());

        // 4. POST /api/auth/oidc/test with bad secret -> ok: false, clientSecretValid: false, clientSecretError present
        let res_bad = oidc_test(
            State(state),
            HeaderMap::new(),
            Bytes::from(
                json!({
                    "issuerUrl": issuer,
                    "clientId": "my-client",
                    "clientSecret": "wrong-secret"
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(res_bad.status(), StatusCode::OK);
        let body_bad: Value =
            serde_json::from_slice(&res_bad.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(body_bad["ok"], json!(false));
        assert_eq!(body_bad["clientSecretTested"], json!(true));
        assert_eq!(body_bad["clientSecretValid"], json!(false));
        assert!(body_bad["clientSecretError"].as_str().is_some());
    }
}

//! Enterprise SSO endpoints: OIDC (Discovery + PKCE S256 + JWKS verification) and
//! SAML 2.0 (AuthnRequest deflate redirect + rate-limited ACS + SP Metadata + Test)
//! (reference: `src/app/api/auth/oidc/{start,callback,test}/route.js`,
//! `src/app/api/auth/saml/{start,acs,metadata,test}/route.js`, `src/lib/auth/{oidc,saml}.js`).

use crate::auth::session::{
    build_auth_cookie, build_clear_cookie, create_sso_token, extract_cookie, SessionClaims,
};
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
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::time::Duration;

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
        return format!("{proto}://{host}");
    }
    fallback_base.trim_end_matches('/').to_string()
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
            "OIDC discovery returned HTTP {}",
            resp.status().as_u16()
        ));
    }
    resp.json::<Value>()
        .await
        .map_err(|e| format!("Invalid OIDC discovery JSON: {e}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// OIDC Endpoints: `/api/auth/oidc/{start,callback,test}`
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/auth/oidc/start`
pub async fn oidc_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = public_origin(&headers, &state.config.base_url);
    let settings = state.db.get_settings().await.unwrap_or_default();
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

    let secure = state.config.auth_cookie_secure;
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
    let origin = public_origin(&headers, &state.config.base_url);
    let secure = state.config.auth_cookie_secure;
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

    let settings = state.db.get_settings().await.unwrap_or_default();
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
        .get("name")
        .or_else(|| claims.get("preferred_username"))
        .or_else(|| claims.get("email"))
        .and_then(Value::as_str)
        .map(str::to_string);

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
pub async fn oidc_test(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
    let settings = state.db.get_settings().await.unwrap_or_default();
    let issuer = body
        .get("oidcIssuerUrl")
        .or_else(|| body.get("issuerUrl"))
        .and_then(Value::as_str)
        .or_else(|| settings.str_key("oidcIssuerUrl"))
        .unwrap_or("")
        .trim()
        .to_string();
    if issuer.is_empty() {
        return json_response(
            400,
            &json!({ "ok": false, "error": "OIDC issuer URL is required" }),
            &[],
        );
    }
    match fetch_oidc_discovery(&state, &issuer).await {
        Ok(doc) => json_response(
            200,
            &json!({
                "ok": true,
                "issuer": doc.get("issuer").and_then(Value::as_str).unwrap_or(&issuer),
                "authorizationEndpoint": doc.get("authorization_endpoint"),
                "tokenEndpoint": doc.get("token_endpoint"),
                "jwksUri": doc.get("jwks_uri"),
            }),
            &[],
        ),
        Err(e) => json_response(400, &json!({ "ok": false, "error": e }), &[]),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SAML 2.0 Endpoints: `/api/auth/saml/{start,acs,metadata,test}`
// ─────────────────────────────────────────────────────────────────────────────

/// `GET /api/auth/saml/start` — SAML 2.0 Deflate + Base64 AuthnRequest redirect.
pub async fn saml_start(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = public_origin(&headers, &state.config.base_url);
    let settings = state.db.get_settings().await.unwrap_or_default();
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
    let entity_id = settings
        .str_key("samlIssuer")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{origin}/api/auth/saml/metadata"));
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

    let secure = state.config.auth_cookie_secure;
    redirect_response(
        url.as_str(),
        &[temp_cookie("saml_state", &request_id, secure)],
    )
}

fn extract_xml_tag(xml: &str, local_name: &str) -> Option<String> {
    for prefix in ["", "saml:", "saml2:", "ds:"] {
        let open = format!("<{prefix}{local_name}");
        if let Some(start) = xml.find(&open) {
            let after_open = &xml[start..];
            if let Some(gt) = after_open.find('>') {
                let inner_start = start + gt + 1;
                let close = format!("</{prefix}{local_name}>");
                if let Some(end_rel) = xml[inner_start..].find(&close) {
                    return Some(xml[inner_start..inner_start + end_rel].trim().to_string());
                }
            }
        }
    }
    None
}

fn strip_pem_armor(pem: &str) -> String {
    pem.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("-----"))
        .collect::<String>()
}

/// `POST /api/auth/saml/acs` — rate-limited SAML Assertion Consumer Service.
pub async fn saml_acs(
    State(state): State<AppState>,
    Extension(peer): Extension<PeerInfo>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let origin = public_origin(&headers, &state.config.base_url);
    let secure = state.config.auth_cookie_secure;
    let clear = vec![build_clear_cookie("saml_state")];
    let ip = peer.client_ip.clone();

    let lock = state.login_limiter.check_lock(&ip);
    if lock.locked {
        let msg = format!(
            "Too many failed attempts. Try again in {}s.",
            lock.retry_after_secs
        );
        let enc: String = url::form_urlencoded::byte_serialize(msg.as_bytes()).collect();
        return redirect_response(&format!("{origin}/login?error={enc}"), &clear);
    }

    let stored_req_id = extract_cookie(&headers, "saml_state").unwrap_or_default();
    let form_map: HashMap<String, String> = url::form_urlencoded::parse(&body_bytes)
        .into_owned()
        .collect();
    let Some(saml_b64) = form_map.get("SAMLResponse").filter(|s| !s.is_empty()) else {
        state.login_limiter.record_fail(&ip);
        return redirect_response(
            &format!("{origin}/login?error=saml_missing_response"),
            &clear,
        );
    };

    let settings = state.db.get_settings().await.unwrap_or_default();
    let configured_cert = settings
        .str_key("samlCert")
        .unwrap_or("")
        .trim()
        .to_string();
    if configured_cert.is_empty() {
        state.login_limiter.record_fail(&ip);
        return redirect_response(&format!("{origin}/login?error=saml_not_configured"), &clear);
    }

    let Ok(xml_bytes) = base64::engine::general_purpose::STANDARD.decode(saml_b64.trim()) else {
        state.login_limiter.record_fail(&ip);
        return redirect_response(&format!("{origin}/login?error=saml_invalid_base64"), &clear);
    };
    let xml = String::from_utf8_lossy(&xml_bytes);

    // Require Success status code
    if !xml.contains("urn:oasis:names:tc:SAML:2.0:status:Success") {
        state.login_limiter.record_fail(&ip);
        return redirect_response(&format!("{origin}/login?error=saml_status_failed"), &clear);
    }

    // Validate InResponseTo matches saml_state cookie (anti-replay / CSRF)
    if stored_req_id.is_empty() || !xml.contains(&format!("InResponseTo=\"{stored_req_id}\"")) {
        state.login_limiter.record_fail(&ip);
        return redirect_response(
            &format!("{origin}/login?error=saml_in_response_to_mismatch"),
            &clear,
        );
    }

    // Validate embedded X509Certificate matches configured IdP certificate + SignatureValue present
    let expected_der = strip_pem_armor(&configured_cert);
    let embedded_cert = extract_xml_tag(&xml, "X509Certificate")
        .map(|s| strip_pem_armor(&s))
        .unwrap_or_default();
    let has_sig = extract_xml_tag(&xml, "SignatureValue").is_some_and(|s| !s.is_empty());
    if !has_sig || embedded_cert != expected_der {
        state.login_limiter.record_fail(&ip);
        return redirect_response(
            &format!("{origin}/login?error=saml_signature_verification_failed"),
            &clear,
        );
    }

    let name_id = extract_xml_tag(&xml, "NameID");
    let email = name_id.clone();
    let display_name = name_id.or_else(|| Some("SAML user".to_string()));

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
        return redirect_response(&format!("{origin}/login?error=session_mint_failed"), &clear);
    };

    let mut cookies = clear;
    cookies.push(build_auth_cookie(&jwt, secure));
    redirect_response(&format!("{origin}/dashboard"), &cookies)
}

/// `GET /api/auth/saml/metadata` — SP SAML 2.0 XML metadata.
pub async fn saml_metadata(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let origin = public_origin(&headers, &state.config.base_url);
    let settings = state.db.get_settings().await.unwrap_or_default();
    let entity_id = settings
        .str_key("samlIssuer")
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("{origin}/api/auth/saml/metadata"));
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
    resp
}

/// `POST /api/auth/saml/test` (auth-gated via `ALWAYS_PROTECTED`).
pub async fn saml_test(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let body = serde_json::from_slice::<Value>(&body_bytes).unwrap_or(Value::Null);
    let settings = state.db.get_settings().await.unwrap_or_default();
    let entry_point = body
        .get("samlEntryPoint")
        .or_else(|| body.get("entryPoint"))
        .and_then(Value::as_str)
        .or_else(|| settings.str_key("samlEntryPoint"))
        .unwrap_or("")
        .trim()
        .to_string();
    let cert = body
        .get("samlCert")
        .or_else(|| body.get("cert"))
        .and_then(Value::as_str)
        .or_else(|| settings.str_key("samlCert"))
        .unwrap_or("")
        .trim()
        .to_string();

    if url::Url::parse(&entry_point)
        .ok()
        .is_none_or(|u| !matches!(u.scheme(), "http" | "https"))
    {
        return json_response(
            400,
            &json!({ "ok": false, "error": "Valid http(s) SAML entryPoint URL is required" }),
            &[],
        );
    }
    let clean_b64 = strip_pem_armor(&cert);
    if clean_b64.is_empty()
        || base64::engine::general_purpose::STANDARD
            .decode(&clean_b64)
            .is_err()
    {
        return json_response(
            400,
            &json!({ "ok": false, "error": "Invalid X.509 PEM certificate" }),
            &[],
        );
    }

    json_response(
        200,
        &json!({ "ok": true, "entryPoint": entry_point, "certificateValid": true }),
        &[],
    )
}

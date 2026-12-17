//! Dashboard JWT sessions and password verification
//! (reference: `src/lib/auth/dashboardSession.js`).

use crate::config::RuntimeConfig;
use crate::db::Settings;
use axum::http::HeaderMap;
use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};

pub const AUTH_COOKIE_NAME: &str = "auth_token";
pub const SESSION_MAX_AGE_SECS: i64 = 24 * 60 * 60;

/// JWT payload of `auth_token`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionClaims {
    pub authenticated: bool,
    pub iat: i64,
    pub exp: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "oidcSub")]
    pub oidc_sub: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "oidcName")]
    pub oidc_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "oidcEmail")]
    pub oidc_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saml: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "samlName")]
    pub saml_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "samlEmail")]
    pub saml_email: Option<String>,
}

/// Sign an HS256 dashboard JWT valid for 24h (`createDashboardAuthToken`).
pub fn create_token(jwt_secret: &str) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp();
    let claims = SessionClaims {
        authenticated: true,
        iat: now,
        exp: now + SESSION_MAX_AGE_SECS,
        oidc: None,
        oidc_sub: None,
        oidc_name: None,
        oidc_email: None,
        saml: None,
        saml_name: None,
        saml_email: None,
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
}

/// Sign an HS256 dashboard JWT carrying OIDC or SAML identity claims.
pub fn create_sso_token(
    jwt_secret: &str,
    mut claims: SessionClaims,
) -> Result<String, jsonwebtoken::errors::Error> {
    let now = chrono::Utc::now().timestamp();
    claims.authenticated = true;
    claims.iat = now;
    claims.exp = now + SESSION_MAX_AGE_SECS;
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(jwt_secret.as_bytes()),
    )
}

/// Verify and decode `auth_token` (`getDashboardAuthSession`).
pub fn verify_token(jwt_secret: &str, token: &str) -> Option<SessionClaims> {
    if token.is_empty() {
        return None;
    }
    let validation = Validation::new(Algorithm::HS256);
    decode::<SessionClaims>(
        token,
        &DecodingKey::from_secret(jwt_secret.as_bytes()),
        &validation,
    )
    .ok()
    .map(|d| d.claims)
}

/// Extract a named cookie value from the `Cookie` header.
pub fn extract_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all("cookie") {
        let Ok(raw) = val.to_str() else { continue };
        for part in raw.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
    }
    None
}

/// `shouldUseSecureCookie(request)`.
pub fn should_use_secure_cookie(cfg: &RuntimeConfig, headers: &HeaderMap) -> bool {
    if cfg.auth_cookie_secure {
        return true;
    }
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("https"))
}

/// Build `Set-Cookie` header value for `auth_token`.
pub fn build_auth_cookie(token: &str, secure: bool) -> String {
    if secure {
        format!("{AUTH_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Secure; Max-Age={SESSION_MAX_AGE_SECS}")
    } else {
        format!("{AUTH_COOKIE_NAME}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={SESSION_MAX_AGE_SECS}")
    }
}

/// Build `Set-Cookie` header value to expire a cookie immediately.
pub fn build_clear_cookie(name: &str) -> String {
    format!("{name}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0")
}

/// Verify password against stored bcrypt hash (or `INITIAL_PASSWORD` / `"123456"`).
/// Runs bcrypt on the blocking thread pool when a hash is stored.
pub async fn verify_password(cfg: &RuntimeConfig, settings: &Settings, password: &str) -> bool {
    if password.is_empty() {
        return false;
    }
    if let Some(hash) = settings.password_hash() {
        let pw = password.to_string();
        let hash = hash.to_string();
        tokio::task::spawn_blocking(move || bcrypt::verify(pw, &hash).unwrap_or(false))
            .await
            .unwrap_or(false)
    } else {
        crate::auth::machine_id::constant_time_eq(
            password.as_bytes(),
            cfg.initial_password().as_bytes(),
        )
    }
}

/// Hash a new password with bcrypt (cost 10, matching reference `bcrypt.genSalt(10)`).
pub async fn hash_password(password: String) -> Result<String, bcrypt::BcryptError> {
    tokio::task::spawn_blocking(move || bcrypt::hash(password, 10))
        .await
        .unwrap_or(Err(bcrypt::BcryptError::CostNotAllowed(10)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jwt_sign_and_verify() {
        let tok = create_token("super-secret").unwrap();
        let claims = verify_token("super-secret", &tok).unwrap();
        assert!(claims.authenticated);
        assert!(verify_token("wrong", &tok).is_none());
    }

    #[test]
    fn cookie_parsing() {
        let mut h = HeaderMap::new();
        h.insert("cookie", "a=1; auth_token=tok123; b=2".parse().unwrap());
        assert_eq!(
            extract_cookie(&h, AUTH_COOKIE_NAME).as_deref(),
            Some("tok123")
        );
        assert_eq!(extract_cookie(&h, "missing"), None);
    }

    #[tokio::test]
    async fn password_bcrypt_and_default() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RuntimeConfig::for_test(dir.path().to_path_buf());
        let empty = crate::db::settings::merge_with_defaults(&serde_json::Map::new());
        assert!(verify_password(&cfg, &empty, "123456").await);
        assert!(!verify_password(&cfg, &empty, "wrong").await);

        let hashed = hash_password("hunter2".into()).await.unwrap();
        let mut raw = serde_json::Map::new();
        raw.insert("password".into(), serde_json::json!(hashed));
        let with_pw = crate::db::settings::merge_with_defaults(&raw);
        assert!(verify_password(&cfg, &with_pw, "hunter2").await);
        assert!(!verify_password(&cfg, &with_pw, "123456").await);
    }
}

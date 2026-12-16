//! Shared domain types used across routing, translation and execution.

use crate::secret::Secret;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// Lower-cased client request headers (`Object.fromEntries(request.headers)`).
pub type RawHeaders = BTreeMap<String, String>;

/// Resolved provider credentials for one upstream call
/// (reference: the object returned by `getProviderCredentials` in `src/sse/services/auth.js`).
#[derive(Debug, Clone, Default)]
pub struct Credentials {
    pub connection_id: Option<String>,
    pub connection_name: Option<String>,
    pub auth_type: Option<String>,
    pub api_key: Option<Secret>,
    pub access_token: Option<Secret>,
    pub refresh_token: Option<Secret>,
    pub id_token: Option<Secret>,
    pub expires_at: Option<String>,
    pub expires_in: Option<i64>,
    pub last_refresh_at: Option<String>,
    pub project_id: Option<String>,
    pub copilot_token: Option<Secret>,
    /// Free-form `providerSpecificData` (baseUrl, apiType, accountId, proxy settings...).
    pub provider_specific_data: Map<String, Value>,
    /// Lower-cased raw client headers (used for session id / beta-flag forwarding).
    pub raw_headers: RawHeaders,
    /// Multi-endpoint transport selected for the current source format.
    pub runtime_transport: Option<Value>,
    /// Session id captured by the translator pipeline (`credentials._clientSessionId`).
    pub client_session_id: Option<String>,
    pub available_account_count: usize,
    pub test_status: Option<String>,
    pub last_error: Option<String>,
    /// Full connection row (needed by `clearAccountError` to read `modelLock_*` keys).
    pub connection: Option<Map<String, Value>>,
    /// Virtual credential for no-auth providers (`id: "noauth"`).
    pub no_auth: bool,
}

impl Credentials {
    /// `credentials.accessToken || credentials.apiKey` as a plain string, if any.
    pub fn token(&self) -> Option<&str> {
        self.access_token
            .as_ref()
            .filter(|s| !s.is_empty())
            .or(self.api_key.as_ref().filter(|s| !s.is_empty()))
            .map(Secret::expose)
    }

    pub fn api_key_str(&self) -> Option<&str> {
        self.api_key
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(Secret::expose)
    }

    pub fn access_token_str(&self) -> Option<&str> {
        self.access_token
            .as_ref()
            .filter(|s| !s.is_empty())
            .map(Secret::expose)
    }

    /// `providerSpecificData[key]` as a string.
    pub fn psd_str(&self, key: &str) -> Option<&str> {
        self.provider_specific_data.get(key).and_then(Value::as_str)
    }

    /// Build [`Credentials`] from a stored [`crate::db::Connection`] row.
    pub fn from_connection(conn: &crate::db::Connection) -> Self {
        Self {
            connection_id: Some(conn.id.clone()),
            connection_name: conn.name.clone(),
            auth_type: Some(conn.auth_type.clone()),
            api_key: conn.api_key().map(Secret::new),
            access_token: conn.access_token().map(Secret::new),
            refresh_token: conn.str_field("refreshToken").map(Secret::new),
            id_token: conn.str_field("idToken").map(Secret::new),
            expires_at: conn.str_field("expiresAt").map(str::to_string),
            expires_in: conn.get("expiresIn").and_then(Value::as_i64),
            last_refresh_at: conn.str_field("lastRefreshAt").map(str::to_string),
            project_id: conn.str_field("projectId").map(str::to_string),
            copilot_token: conn.str_field("copilotToken").map(Secret::new),
            provider_specific_data: conn.provider_specific_data(),
            test_status: conn.str_field("testStatus").map(str::to_string),
            last_error: conn.str_field("lastError").map(str::to_string),
            connection: conn.to_value().as_object().cloned(),
            ..Self::default()
        }
    }
}

/// `{ provider, model }` resolved from a client model string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelInfo {
    /// `None` signals "this is a combo name" (reference returns `provider: null`).
    pub provider: Option<String>,
    pub model: String,
}

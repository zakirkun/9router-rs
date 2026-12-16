//! Database export & import endpoints: `GET/POST /api/settings/database`
//! (reference: `src/app/api/settings/database/route.js`).

use crate::auth::machine_id::CLI_TOKEN_HEADER;
use crate::auth::session::verify_password;
use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use serde_json::{json, Value};

const PASSWORD_HEADER: &str = "x-9r-password";

fn has_valid_cli_token(state: &AppState, headers: &HeaderMap) -> bool {
    headers
        .get(CLI_TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|tok| state.machine.verify_cli_token(tok))
}

/// `GET /api/settings/database` — export full database JSON (password header or CLI token).
pub async fn export_database(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if !has_valid_cli_token(&state, &headers) {
        let pw = headers
            .get(PASSWORD_HEADER)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let settings = state.db.get_settings().await.unwrap_or_default();
        if !verify_password(&state.config, &settings, pw).await {
            return json_response(401, &json!({ "error": "Invalid password" }), &[]);
        }
    }
    match state.db.export_db().await {
        Ok(payload) => json_response(
            200,
            &payload,
            &[("cache-control".to_string(), "no-store".to_string())],
        ),
        Err(_) => json_response(500, &json!({ "error": "Failed to export database" }), &[]),
    }
}

/// `POST /api/settings/database` — restore full database JSON (password field or CLI token).
pub async fn import_database(
    State(state): State<AppState>,
    headers: HeaderMap,
    body_bytes: Bytes,
) -> Response {
    let Ok(Value::Object(mut obj)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let password = obj
        .remove("password")
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();

    if !has_valid_cli_token(&state, &headers) {
        let settings = state.db.get_settings().await.unwrap_or_default();
        if !verify_password(&state.config, &settings, &password).await {
            return json_response(401, &json!({ "error": "Invalid password" }), &[]);
        }
    }

    match state.db.import_db(Value::Object(obj)).await {
        Ok(_) => {
            if let Ok(settings) = state.db.get_settings().await {
                state.http.apply_settings_proxy(&settings);
            }
            state.combo_rotation.reset(None);
            json_response(200, &json!({ "success": true }), &[])
        }
        Err(e) => json_response(400, &json!({ "error": e.to_string() }), &[]),
    }
}

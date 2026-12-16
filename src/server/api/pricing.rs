//! Model pricing override endpoints: `GET/PATCH/DELETE /api/pricing`
//! (reference: `src/app/api/pricing/route.js`).

use crate::error::json_response;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{json, Value};

const VALID_PRICING_FIELDS: &[&str] = &[
    "input",
    "output",
    "cached",
    "reasoning",
    "cache_creation",
    "cache_creation_1h",
];

/// `GET /api/pricing` — merged default + user pricing overrides.
pub async fn get_pricing(State(state): State<AppState>) -> Response {
    match state.db.get_pricing().await {
        Ok(p) => json_response(200, &p, &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch pricing" }), &[]),
    }
}

/// `PATCH /api/pricing` — merge user pricing overrides into SQLite `kv` (`pricing` scope).
pub async fn patch_pricing(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(Value::Object(body)) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid pricing data format" }), &[]);
    };

    for (provider, models_val) in &body {
        let Some(models_obj) = models_val.as_object() else {
            return json_response(
                400,
                &json!({ "error": format!("Invalid pricing for provider: {provider}") }),
                &[],
            );
        };
        for (model, rate_val) in models_obj {
            let Some(rate_obj) = rate_val.as_object() else {
                return json_response(
                    400,
                    &json!({ "error": format!("Invalid pricing for model: {provider}/{model}") }),
                    &[],
                );
            };
            for (field, num_val) in rate_obj {
                if !VALID_PRICING_FIELDS.contains(&field.as_str()) {
                    return json_response(
                        400,
                        &json!({ "error": format!("Invalid pricing field: {field} for {provider}/{model}") }),
                        &[],
                    );
                }
                let ok = num_val.as_f64().is_some_and(|n| n.is_finite() && n >= 0.0);
                if !ok {
                    return json_response(
                        400,
                        &json!({ "error": format!("Invalid pricing value for {field} in {provider}/{model}: must be non-negative number") }),
                        &[],
                    );
                }
            }
        }
    }

    match state.db.update_pricing(body).await {
        Ok(updated) => json_response(200, &Value::Object(updated), &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to update pricing" }), &[]),
    }
}

#[derive(Deserialize)]
pub struct DeletePricingQuery {
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// `DELETE /api/pricing[?provider=xxx[&model=yyy]]`.
pub async fn delete_pricing(
    State(state): State<AppState>,
    Query(q): Query<DeletePricingQuery>,
) -> Response {
    let provider = q.provider.filter(|s| !s.is_empty());
    let model = q.model.filter(|s| !s.is_empty());
    let res = match (provider.as_deref(), model.as_deref()) {
        (Some(p), m) => state.db.reset_pricing(p, m).await.map(|_| ()),
        (None, _) => state.db.reset_all_pricing().await,
    };
    if res.is_err() {
        return json_response(500, &json!({ "error": "Failed to reset pricing" }), &[]);
    }
    match state.db.get_pricing().await {
        Ok(p) => json_response(200, &p, &[]),
        Err(_) => json_response(500, &json!({ "error": "Failed to fetch pricing" }), &[]),
    }
}

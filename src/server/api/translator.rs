//! Live 3-step request translation debugger endpoint (`POST /api/translator/translate`)
//! (reference: `src/app/api/translator/translate/route.js`).

use crate::error::json_response;
use crate::executor::{get_target_format, DefaultExecutor};
use crate::formats::{detect_format, Format};
use crate::registry;
use crate::routing::model::get_model_info;
use crate::state::AppState;
use crate::translator::{translate_request, RequestCtx, TranslateRequestArgs};
use crate::types::Credentials;
use axum::body::Bytes;
use axum::extract::State;
use axum::response::Response;
use serde_json::{json, Map, Value};

/// `POST /api/translator/translate` — inspect step 1 (format detection), step 2 (to OpenAI pivot),
/// or step 3 (to target wire format + executor URL & redacted headers).
pub async fn translate_step(State(state): State<AppState>, body_bytes: Bytes) -> Response {
    let Ok(payload) = serde_json::from_slice::<Value>(&body_bytes) else {
        return json_response(400, &json!({ "error": "Invalid JSON body" }), &[]);
    };
    let step = payload.get("step").and_then(Value::as_u64).unwrap_or(1);
    let Some(body) = payload.get("body").cloned() else {
        return json_response(400, &json!({ "error": "Missing body" }), &[]);
    };

    let raw_model = body
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| payload.get("model").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    let model_info = get_model_info(&state.db, &raw_model).await.ok();
    let provider = payload
        .get("provider")
        .and_then(Value::as_str)
        .map(registry::resolve_provider_alias)
        .or_else(|| model_info.as_ref().and_then(|i| i.provider.clone()))
        .unwrap_or_else(|| "openai".to_string());
    let model = model_info
        .map(|i| i.model)
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| {
            raw_model
                .split_once('/')
                .map(|(_, m)| m.to_string())
                .unwrap_or(raw_model)
        });

    let source_format = payload
        .get("sourceFormat")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Format>().ok())
        .unwrap_or_else(|| detect_format(&body));
    let target_format = payload
        .get("targetFormat")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<Format>().ok())
        .unwrap_or_else(|| get_target_format(&provider, None));
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let alias = registry::provider_alias(&provider);
    let strip_list = registry::models::get_model_strip(&alias, &model);

    match step {
        1 => json_response(
            200,
            &json!({
                "step": 1,
                "provider": provider,
                "model": model,
                "sourceFormat": source_format.as_str(),
                "targetFormat": target_format.as_str(),
                "stream": stream,
            }),
            &[],
        ),
        2 => {
            let ctx = RequestCtx::new(Some(&provider));
            let res = translate_request(
                body,
                TranslateRequestArgs {
                    source: source_format,
                    target: Format::OpenAi,
                    model: &model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            );
            match res {
                Ok(out) => json_response(
                    200,
                    &json!({
                        "step": 2,
                        "provider": provider,
                        "model": model,
                        "sourceFormat": source_format.as_str(),
                        "intermediateFormat": "openai",
                        "result": out.body,
                    }),
                    &[],
                ),
                Err(e) => json_response(400, &json!({ "error": e.to_string() }), &[]),
            }
        }
        3 => {
            let ctx = RequestCtx::new(Some(&provider));
            let res = translate_request(
                body,
                TranslateRequestArgs {
                    source: source_format,
                    target: target_format,
                    model: &model,
                    stream,
                    strip_list: &strip_list,
                    ctx,
                },
            );
            match res {
                Ok(out) => {
                    let executor = DefaultExecutor::new(&provider);
                    let dummy_creds = Credentials::default();
                    let url = executor
                        .build_url(&model, stream, 0, &dummy_creds)
                        .unwrap_or_default();
                    let transformed = executor.transform_request(
                        &model,
                        out.body.clone(),
                        stream,
                        &dummy_creds,
                        &url,
                    );
                    let raw_headers =
                        executor.build_headers(&dummy_creds, stream, &model, &transformed, None);
                    let mut safe_headers = Map::new();
                    for (k, v) in raw_headers {
                        let lower = k.to_ascii_lowercase();
                        if lower.contains("authorization")
                            || lower.contains("api-key")
                            || lower.contains("token")
                            || lower.contains("cookie")
                        {
                            safe_headers.insert(k, json!("[REDACTED]"));
                        } else {
                            safe_headers.insert(k, json!(v));
                        }
                    }
                    json_response(
                        200,
                        &json!({
                            "step": 3,
                            "provider": provider,
                            "model": model,
                            "sourceFormat": source_format.as_str(),
                            "targetFormat": target_format.as_str(),
                            "url": url,
                            "headers": Value::Object(safe_headers),
                            "result": transformed,
                        }),
                        &[],
                    )
                }
                Err(e) => json_response(400, &json!({ "error": e.to_string() }), &[]),
            }
        }
        _ => json_response(
            400,
            &json!({ "error": "Invalid step; must be 1, 2, or 3" }),
            &[],
        ),
    }
}

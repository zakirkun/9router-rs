//! Combo routing: fallback & sticky round-robin rotation
//! (reference: `open-sse/services/combo.js`).

use crate::error::{format_retry_after, json_response, unavailable_response};
use crate::routing::fallback::check_fallback_error;
use crate::routing::model::parse_model;
use crate::translator::formats::claude::classify_claude_error;
use crate::util::parse_iso_ms;
use axum::body::Body;
use axum::response::Response;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Default)]
struct RotationEntry {
    index: usize,
    consecutive_use_count: usize,
}

/// In-memory sticky round-robin rotation state per combo name (`comboRotationState`).
#[derive(Debug, Default)]
pub struct ComboRotationState {
    map: Mutex<HashMap<String, RotationEntry>>,
}

impl ComboRotationState {
    pub fn new() -> Self {
        Self::default()
    }

    /// `getRotatedModels(models, comboName, strategy, stickyLimit)`.
    pub fn get_rotated_models(
        &self,
        models: &[String],
        combo_name: Option<&str>,
        strategy: &str,
        sticky_limit: usize,
    ) -> Vec<String> {
        if models.len() <= 1 || strategy != "round-robin" {
            return models.to_vec();
        }
        let key = combo_name.unwrap_or("__default__").to_string();
        let limit = sticky_limit.max(1);
        let Ok(mut guard) = self.map.lock() else {
            return models.to_vec();
        };
        let state = guard.get(&key).copied().unwrap_or_default();
        let current_idx = state.index % models.len();
        let mut rotated = Vec::with_capacity(models.len());
        rotated.extend_from_slice(&models[current_idx..]);
        rotated.extend_from_slice(&models[..current_idx]);

        let next_count = state.consecutive_use_count + 1;
        let next = if next_count >= limit {
            RotationEntry {
                index: (current_idx + 1) % models.len(),
                consecutive_use_count: 0,
            }
        } else {
            RotationEntry {
                index: current_idx,
                consecutive_use_count: next_count,
            }
        };
        guard.insert(key, next);
        rotated
    }

    /// `resetComboRotation(comboName)`: clear one combo or all (`None`).
    pub fn reset(&self, combo_name: Option<&str>) {
        if let Ok(mut guard) = self.map.lock() {
            match combo_name {
                Some(name) => {
                    guard.remove(name);
                }
                None => guard.clear(),
            }
        }
    }
}

/// Parse `comboStickyRoundRobinLimit` from settings (`normalizeStickyLimit`).
pub fn normalize_sticky_limit(v: Option<&Value>) -> usize {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|&x| x > 0)
            .map(|x| x as usize)
            .unwrap_or(1),
        Some(Value::String(s)) => s
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|&x| x > 0)
            .unwrap_or(1),
        _ => 1,
    }
}

/// `isZeroContentResponse(data)`: detect empty 2xx JSON responses on non-final combo seats.
pub fn is_zero_content_response(data: &Value) -> bool {
    let Some(obj) = data.as_object() else {
        return false;
    };
    if let Some(Value::Array(choices)) = obj.get("choices") {
        if choices.is_empty() {
            return true;
        }
        let Some(choice) = choices.first() else {
            return true;
        };
        let msg = choice.get("message").or_else(|| choice.get("delta"));
        let has_content = match msg.and_then(|m| m.get("content")) {
            Some(Value::String(s)) => !s.trim().is_empty(),
            Some(Value::Array(a)) => !a.is_empty(),
            _ => false,
        };
        let has_tools = msg
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
            || msg
                .and_then(|m| m.get("function_call"))
                .is_some_and(|v| !v.is_null());
        let has_reasoning = msg
            .and_then(|m| m.get("reasoning_content"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let finish = choice.get("finish_reason").and_then(Value::as_str);
        let normal_finish = matches!(
            finish,
            Some("stop" | "length" | "tool_calls" | "function_call")
        );
        if !has_content
            && !has_tools
            && !has_reasoning
            && (!normal_finish || matches!(finish, Some("in_progress" | "incomplete")))
        {
            return true;
        }
    }
    if let Some(Value::Array(content)) = obj.get("content") {
        let has_content = content.iter().any(|c| {
            let t = c.get("type").and_then(Value::as_str);
            (t == Some("text")
                && c.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty()))
                || t == Some("tool_use")
        });
        let stop = obj.get("stop_reason").and_then(Value::as_str);
        if !has_content && (stop.is_none() || matches!(stop, Some("in_progress" | "incomplete"))) {
            return true;
        }
    }
    false
}

/// Execute a combo over `models` with `fallback` or `round-robin` strategy (`handleComboChat`).
pub async fn handle_combo_chat<F, Fut>(
    rotation: &ComboRotationState,
    combo_name: &str,
    models: &[String],
    strategy: &str,
    sticky_limit: usize,
    mut try_model: F,
) -> Response
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Response>,
{
    let rotated = rotation.get_rotated_models(models, Some(combo_name), strategy, sticky_limit);
    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    let mut earliest_retry_ms: Option<i64> = None;
    let mut request_scoped_resp: Option<Response> = None;

    for (idx, model_str) in rotated.iter().enumerate() {
        let is_last = idx + 1 == rotated.len();
        tracing::info!(combo = %combo_name, seat = idx + 1, total = rotated.len(), model = %model_str, "trying combo model");

        let resp = try_model(model_str.clone()).await;
        if resp.status().is_success() {
            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            // Non-streaming JSON zero-content check on non-final seat.
            if !is_last && ct.contains("application/json") {
                let (parts, body) = resp.into_parts();
                let bytes = body
                    .collect()
                    .await
                    .map(|c| c.to_bytes())
                    .unwrap_or_default();
                if let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) {
                    if is_zero_content_response(&parsed) {
                        tracing::warn!(combo = %combo_name, model = %model_str, "200 zero usable content; advancing");
                        last_error = Some("Zero usable content".into());
                        last_status = Some(200);
                        continue;
                    }
                }
                return Response::from_parts(parts, Body::from(bytes));
            }
            return resp;
        }

        // Failure response: inspect body to classify fallback vs request-scoped.
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let (parts, body) = resp.into_parts();
        let bytes = body
            .collect()
            .await
            .map(|c| c.to_bytes())
            .unwrap_or_default();
        let mut error_text = String::from_utf8_lossy(&bytes).into_owned();
        if let Ok(err_json) = serde_json::from_slice::<Value>(&bytes) {
            if let Some(m) = err_json
                .get("error")
                .and_then(|e| e.get("message").or(Some(e)))
                .or_else(|| err_json.get("message"))
            {
                error_text = match m {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
            }
            if let Some(ra) = err_json
                .get("retryAfter")
                .and_then(Value::as_str)
                .and_then(parse_iso_ms)
            {
                earliest_retry_ms = Some(earliest_retry_ms.map_or(ra, |e| e.min(ra)));
            }
        }

        let parsed = parse_model(model_str);
        let claude_err = if parsed.provider.as_deref() == Some("claude") {
            classify_claude_error(status, &error_text, Some(&headers))
        } else {
            None
        };
        let (should_fallback, cooldown_ms, request_scoped) = match claude_err {
            Some(c) => (
                !c.request_scoped,
                c.cooldown_ms.unwrap_or(0),
                c.request_scoped,
            ),
            None => {
                let d = check_fallback_error(status, &error_text, 0, parsed.provider.as_deref());
                (d.should_fallback, d.cooldown_ms, d.request_scoped)
            }
        };

        let reconstructed = Response::from_parts(parts, Body::from(bytes));
        if !should_fallback && !request_scoped {
            return reconstructed;
        }
        if request_scoped {
            last_error = Some(if error_text.is_empty() {
                status.to_string()
            } else {
                error_text
            });
            if last_status.is_none() {
                last_status = Some(status);
            }
            if request_scoped_resp.is_none() {
                request_scoped_resp = Some(reconstructed);
            }
            continue;
        }
        if cooldown_ms > 0 && cooldown_ms <= 5_000 && matches!(status, 502..=504) {
            tokio::time::sleep(std::time::Duration::from_millis(cooldown_ms as u64)).await;
        }
        last_error = Some(if error_text.is_empty() {
            status.to_string()
        } else {
            error_text
        });
        if last_status.is_none() {
            last_status = Some(status);
        }
    }

    if let Some(resp) = request_scoped_resp {
        return resp;
    }

    let msg = last_error.unwrap_or_else(|| "All combo models unavailable".into());
    let status = if msg.to_ascii_lowercase().contains("no credentials") {
        503
    } else {
        last_status.unwrap_or(503)
    };
    if let Some(ra_ms) = earliest_retry_ms {
        let now = chrono::Utc::now().timestamp_millis();
        return unavailable_response(status, &msg, ra_ms, &format_retry_after(ra_ms, now), &[]);
    }
    json_response(status, &json!({ "error": { "message": msg } }), &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::error_response;

    #[test]
    fn sticky_rotation() {
        let rot = ComboRotationState::new();
        let models = vec!["a/1".into(), "b/2".into(), "c/3".into()];
        assert_eq!(
            rot.get_rotated_models(&models, Some("x"), "fallback", 1),
            models
        );
        assert_eq!(
            rot.get_rotated_models(&models, Some("x"), "round-robin", 2)[0],
            "a/1"
        );
        assert_eq!(
            rot.get_rotated_models(&models, Some("x"), "round-robin", 2)[0],
            "a/1"
        );
        assert_eq!(
            rot.get_rotated_models(&models, Some("x"), "round-robin", 2)[0],
            "b/2"
        );
        rot.reset(Some("x"));
        assert_eq!(
            rot.get_rotated_models(&models, Some("x"), "round-robin", 2)[0],
            "a/1"
        );
    }

    #[tokio::test]
    async fn combo_falls_back_on_error_and_zero_content() {
        let rot = ComboRotationState::new();
        let models = vec!["openai/a".into(), "openai/b".into(), "openai/c".into()];
        let resp = handle_combo_chat(&rot, "c", &models, "fallback", 1, |m| async move {
            match m.as_str() {
                "openai/a" => error_response(429, "rate limit", &[]),
                "openai/b" => json_response(
                    200,
                    &json!({"choices":[{"message":{"content":""},"finish_reason":"in_progress"}]}),
                    &[],
                ),
                _ => json_response(
                    200,
                    &json!({"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}]}),
                    &[],
                ),
            }
        })
        .await;
        assert_eq!(resp.status(), 200);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["choices"][0]["message"]["content"], json!("ok"));
    }

    #[tokio::test]
    async fn combo_returns_first_request_scoped_error_when_all_fail() {
        let rot = ComboRotationState::new();
        let models = vec!["openai/a".into(), "openai/b".into()];
        let resp = handle_combo_chat(&rot, "c", &models, "fallback", 1, |m| async move {
            if m == "openai/a" {
                error_response(400, "context too long", &[])
            } else {
                error_response(503, "down", &[])
            }
        })
        .await;
        assert_eq!(resp.status(), 400);
    }
}

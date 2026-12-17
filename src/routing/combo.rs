//! Combo routing: fallback, sticky round-robin, capability auto-switch,
//! Smart (System One) session-sticky routing, and Fusion parallel synthesis
//! (reference: `open-sse/services/combo.js`, `open-sse/services/systemoneRouter.js`).

use crate::error::{format_retry_after, json_response, unavailable_response};
use crate::routing::capacity_adapter::{detect_required_capabilities, reorder_by_capabilities};
use crate::routing::fallback::check_fallback_error;
use crate::routing::model::parse_model;
use crate::stream::sse::{parse_sse_line, ParsedLine};
use crate::translator::formats::claude::classify_claude_error;
use crate::util::parse_iso_ms;
use axum::body::{Body, Bytes};
use axum::response::Response;
use futures_util::stream::FuturesUnordered;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

pub const DEFAULT_SYSTEMONE_ROUTER_MODEL: &str = "oc/jev-1.13-free";
pub const MAX_STATE_CHARS: usize = 2000;
const MAX_STICKY_SESSIONS: usize = 5000;
const STICKY_SESSION_TTL_MS: i64 = 2 * 60 * 60 * 1000; // 2 hours

const TOOL_CALL_PREFIX: &str = "[Called tools: ";
const TOOL_RESULT_PREFIX: &str = "[Tool result: ";

#[derive(Debug, Clone, Copy, Default)]
struct RotationEntry {
    index: usize,
    consecutive_use_count: usize,
}

#[derive(Debug, Clone)]
struct StickySessionEntry {
    model: String,
    last_used_ms: i64,
}

/// In-memory sticky round-robin rotation state + smart-combo session stickiness store.
#[derive(Debug, Default)]
pub struct ComboRotationState {
    map: Mutex<HashMap<String, RotationEntry>>,
    smart_sessions: Mutex<HashMap<String, StickySessionEntry>>,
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

    /// `getStickyComboModel(comboName, sessionId, models)`.
    pub fn get_sticky_model(
        &self,
        combo_name: &str,
        session_id: &str,
        models: &[String],
    ) -> Option<String> {
        if combo_name.is_empty() || session_id.is_empty() {
            return None;
        }
        let key = format!("{combo_name}:{session_id}");
        let now = chrono::Utc::now().timestamp_millis();
        let mut guard = self.smart_sessions.lock().ok()?;
        let entry = guard.get_mut(&key)?;
        if now - entry.last_used_ms > STICKY_SESSION_TTL_MS || !models.contains(&entry.model) {
            guard.remove(&key);
            return None;
        }
        entry.last_used_ms = now;
        Some(entry.model.clone())
    }

    /// `setStickyComboModel(comboName, sessionId, model)`.
    pub fn set_sticky_model(&self, combo_name: &str, session_id: &str, model: &str) {
        if combo_name.is_empty() || session_id.is_empty() || model.is_empty() {
            return;
        }
        let Ok(mut guard) = self.smart_sessions.lock() else {
            return;
        };
        let now = chrono::Utc::now().timestamp_millis();
        if guard.len() >= MAX_STICKY_SESSIONS {
            guard.retain(|_, v| now - v.last_used_ms <= STICKY_SESSION_TTL_MS);
            if guard.len() >= MAX_STICKY_SESSIONS {
                let mut pairs: Vec<(String, i64)> = guard
                    .iter()
                    .map(|(k, v)| (k.clone(), v.last_used_ms))
                    .collect();
                pairs.sort_by_key(|(_, ts)| *ts);
                for (k, _) in pairs.into_iter().take(MAX_STICKY_SESSIONS / 4) {
                    guard.remove(&k);
                }
            }
        }
        guard.insert(
            format!("{combo_name}:{session_id}"),
            StickySessionEntry {
                model: model.to_string(),
                last_used_ms: now,
            },
        );
    }

    /// `clearStickyComboSession(comboName, sessionId)`.
    pub fn clear_sticky_session(&self, combo_name: Option<&str>, session_id: Option<&str>) {
        let Ok(mut guard) = self.smart_sessions.lock() else {
            return;
        };
        match (combo_name, session_id) {
            (None, _) => guard.clear(),
            (Some(c), Some(s)) => {
                guard.remove(&format!("{c}:{s}"));
            }
            (Some(c), None) => {
                let prefix = format!("{c}:");
                guard.retain(|k, _| !k.starts_with(&prefix));
            }
        }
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
        self.clear_sticky_session(combo_name, None);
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

/// Parsed Smart / System One decision.
#[derive(Debug, Clone)]
pub struct SmartRouteChoice {
    pub choice: String,
    pub confidence: Option<f64>,
    pub probabilities: HashMap<String, f64>,
}

/// Extract clean latest user prompt text for Smart routing classification (`extractPromptState`).
pub fn extract_prompt_state(body: &Value, max_chars: usize) -> String {
    let Some(obj) = body.as_object() else {
        return String::new();
    };
    let arr = obj
        .get("messages")
        .and_then(Value::as_array)
        .or_else(|| obj.get("input").and_then(Value::as_array));
    if let Some(messages) = arr {
        for msg in messages.iter().rev() {
            let role = msg.get("role").and_then(Value::as_str);
            let mtype = msg.get("type").and_then(Value::as_str);
            if role == Some("user")
                || mtype == Some("message")
                || (role.is_none() && msg.get("content").is_some())
            {
                let text = extract_text_content(msg.get("content").or_else(|| msg.get("text")));
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    return trimmed.chars().take(max_chars).collect();
                }
            }
        }
        if let Some(last) = messages.last() {
            let text = extract_text_content(last.get("content").or_else(|| last.get("text")));
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.chars().take(max_chars).collect();
            }
        }
    }
    if let Some(p) = obj.get("prompt").and_then(Value::as_str) {
        let trimmed = p.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(max_chars).collect();
        }
    }
    if let Some(inp) = obj.get("input").and_then(Value::as_str) {
        let trimmed = inp.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(max_chars).collect();
        }
    }
    String::new()
}

/// Parse a System One or JSON router answer into a [`SmartRouteChoice`].
pub fn parse_smart_route_answer(json: &Value, candidates: &[String]) -> Option<SmartRouteChoice> {
    // 1. Native System One `{ answers: { route: { choice, confidence, probabilities } } }`
    if let Some(route) = json
        .get("answers")
        .and_then(|a| a.get("route"))
        .and_then(Value::as_object)
    {
        let choice = route
            .get("choice")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();
        let confidence = route
            .get("confidence")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        let mut probabilities = HashMap::new();
        if let Some(probs) = route.get("probabilities").and_then(Value::as_object) {
            for (k, v) in probs {
                if let Some(n) = v.as_f64().filter(|x| x.is_finite()) {
                    probabilities.insert(k.clone(), n);
                }
            }
        }
        return Some(SmartRouteChoice {
            choice,
            confidence,
            probabilities,
        });
    }

    // 2. LLM completion JSON containing `{ "choice": "...", "confidence": 0.9 }` or model name
    let text = extract_panel_text(json);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Try parsing JSON block inside text
    let json_slice = trimmed
        .find('{')
        .and_then(|start| {
            trimmed
                .rfind('}')
                .filter(|&end| end >= start)
                .and_then(|end| trimmed.get(start..=end))
        })
        .unwrap_or(trimmed);
    if let Ok(inner) = serde_json::from_str::<Value>(json_slice) {
        if let Some(c) = inner
            .get("choice")
            .or_else(|| inner.get("model"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| candidates.iter().any(|cand| cand == s))
        {
            return Some(SmartRouteChoice {
                choice: c.to_string(),
                confidence: inner.get("confidence").and_then(Value::as_f64),
                probabilities: HashMap::new(),
            });
        }
    }
    // Plain-text fallback: exact candidate match mentioned in response
    for cand in candidates {
        if trimmed.contains(cand.as_str()) {
            return Some(SmartRouteChoice {
                choice: cand.clone(),
                confidence: Some(0.85),
                probabilities: HashMap::new(),
            });
        }
    }
    None
}

/// Order models placing `choice` first and remaining models sorted by descending probability.
pub fn order_models_by_choice(models: &[String], choice: &SmartRouteChoice) -> Vec<String> {
    if models.len() <= 1 || !models.contains(&choice.choice) {
        return models.to_vec();
    }
    let mut others: Vec<(usize, &String)> = models
        .iter()
        .enumerate()
        .filter(|(_, m)| m.as_str() != choice.choice.as_str())
        .collect();
    if !choice.probabilities.is_empty() {
        others.sort_by(|(ia, a), (ib, b)| {
            let pa = choice.probabilities.get(a.as_str()).copied().unwrap_or(0.0);
            let pb = choice.probabilities.get(b.as_str()).copied().unwrap_or(0.0);
            pb.partial_cmp(&pa)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| ia.cmp(ib))
        });
    }
    let mut out = Vec::with_capacity(models.len());
    out.push(choice.choice.clone());
    out.extend(others.into_iter().map(|(_, m)| m.clone()));
    out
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

/// Options for [`handle_combo_chat_with_options`].
pub struct ComboOptions<'a> {
    pub combo_name: &'a str,
    pub models: &'a [String],
    pub strategy: &'a str,
    pub sticky_limit: usize,
    pub auto_switch: bool,
    pub request_body: Option<&'a Value>,
    pub preordered_models: Option<Vec<String>>,
    pub smart_session_id: Option<&'a str>,
    pub active_sticky_model: Option<&'a str>,
    pub empty_peek_deadline: Duration,
}

/// Execute a combo over `models` with `fallback` or `round-robin` strategy (`handleComboChat`).
pub async fn handle_combo_chat<F, Fut>(
    rotation: &ComboRotationState,
    combo_name: &str,
    models: &[String],
    strategy: &str,
    sticky_limit: usize,
    try_model: F,
) -> Response
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Response>,
{
    handle_combo_chat_with_options(
        rotation,
        ComboOptions {
            combo_name,
            models,
            strategy,
            sticky_limit,
            auto_switch: false,
            request_body: None,
            preordered_models: None,
            smart_session_id: None,
            active_sticky_model: None,
            empty_peek_deadline: Duration::from_secs(45),
        },
        try_model,
    )
    .await
}

const DEFAULT_EMPTY_PEEK_DEADLINE: Duration = Duration::from_secs(45);

fn non_empty_str(v: Option<&Value>) -> bool {
    v.and_then(Value::as_str).is_some_and(|s| !s.is_empty())
}

/// `deltaHasClientContent(delta)` (`open-sse/services/emptyFailover.js:36-45`):
/// Answer text and tool calls count as content; `role` and `reasoning`/`reasoning_content` do NOT.
fn delta_has_client_content(delta: &Value) -> bool {
    let Some(obj) = delta.as_object() else {
        return false;
    };
    if let Some(c) = obj.get("content") {
        if c.as_str().is_some_and(|s| !s.is_empty()) || c.as_array().is_some_and(|a| !a.is_empty())
        {
            return true;
        }
    }
    if obj
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        return true;
    }
    if non_empty_str(obj.get("output_text")) {
        return true;
    }
    false
}

fn inspect_claude_sse_event(v: &Value) -> (bool, Option<String>) {
    let mut content = false;
    let mut finish_reason = None;
    match v.get("type").and_then(Value::as_str) {
        Some("content_block_delta") => {
            if let Some(d) = v.get("delta") {
                match d.get("type").and_then(Value::as_str) {
                    Some("text_delta") if non_empty_str(d.get("text")) => content = true,
                    Some("input_json_delta") if non_empty_str(d.get("partial_json")) => {
                        content = true;
                    }
                    _ => {}
                }
            }
        }
        Some("content_block_start") => {
            if let Some(b) = v.get("content_block") {
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_use") => content = true,
                    Some("text") if non_empty_str(b.get("text")) => content = true,
                    _ => {}
                }
            }
        }
        Some("message_delta") => {
            if let Some(sr) = v
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str)
            {
                let mapped = match sr {
                    "refusal" => "content_filter",
                    "end_turn" | "stop_sequence" => "stop",
                    "max_tokens" => "length",
                    "tool_use" => "tool_calls",
                    other => other,
                };
                finish_reason = Some(mapped.to_string());
            }
        }
        _ => {}
    }
    (content, finish_reason)
}

fn inspect_responses_sse_event(v: &Value) -> (bool, Option<String>) {
    let mut content = false;
    let mut finish_reason = None;
    match v.get("type").and_then(Value::as_str) {
        Some(
            "response.output_text.delta"
            | "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta",
        ) => {
            content = non_empty_str(v.get("delta"));
        }
        Some("response.output_text.done") => {
            content = non_empty_str(v.get("text"));
        }
        Some("response.output_item.added" | "response.output_item.done") => {
            content = matches!(
                v.get("item")
                    .and_then(|i| i.get("type"))
                    .and_then(Value::as_str),
                Some("function_call" | "custom_tool_call")
            );
        }
        Some("response.completed") => finish_reason = Some("stop".to_string()),
        Some("response.incomplete") => {
            let reason = v
                .get("response")
                .and_then(|r| r.get("incomplete_details"))
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str);
            finish_reason = Some(match reason {
                Some("content_filter") => "content_filter".to_string(),
                Some("max_output_tokens") => "length".to_string(),
                _ => "incomplete".to_string(),
            });
        }
        Some("response.failed") => finish_reason = Some("failed".to_string()),
        _ => {}
    }
    (content, finish_reason)
}

/// Inspect one complete SSE line (`inspectSSELine` in `open-sse/services/emptyFailover.js:111-123`).
fn inspect_sse_line(line: &str) -> (bool, Option<String>) {
    let Some(ParsedLine::Json(parsed)) = parse_sse_line(line.trim_start(), None) else {
        return (false, None);
    };
    if let Some(ev_type) = parsed.get("type").and_then(Value::as_str) {
        if !parsed.get("choices").is_some_and(Value::is_array) {
            return if ev_type.starts_with("response.") {
                inspect_responses_sse_event(&parsed)
            } else {
                inspect_claude_sse_event(&parsed)
            };
        }
    }
    if let Some(choices) = parsed.get("choices").and_then(Value::as_array) {
        let mut content = false;
        let mut finish_reason = None;
        for choice in choices {
            if let Some(holder) = choice.get("delta").or_else(|| choice.get("message")) {
                if delta_has_client_content(holder) {
                    content = true;
                }
            }
            if let Some(fr) = choice
                .get("finish_reason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                finish_reason = Some(fr.to_string());
            }
        }
        return (content, finish_reason);
    }
    if let Some(candidates) = parsed.get("candidates").and_then(Value::as_array) {
        let mut content = false;
        let mut finish_reason = None;
        for cand in candidates {
            if let Some(parts) = cand
                .get("content")
                .and_then(|c| c.get("parts"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    let is_thought = part.get("thought") == Some(&Value::Bool(true));
                    if !is_thought && non_empty_str(part.get("text"))
                        || part.get("functionCall").is_some()
                    {
                        content = true;
                    }
                }
            }
            if let Some(fr) = cand
                .get("finishReason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mapped = match fr {
                    "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" => {
                        "content_filter".to_string()
                    }
                    other => other.to_ascii_lowercase(),
                };
                finish_reason = Some(mapped);
            }
        }
        return (content, finish_reason);
    }
    (false, None)
}

/// True when an empty stream's finish reason is legitimately empty (`content_filter`) and must not fail over.
fn is_no_retry_finish(finish_reason: Option<&str>) -> bool {
    finish_reason.is_some_and(|r| r.eq_ignore_ascii_case("content_filter"))
}

enum PeekOutcome {
    Commit(Response),
    RetryableEmpty { finish_reason: Option<String> },
}

fn decode_utf8_step(raw_buf: &mut Vec<u8>, chunk: &[u8]) -> String {
    raw_buf.extend_from_slice(chunk);
    match std::str::from_utf8(raw_buf) {
        Ok(s) => {
            let out = s.to_string();
            raw_buf.clear();
            out
        }
        Err(e) => {
            let valid_len = e.valid_up_to();
            let mut out = String::from_utf8_lossy(&raw_buf[..valid_len]).into_owned();
            if let Some(err_len) = e.error_len() {
                out.push('\u{FFFD}');
                raw_buf.drain(..valid_len + err_len);
                let rest = std::mem::take(raw_buf);
                if !rest.is_empty() {
                    out.push_str(&decode_utf8_step(raw_buf, &rest));
                }
            } else {
                raw_buf.drain(..valid_len);
            }
            out
        }
    }
}

/// Peek an SSE stream up to `deadline` for usable content (`peekStreamForContent` / `reconstructStream`).
/// Commits immediately on first content frame, on deadline expiry (fail-open), or when an empty stream
/// ended with a no-retry finish reason (`content_filter`). Otherwise signals retryable empty failover.
async fn peek_sse_stream_for_content(resp: Response, deadline: Duration) -> PeekOutcome {
    let valid_deadline = if deadline.is_zero() {
        DEFAULT_EMPTY_PEEK_DEADLINE
    } else {
        deadline
    };
    let (parts, body) = resp.into_parts();
    let mut stream = body.into_data_stream();
    let mut buffered: Vec<Bytes> = Vec::new();
    let mut raw_utf8: Vec<u8> = Vec::new();
    let mut pending_line = String::new();
    let mut saw_content = false;
    let mut finish_reason: Option<String> = None;
    let deadline_at = tokio::time::Instant::now() + valid_deadline;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline_at {
            saw_content = true;
            break;
        }
        match tokio::time::timeout(deadline_at - now, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                let decoded = decode_utf8_step(&mut raw_utf8, &chunk);
                buffered.push(chunk);
                pending_line.push_str(&decoded);
                while let Some(nl) = pending_line.find('\n') {
                    let line = pending_line[..nl].to_string();
                    pending_line.drain(..=nl);
                    let (has_c, fr) = inspect_sse_line(&line);
                    if has_c {
                        saw_content = true;
                    }
                    if fr.is_some() {
                        finish_reason = fr;
                    }
                }
                if saw_content {
                    break;
                }
            }
            Ok(Some(Err(_))) => break,
            Ok(None) => {
                if !raw_utf8.is_empty() {
                    pending_line.push_str(&String::from_utf8_lossy(&raw_utf8));
                    raw_utf8.clear();
                }
                if !pending_line.is_empty() {
                    let (has_c, fr) = inspect_sse_line(&pending_line);
                    if has_c {
                        saw_content = true;
                    }
                    if fr.is_some() {
                        finish_reason = fr;
                    }
                }
                break;
            }
            Err(_) => {
                saw_content = true;
                break;
            }
        }
    }

    if !saw_content && !is_no_retry_finish(finish_reason.as_deref()) {
        return PeekOutcome::RetryableEmpty { finish_reason };
    }

    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(32);
    tokio::spawn(async move {
        for chunk in buffered {
            if tx.send(Ok(chunk)).await.is_err() {
                return;
            }
        }
        while let Some(item) = stream.next().await {
            if let Ok(chunk) = item {
                if tx.send(Ok(chunk)).await.is_err() {
                    return;
                }
            } else {
                break;
            }
        }
    });
    PeekOutcome::Commit(Response::from_parts(
        parts,
        Body::from_stream(ReceiverStream::new(rx)),
    ))
}

/// Full combo execution supporting capability auto-switching, smart pre-ordering, and stickiness clearing.
pub async fn handle_combo_chat_with_options<F, Fut>(
    rotation: &ComboRotationState,
    opts: ComboOptions<'_>,
    mut try_model: F,
) -> Response
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Response>,
{
    let mut rotated = match opts.preordered_models {
        Some(list) => list,
        None => rotation.get_rotated_models(
            opts.models,
            Some(opts.combo_name),
            opts.strategy,
            opts.sticky_limit,
        ),
    };

    if opts.auto_switch {
        if let Some(body) = opts.request_body {
            let required = detect_required_capabilities(body);
            if !required.is_empty() {
                rotated = reorder_by_capabilities(&rotated, &required);
            }
        }
    }

    let mut last_error: Option<String> = None;
    let mut last_status: Option<u16> = None;
    let mut earliest_retry_ms: Option<i64> = None;
    let mut request_scoped_resp: Option<Response> = None;

    for (idx, model_str) in rotated.iter().enumerate() {
        let is_last = idx + 1 == rotated.len();
        tracing::info!(combo = %opts.combo_name, seat = idx + 1, total = rotated.len(), model = %model_str, "trying combo model");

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
                        tracing::warn!(combo = %opts.combo_name, model = %model_str, "200 zero usable content; advancing");
                        if opts.strategy == "smart"
                            && opts.active_sticky_model == Some(model_str.as_str())
                        {
                            rotation
                                .clear_sticky_session(Some(opts.combo_name), opts.smart_session_id);
                        }
                        last_error = Some("Zero usable content".into());
                        last_status = Some(200);
                        continue;
                    }
                }
                return Response::from_parts(parts, Body::from(bytes));
            }
            // Streaming SSE empty-content failover on non-final seat (`emptyFailover.js`)
            if !is_last && ct.contains("text/event-stream") {
                match peek_sse_stream_for_content(resp, opts.empty_peek_deadline).await {
                    PeekOutcome::Commit(replayed) => return replayed,
                    PeekOutcome::RetryableEmpty { finish_reason } => {
                        let reason_label = finish_reason.as_deref().unwrap_or("no-content");
                        tracing::warn!(
                            combo = %opts.combo_name,
                            model = %model_str,
                            reason = %reason_label,
                            "200 empty SSE stream; advancing to next combo seat"
                        );
                        if opts.strategy == "smart"
                            && opts.active_sticky_model == Some(model_str.as_str())
                        {
                            rotation
                                .clear_sticky_session(Some(opts.combo_name), opts.smart_session_id);
                        }
                        last_error = Some(format!("empty generation ({reason_label})"));
                        if last_status.is_none() {
                            last_status = Some(502);
                        }
                        continue;
                    }
                }
            }
            return resp;
        }

        if opts.strategy == "smart" && opts.active_sticky_model == Some(model_str.as_str()) {
            rotation.clear_sticky_session(Some(opts.combo_name), opts.smart_session_id);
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
            tokio::time::sleep(Duration::from_millis(cooldown_ms as u64)).await;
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

// ─── Fusion combo (parallel panel fan-out + judge synthesis) ─────────────────

/// Tuning knobs for Fusion combos (`FUSION_DEFAULTS`).
#[derive(Debug, Clone, Copy)]
pub struct FusionTuning {
    pub min_panel: usize,
    pub straggler_grace_ms: u64,
    pub panel_hard_timeout_ms: u64,
}

impl Default for FusionTuning {
    fn default() -> Self {
        Self {
            min_panel: 2,
            straggler_grace_ms: 8_000,
            panel_hard_timeout_ms: 90_000,
        }
    }
}

fn extract_text_content(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|part| {
                if let Some(s) = part.as_str() {
                    Some(s)
                } else if part.get("type").and_then(Value::as_str) == Some("text") {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Flatten tool turns into plain prose so Fusion panel models cannot loop on tool calls.
pub fn flatten_tool_history(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|msg| {
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            if role == "tool" || role == "function" {
                let text = extract_text_content(msg.get("content"));
                let fallback = if text.is_empty() {
                    msg.get("content").map(Value::to_string).unwrap_or_default()
                } else {
                    text
                };
                return json!({
                    "role": "assistant",
                    "content": format!("{TOOL_RESULT_PREFIX}{fallback}]")
                });
            }
            if role == "assistant" {
                if let Some(Value::Array(tool_calls)) = msg.get("tool_calls") {
                    let names: Vec<&str> = tool_calls
                        .iter()
                        .map(|c| {
                            c.get("function")
                                .and_then(|f| f.get("name"))
                                .or_else(|| c.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                        })
                        .collect();
                    let base = extract_text_content(msg.get("content"));
                    let sep = if base.is_empty() { "" } else { "\n" };
                    let mut out = msg.as_object().cloned().unwrap_or_default();
                    out.remove("tool_calls");
                    out.insert(
                        "content".into(),
                        json!(format!(
                            "{base}{sep}{TOOL_CALL_PREFIX}{}]",
                            names.join(", ")
                        )),
                    );
                    return Value::Object(out);
                }
            }
            if let Some(Value::Array(blocks)) = msg.get("content") {
                let has_tool = blocks.iter().any(|b| {
                    matches!(
                        b.get("type").and_then(Value::as_str),
                        Some("tool_use" | "tool_result")
                    )
                });
                if has_tool {
                    let mut texts = Vec::new();
                    let mut tool_names = Vec::new();
                    let mut tool_results = Vec::new();
                    for b in blocks {
                        match b.get("type").and_then(Value::as_str) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    if !t.is_empty() {
                                        texts.push(t.to_string());
                                    }
                                }
                            }
                            Some("tool_use") => {
                                tool_names.push(
                                    b.get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_string(),
                                );
                            }
                            Some("tool_result") => {
                                let t = extract_text_content(b.get("content"));
                                tool_results.push(t);
                            }
                            _ => {}
                        }
                    }
                    let mut content = texts.join("\n");
                    if !tool_names.is_empty() {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        content.push_str(&format!("{TOOL_CALL_PREFIX}{}]", tool_names.join(", ")));
                    }
                    if !tool_results.is_empty() {
                        if !content.is_empty() {
                            content.push('\n');
                        }
                        content
                            .push_str(&format!("{TOOL_RESULT_PREFIX}{}]", tool_results.join("\n")));
                    }
                    let mut out = msg.as_object().cloned().unwrap_or_default();
                    out.insert("content".into(), json!(content));
                    return Value::Object(out);
                }
            }
            msg.clone()
        })
        .collect()
}

/// Extract assistant text across OpenAI Chat, Claude Messages, Gemini, and OpenAI Responses JSON.
pub fn extract_panel_text(json: &Value) -> String {
    if let Some(choice) = json
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        let msg = choice.get("message").or_else(|| choice.get("delta"));
        let t = extract_text_content(msg.and_then(|m| m.get("content")));
        if !t.trim().is_empty() {
            return t;
        }
        if let Some(s) = choice.get("text").and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.to_string();
            }
        }
    }
    let claude = extract_text_content(json.get("content"));
    if !claude.trim().is_empty() {
        return claude;
    }
    if let Some(parts) = json
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
    {
        let t: String = parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect();
        if !t.trim().is_empty() {
            return t;
        }
    }
    if let Some(output) = json.get("output").and_then(Value::as_array) {
        let t: String = output
            .iter()
            .filter_map(|o| o.get("content").and_then(Value::as_array))
            .flatten()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect();
        if !t.trim().is_empty() {
            return t;
        }
    }
    String::new()
}

/// Append a synthesized user turn to whichever conversation array the request body uses.
pub fn append_user_turn(body: &Value, text: String) -> Value {
    let mut next = body.clone();
    let Some(obj) = next.as_object_mut() else {
        return next;
    };
    if let Some(Value::Array(msgs)) = obj.get_mut("messages") {
        msgs.push(json!({ "role": "user", "content": text }));
    } else if let Some(Value::Array(input)) = obj.get_mut("input") {
        input.push(json!({ "role": "user", "content": text }));
    } else if let Some(Value::Array(contents)) = obj.get_mut("contents") {
        contents.push(json!({ "role": "user", "parts": [{ "text": text }] }));
    } else {
        obj.insert(
            "messages".into(),
            json!([{ "role": "user", "content": text }]),
        );
    }
    next
}

/// Build the anonymized judge prompt (`buildJudgePrompt`).
pub fn build_judge_prompt(answers: &[String]) -> String {
    let panel = answers
        .iter()
        .enumerate()
        .map(|(i, text)| format!("[Source {}]\n{text}", i + 1))
        .collect::<Vec<_>>()
        .join("\n\n");

    [
        format!(
            "You are the JUDGE in a model-fusion panel. {} expert models independently answered the user's most recent request. Their responses are below, anonymized by source.",
            answers.len()
        ),
        String::new(),
        "Do NOT mention that multiple models were used, and do NOT refer to the sources. Produce ONE authoritative final answer addressed directly to the user.".to_string(),
        String::new(),
        "First, internally analyze the panel along these dimensions: consensus (points most sources agree on — treat as higher-confidence), contradictions (where they disagree — resolve with your own judgment), partial coverage, unique insights only one source surfaced, and blind spots every source missed. Then write the best possible final answer grounded in that analysis — more complete and correct than any single response, with no filler.".to_string(),
        String::new(),
        "=== PANEL RESPONSES ===".to_string(),
        panel,
        "=== END PANEL RESPONSES ===".to_string(),
        String::new(),
        "Now write the final answer to the user's original request.".to_string(),
    ]
    .join("\n")
}

/// Execute a Fusion combo: parallel panel fan-out (non-streaming, tools stripped) followed by
/// judge synthesis keeping the client's original stream/tools settings (`handleFusionChat`).
pub async fn handle_fusion_chat<F, Fut>(
    combo_name: &str,
    body: &Value,
    models: &[String],
    judge_model: Option<&str>,
    tuning: FusionTuning,
    call_model: F,
) -> Response
where
    F: Fn(Value, String) -> Fut,
    Fut: Future<Output = Response>,
{
    let panel: Vec<String> = models
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if panel.is_empty() {
        return json_response(
            400,
            &json!({ "error": { "message": "Fusion combo has no models" } }),
            &[],
        );
    }
    if panel.len() == 1 {
        return call_model(body.clone(), panel[0].clone()).await;
    }

    let judge = judge_model
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| panel[0].clone());

    let mut panel_obj: Map<String, Value> = body.as_object().cloned().unwrap_or_default();
    panel_obj.remove("tools");
    panel_obj.remove("tool_choice");
    panel_obj.remove("stream_options");
    panel_obj.insert("stream".into(), json!(false));
    if let Some(Value::Array(msgs)) = panel_obj.get("messages") {
        let flat = flatten_tool_history(msgs);
        panel_obj.insert("messages".into(), Value::Array(flat));
    } else if let Some(Value::Array(inp)) = panel_obj.get("input") {
        let flat = flatten_tool_history(inp);
        panel_obj.insert("input".into(), Value::Array(flat));
    }
    let panel_body = Value::Object(panel_obj);

    let hard_timeout = Duration::from_millis(tuning.panel_hard_timeout_ms.max(1_000));
    let min_panel = tuning.min_panel.max(2).min(panel.len());
    let grace = Duration::from_millis(tuning.straggler_grace_ms);
    tracing::info!(
        combo = %combo_name,
        panel_size = panel.len(),
        min_panel,
        straggler_grace_ms = tuning.straggler_grace_ms,
        judge = %judge,
        "running fusion panel fan-out"
    );

    let mut futs = FuturesUnordered::new();
    for (idx, m) in panel.iter().enumerate() {
        let b = panel_body.clone();
        let model_name = m.clone();
        let fut = call_model(b, model_name.clone());
        futs.push(async move {
            let resp = fut.await;
            if !resp.status().is_success() {
                return None;
            }
            let bytes = resp
                .into_body()
                .collect()
                .await
                .map(|c| c.to_bytes())
                .unwrap_or_default();
            let parsed = serde_json::from_slice::<Value>(&bytes).ok()?;
            let text = extract_panel_text(&parsed);
            if text.trim().is_empty() {
                None
            } else {
                Some((idx, model_name, text))
            }
        });
    }

    let hard_deadline = tokio::time::Instant::now() + hard_timeout;
    let mut grace_deadline: Option<tokio::time::Instant> = None;
    let mut answers: Vec<(usize, String, String)> = Vec::new();

    loop {
        let active_deadline = match grace_deadline {
            Some(gd) => gd.min(hard_deadline),
            None => hard_deadline,
        };
        let now = tokio::time::Instant::now();
        if now >= active_deadline {
            break;
        }
        match tokio::time::timeout(active_deadline - now, futs.next()).await {
            Ok(Some(Some(ans))) => {
                answers.push(ans);
                if answers.len() >= min_panel && grace_deadline.is_none() {
                    grace_deadline = Some(tokio::time::Instant::now() + grace);
                }
            }
            Ok(Some(None)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }

    answers.sort_by_key(|(idx, _, _)| *idx);

    if answers.is_empty() {
        return json_response(
            503,
            &json!({ "error": { "message": "All fusion panel models failed" } }),
            &[],
        );
    }
    if answers.len() == 1 {
        let Some((_, winner, _)) = answers.into_iter().next() else {
            return json_response(
                503,
                &json!({ "error": { "message": "All fusion panel models failed" } }),
                &[],
            );
        };
        return call_model(body.clone(), winner).await;
    }

    let texts: Vec<String> = answers.into_iter().map(|(_, _, t)| t).collect();
    let judge_body = append_user_turn(body, build_judge_prompt(&texts));
    call_model(judge_body, judge).await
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

    #[tokio::test]
    async fn fusion_fans_out_and_synthesizes_with_judge() {
        let models = vec!["openai/m1".into(), "openai/m2".into()];
        let body = json!({
            "messages": [{"role": "user", "content": "What is 2+2?"}],
            "tools": [{"type": "function", "function": {"name": "calc"}}]
        });
        let resp = handle_fusion_chat(
            "fuse",
            &body,
            &models,
            Some("openai/judge"),
            FusionTuning::default(),
            |call_body, model| async move {
                if model == "openai/judge" {
                    // Judge receives panel answers and retains original tools
                    let last = call_body["messages"]
                        .as_array()
                        .unwrap()
                        .last()
                        .unwrap()["content"]
                        .as_str()
                        .unwrap()
                        .to_string();
                    assert!(last.contains("[Source 1]"));
                    assert!(last.contains("[Source 2]"));
                    assert!(call_body.get("tools").is_some());
                    json_response(
                        200,
                        &json!({"choices":[{"message":{"content":"Synthesized: 4"},"finish_reason":"stop"}]}),
                        &[],
                    )
                } else {
                    // Panel models have tools stripped and stream=false
                    assert!(call_body.get("tools").is_none());
                    assert_eq!(call_body["stream"], json!(false));
                    json_response(
                        200,
                        &json!({"choices":[{"message":{"content": format!("Answer from {model}: 4")},"finish_reason":"stop"}]}),
                        &[],
                    )
                }
            },
        )
        .await;
        assert_eq!(resp.status(), 200);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            parsed["choices"][0]["message"]["content"],
            json!("Synthesized: 4")
        );
    }

    #[test]
    fn parse_smart_route_answer_handles_inverted_braces_without_panicking() {
        let models = vec!["openai/a".into(), "openai/b".into()];
        let bad = json!({"choices":[{"message":{"content":"} {"}}]});
        assert!(parse_smart_route_answer(&bad, &models).is_none());
        let good = json!({"choices":[{"message":{"content":"```json\n{\"choice\":\"openai/b\",\"confidence\":0.9}\n```"}}]});
        let ok = parse_smart_route_answer(&good, &models);
        assert_eq!(ok.map(|c| c.choice).as_deref(), Some("openai/b"));
    }

    #[tokio::test]
    async fn sse_empty_peek_fails_over_on_reasoning_only_and_commits_on_content_filter() {
        let rot = ComboRotationState::new();
        let models = vec!["openai/a".into(), "openai/b".into()];
        let resp = handle_combo_chat(&rot, "c-sse", &models, "fallback", 1, |m| async move {
            let sse = if m == "openai/a" {
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"thinking...\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )
            } else {
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"real answer\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: [DONE]\n\n"
                )
            };
            let mut r = Response::new(Body::from(sse));
            r.headers_mut().insert(
                axum::http::header::CONTENT_TYPE,
                axum::http::HeaderValue::from_static("text/event-stream"),
            );
            r
        })
        .await;
        assert_eq!(resp.status(), 200);
        let text = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(text.contains("real answer"), "{text}");

        // content_filter empty stream is legitimately empty — must commit without failing over.
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = calls.clone();
        let resp2 = handle_combo_chat(&rot, "c-cf", &models, "fallback", 1, move |_| {
            let calls_inner = calls_ref.clone();
            async move {
                calls_inner.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let sse = concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\n",
                    "data: [DONE]\n\n"
                );
                let mut r = Response::new(Body::from(sse));
                r.headers_mut().insert(
                    axum::http::header::CONTENT_TYPE,
                    axum::http::HeaderValue::from_static("text/event-stream"),
                );
                r
            }
        })
        .await;
        assert_eq!(resp2.status(), 200);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}

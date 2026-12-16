//! Streaming response translator (reference: `open-sse/translator/response/openai-to-claude.js`).
//!
//! OWNER: translator agent "claude".

use crate::translator::concerns::finish_reason::from_openai_finish;
use crate::translator::concerns::reasoning::extract_reasoning_text;
use crate::translator::concerns::{extract_text_content, js_number_string, js_string, truthy};
use crate::translator::schema::{claude_block, role, MODEL_FALLBACK};
use crate::translator::StreamState;
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

// Legacy "proxy_" prefix stripped defensively on responses (see reference comment).
const CLAUDE_OAUTH_TOOL_PREFIX: &str = "proxy_";

static DIGITS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d+$").ok());
static SIGNED_DIGITS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^-?\d+$").ok());
static PDF_PAGES_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d+(?:-\d+)?$").ok());

/// Private per-stream state of this translator.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub message_start_sent: bool,
    pub next_block_index: i64,
    pub thinking_block_index: i64,
    pub text_block_index: i64,
    pub text_block_closed: bool,
    pub tool_arg_buffers: IndexMap<String, String>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn is_valid_pdf_pages_arg(file_path: Option<&Value>, pages: Option<&Value>) -> bool {
    let Some(fp) = file_path.and_then(Value::as_str) else {
        return false;
    };
    let Some(p) = pages.and_then(Value::as_str) else {
        return false;
    };
    fp.to_ascii_lowercase().ends_with(".pdf")
        && PDF_PAGES_RE.as_ref().is_some_and(|re| re.is_match(p))
}

fn sanitize_read_args(args: &mut Map<String, Value>) {
    if let Some(Value::String(limit_s)) = args.get("limit") {
        if DIGITS_RE.as_ref().is_some_and(|re| re.is_match(limit_s)) {
            if let Ok(n) = limit_s.parse::<i64>() {
                args.insert("limit".into(), json!(n));
            }
        }
    }
    if let Some(Value::String(offset_s)) = args.get("offset") {
        if SIGNED_DIGITS_RE
            .as_ref()
            .is_some_and(|re| re.is_match(offset_s))
        {
            if let Ok(n) = offset_s.parse::<i64>() {
                args.insert("offset".into(), json!(n));
            }
        }
    }

    if let Some(limit_f) = args.get("limit").and_then(Value::as_f64) {
        if limit_f > 2000.0 {
            args.insert("limit".into(), json!(2000));
        } else if limit_f < 1.0 {
            args.shift_remove("limit");
        }
    }
    if let Some(offset_f) = args.get("offset").and_then(Value::as_f64) {
        if offset_f < 0.0 {
            args.insert("offset".into(), json!(0));
        }
    }

    if args.contains_key("pages")
        && !is_valid_pdf_pages_arg(args.get("file_path"), args.get("pages"))
    {
        args.shift_remove("pages");
    }
}

fn sanitize_tool_args(tool_name: &str, args_json: &str) -> String {
    let Ok(mut args) = serde_json::from_str::<Value>(args_json) else {
        return args_json.to_string();
    };
    let name = tool_name
        .strip_prefix(CLAUDE_OAUTH_TOOL_PREFIX)
        .unwrap_or(tool_name);
    if name == "Read" {
        if let Some(obj) = args.as_object_mut() {
            sanitize_read_args(obj);
        } else {
            // In JS `args.limit` throws on null/primitive and falls back to raw argsJson.
            return args_json.to_string();
        }
    }
    serde_json::to_string(&args).unwrap_or_else(|_| args_json.to_string())
}

fn stop_thinking_block(state: &mut StreamState, results: &mut Vec<Value>) {
    if !state.thinking_block_started {
        return;
    }
    results.push(json!({
        "type": "content_block_stop",
        "index": state.openai_to_claude.thinking_block_index
    }));
    state.thinking_block_started = false;
}

fn stop_text_block(state: &mut StreamState, results: &mut Vec<Value>) {
    if !state.text_block_started || state.openai_to_claude.text_block_closed {
        return;
    }
    state.openai_to_claude.text_block_closed = true;
    results.push(json!({
        "type": "content_block_stop",
        "index": state.openai_to_claude.text_block_index
    }));
    state.text_block_started = false;
}

fn tc_index_key(tc: &Value) -> String {
    match tc.get("index") {
        Some(Value::Number(n)) => js_number_string(n),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => "0".to_string(),
        Some(other) => other.to_string(),
    }
}

fn opt_num_i64(obj: &Value, key: &str) -> i64 {
    obj.get(key)
        .and_then(Value::as_f64)
        .map(|f| f as i64)
        .unwrap_or(0)
}

pub fn openai_to_claude_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return Vec::new();
    };
    let Some(choice) = chunk
        .get("choices")
        .and_then(|c| c.get(0))
        .filter(|c| truthy(Some(c)))
    else {
        return Vec::new();
    };

    let mut results: Vec<Value> = Vec::new();
    let delta = choice.get("delta");

    // Track usage from OpenAI chunk if available
    if let Some(usage) = chunk.get("usage").filter(|u| u.is_object()) {
        let prompt_tokens = opt_num_i64(usage, "prompt_tokens");
        let output_tokens = opt_num_i64(usage, "completion_tokens");
        let details = usage.get("prompt_tokens_details");
        let cache_read = details
            .map(|d| opt_num_i64(d, "cached_tokens"))
            .unwrap_or(0);
        let cache_create = details
            .map(|d| opt_num_i64(d, "cache_creation_tokens"))
            .unwrap_or(0);
        let input_tokens = prompt_tokens - cache_read - cache_create;

        let mut u = Map::new();
        u.insert("input_tokens".into(), json!(input_tokens));
        u.insert("output_tokens".into(), json!(output_tokens));
        if cache_read > 0 {
            u.insert("cache_read_input_tokens".into(), json!(cache_read));
        }
        if cache_create > 0 {
            u.insert("cache_creation_input_tokens".into(), json!(cache_create));
        }
        state.usage = Some(Value::Object(u));
    }

    // First chunk — ALWAYS send message_start first
    if !state.openai_to_claude.message_start_sent {
        state.openai_to_claude.message_start_sent = true;
        let mut msg_id = chunk
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.replacen("chatcmpl-", "", 1))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("msg_{}", now_ms()));
        if msg_id.is_empty() || msg_id == "chat" || msg_id.len() < 8 {
            msg_id = chunk
                .get("extend_fields")
                .and_then(|ef| {
                    ef.get("requestId")
                        .filter(|v| truthy(Some(v)))
                        .or_else(|| ef.get("traceId").filter(|v| truthy(Some(v))))
                })
                .map(js_string)
                .unwrap_or_else(|| format!("msg_{}", now_ms()));
        }
        let model = chunk
            .get("model")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .unwrap_or_else(|| MODEL_FALLBACK.to_string());

        state.message_id = Some(msg_id.clone());
        state.model = Some(model.clone());
        state.openai_to_claude.next_block_index = 0;

        results.push(json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": role::ASSISTANT,
                "model": model,
                "content": [],
                "stop_reason": null,
                "stop_sequence": null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        }));
    }

    // Handle reasoning (thinking)
    if let Some(d) = delta {
        let reasoning_content = extract_reasoning_text(d);
        if !reasoning_content.is_empty() {
            stop_text_block(state, &mut results);

            if !state.thinking_block_started {
                let idx = state.openai_to_claude.next_block_index;
                state.openai_to_claude.next_block_index += 1;
                state.openai_to_claude.thinking_block_index = idx;
                state.thinking_block_started = true;
                results.push(json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": claude_block::THINKING, "thinking": "" }
                }));
            }

            results.push(json!({
                "type": "content_block_delta",
                "index": state.openai_to_claude.thinking_block_index,
                "delta": { "type": "thinking_delta", "thinking": reasoning_content }
            }));
        }

        // Handle regular content
        let text_content = extract_text_content(d.get("content"), "");
        if !text_content.is_empty() {
            stop_thinking_block(state, &mut results);

            if !state.text_block_started {
                let idx = state.openai_to_claude.next_block_index;
                state.openai_to_claude.next_block_index += 1;
                state.openai_to_claude.text_block_index = idx;
                state.text_block_started = true;
                state.openai_to_claude.text_block_closed = false;
                results.push(json!({
                    "type": "content_block_start",
                    "index": idx,
                    "content_block": { "type": claude_block::TEXT, "text": "" }
                }));
            }

            results.push(json!({
                "type": "content_block_delta",
                "index": state.openai_to_claude.text_block_index,
                "delta": { "type": "text_delta", "text": text_content }
            }));
        }

        // Tool calls
        if let Some(Value::Array(tool_calls)) = d.get("tool_calls") {
            for tc in tool_calls {
                let idx_key = tc_index_key(tc);

                if let Some(tc_id) = tc.get("id").filter(|v| truthy(Some(v))) {
                    if !state.tool_calls.contains_key(&idx_key) {
                        stop_thinking_block(state, &mut results);
                        stop_text_block(state, &mut results);

                        let tool_block_index = state.openai_to_claude.next_block_index;
                        state.openai_to_claude.next_block_index += 1;

                        let raw_name = tc
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        state.tool_calls.insert(
                            idx_key.clone(),
                            json!({
                                "id": tc_id,
                                "name": raw_name,
                                "blockIndex": tool_block_index
                            }),
                        );

                        let tool_name = raw_name
                            .strip_prefix(CLAUDE_OAUTH_TOOL_PREFIX)
                            .unwrap_or(raw_name);

                        results.push(json!({
                            "type": "content_block_start",
                            "index": tool_block_index,
                            "content_block": {
                                "type": claude_block::TOOL_USE,
                                "id": tc_id,
                                "name": tool_name,
                                "input": {}
                            }
                        }));
                    }
                }

                if let Some(args_piece) = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    if state.tool_calls.contains_key(&idx_key) {
                        state
                            .openai_to_claude
                            .tool_arg_buffers
                            .entry(idx_key)
                            .or_default()
                            .push_str(args_piece);
                    }
                }
            }
        }
    }

    // Finish
    if let Some(finish_reason) = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stop_thinking_block(state, &mut results);
        stop_text_block(state, &mut results);

        for (idx_key, tool_info) in &state.tool_calls {
            let block_index = tool_info
                .get("blockIndex")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let tool_name = tool_info.get("name").and_then(Value::as_str).unwrap_or("");
            if let Some(buffered) = state
                .openai_to_claude
                .tool_arg_buffers
                .get(idx_key)
                .filter(|s| !s.is_empty())
            {
                let sanitized = sanitize_tool_args(tool_name, buffered);
                results.push(json!({
                    "type": "content_block_delta",
                    "index": block_index,
                    "delta": { "type": "input_json_delta", "partial_json": sanitized }
                }));
            }
            results.push(json!({
                "type": "content_block_stop",
                "index": block_index
            }));
        }

        state.finish_reason = Some(finish_reason.to_string());
        let final_usage = state
            .usage
            .clone()
            .unwrap_or_else(|| json!({ "input_tokens": 0, "output_tokens": 0 }));
        let stop_reason = from_openai_finish(Some(finish_reason), "claude")
            .map(Value::String)
            .unwrap_or(Value::Null);

        results.push(json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason },
            "usage": final_usage
        }));
        results.push(json!({ "type": "message_stop" }));
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;

    #[test]
    fn sanitizes_read_tool_args_and_streams_thinking() {
        let mut state = StreamState::new(Format::Claude);

        let r0 = openai_to_claude_response(
            Some(json!({
                "id": "chatcmpl-abcdefgh",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": { "reasoning_content": "thinking..." },
                    "finish_reason": null
                }]
            })),
            &mut state,
        );
        assert_eq!(r0[0]["type"], json!("message_start"));
        assert_eq!(r0[0]["message"]["id"], json!("abcdefgh"));
        assert_eq!(r0[1]["content_block"]["type"], json!("thinking"));
        assert_eq!(r0[2]["delta"]["thinking"], json!("thinking..."));

        let r1 = openai_to_claude_response(
            Some(json!({
                "id": "chatcmpl-abcdefgh",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_1",
                            "function": { "name": "proxy_Read", "arguments": "{\"file_path\":\"a.txt\"," }
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            &mut state,
        );
        // Stops thinking block (0) then starts tool_use block (1) with stripped prefix
        assert_eq!(r1[0], json!({"type": "content_block_stop", "index": 0}));
        assert_eq!(r1[1]["content_block"]["name"], json!("Read"));
        assert_eq!(r1[1]["index"], json!(1));

        let r2 = openai_to_claude_response(
            Some(json!({
                "id": "chatcmpl-abcdefgh",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "\"limit\":\"5000\",\"offset\":\"-3\",\"pages\":\"1-2\"}" }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "prompt_tokens_details": { "cached_tokens": 30, "cache_creation_tokens": 10 }
                }
            })),
            &mut state,
        );
        assert_eq!(r2[0]["type"], json!("content_block_delta"));
        let parsed: Value =
            serde_json::from_str(r2[0]["delta"]["partial_json"].as_str().unwrap()).unwrap();
        assert_eq!(parsed["limit"], json!(2000));
        assert_eq!(parsed["offset"], json!(0));
        assert!(parsed.get("pages").is_none());
        assert_eq!(r2[1], json!({"type": "content_block_stop", "index": 1}));
        assert_eq!(r2[2]["delta"]["stop_reason"], json!("tool_use"));
        assert_eq!(
            r2[2]["usage"],
            json!({
                "input_tokens": 60,
                "output_tokens": 20,
                "cache_read_input_tokens": 30,
                "cache_creation_input_tokens": 10
            })
        );
        assert_eq!(r2[3]["type"], json!("message_stop"));
    }
}

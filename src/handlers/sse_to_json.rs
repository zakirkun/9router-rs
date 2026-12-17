//! Buffered SSE → JSON conversion for non-streaming clients
//! (reference: `open-sse/handlers/chatCore/sseToJsonHandler.js` and
//! `open-sse/transformer/streamToJsonConverter.js`).
//!
//! OWNER: translator agent "responses".

use crate::translator::concerns::reasoning::extract_reasoning_text;
use crate::translator::concerns::usage::{build_usage, UsageArgs};
use crate::translator::concerns::{js_string, js_stringify, truthy};
use crate::translator::schema::{
    openai_finish, responses_incomplete_reason, responses_item, responses_status, role,
    MODEL_FALLBACK,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Default)]
struct ChatToolCallAcc {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct ResponsesToolCallAcc {
    call_id: String,
    name: String,
    arguments: String,
}

fn is_responses_frame(event_name: Option<&str>, data: &Value) -> bool {
    if event_name.is_some_and(|e| e.starts_with("response.")) {
        return true;
    }
    if data
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.starts_with("response."))
    {
        return true;
    }
    data.get("object").and_then(Value::as_str) == Some("response") && data.get("choices").is_none()
}

fn text_from_responses_message_item(item: &Value) -> String {
    let Some(Value::Array(content)) = item.get("content") else {
        return String::new();
    };
    if let Some(part) = content
        .iter()
        .find(|c| c.get("type").and_then(Value::as_str) == Some(responses_item::OUTPUT_TEXT))
    {
        if let Some(Value::String(text)) = part.get("text") {
            return text.clone();
        }
    }
    if let Some(part) = content
        .iter()
        .find(|c| c.get("text").is_some_and(Value::is_string))
    {
        if let Some(Value::String(text)) = part.get("text") {
            return text.clone();
        }
    }
    String::new()
}

/// Codex / Responses API may emit many alternating reasoning + message items.
/// Early message blocks often have empty `output_text`; pick the last non-empty one.
fn pick_assistant_text_from_output(output: &[Value]) -> Option<String> {
    let messages: Vec<&Value> = output
        .iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some(responses_item::MESSAGE))
        .collect();
    if messages.is_empty() {
        return None;
    }
    for msg in messages.iter().rev() {
        let text = text_from_responses_message_item(msg);
        if !text.is_empty() {
            return Some(text);
        }
    }
    messages
        .last()
        .map(|msg| text_from_responses_message_item(msg))
}

fn extract_reasoning_from_output(output: &[Value]) -> String {
    let mut parts = Vec::new();
    for item in output {
        if item.get("type").and_then(Value::as_str) != Some(responses_item::REASONING) {
            continue;
        }
        if let Some(Value::Array(summary)) = item.get("summary") {
            for s in summary {
                if let Some(Value::String(t)) = s.get("text") {
                    if !t.is_empty() {
                        parts.push(t.clone());
                    }
                }
            }
        } else if let Some(Value::Array(content)) = item.get("content") {
            for c in content {
                if let Some(Value::String(t)) = c.get("text") {
                    if !t.is_empty() {
                        parts.push(t.clone());
                    }
                }
            }
        }
    }
    parts.join("\n")
}

fn as_i64_zero(v: Option<&Value>) -> i64 {
    v.and_then(Value::as_f64)
        .filter(|f| f.is_finite())
        .map(|f| f as i64)
        .unwrap_or(0)
}

fn responses_usage_to_openai_usage(usage: &Value) -> Value {
    let raw_input = as_i64_zero(
        usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens")),
    );
    let output_tokens = as_i64_zero(
        usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens")),
    );

    let top_cache_read = as_i64_zero(
        usage
            .get("cache_read_input_tokens")
            .filter(|v| truthy(Some(v)))
            .or_else(|| usage.get("cached_tokens")),
    );
    let cache_create = as_i64_zero(usage.get("cache_creation_input_tokens"));
    let details_cached = as_i64_zero(
        usage
            .get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
            }),
    );
    let reasoning_tokens = as_i64_zero(
        usage
            .get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens"))
            .or_else(|| {
                usage
                    .get("completion_tokens_details")
                    .and_then(|d| d.get("reasoning_tokens"))
            }),
    );

    // Anthropic-style cache counters are excluded from `input_tokens` (fold them in);
    // OpenAI Responses `input_tokens_details.cached_tokens` is already included in `input_tokens`.
    let (prompt_tokens, cached_tokens) = if top_cache_read > 0 || cache_create > 0 {
        (raw_input + top_cache_read + cache_create, top_cache_read)
    } else {
        (raw_input, details_cached)
    };

    build_usage(UsageArgs {
        prompt_tokens,
        completion_tokens: output_tokens,
        total_tokens: prompt_tokens + output_tokens,
        cached_tokens,
        cache_creation_tokens: cache_create,
        reasoning_tokens,
    })
}

fn fold_responses_frames(
    frames: &[(Option<String>, Value)],
    fallback_model: &str,
) -> Option<Value> {
    let mut response_id: Option<String> = None;
    let mut created: Option<i64> = None;
    let mut resp_model: Option<String> = None;
    let mut status: Option<String> = None;
    let mut incomplete_reason: Option<String> = None;
    let mut usage: Option<Value> = None;

    let mut done_items: BTreeMap<i64, Value> = BTreeMap::new();
    let mut completed_output: Option<Vec<Value>> = None;

    let mut text_deltas = String::new();
    let mut reasoning_deltas = String::new();
    let mut stream_tools: Vec<ResponsesToolCallAcc> = Vec::new();
    let mut stream_tool_index: HashMap<String, usize> = HashMap::new();

    for (ev_name, data) in frames {
        let ev_type = ev_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| data.get("type").and_then(Value::as_str))
            .unwrap_or("");

        if let Some(resp) = data.get("response").filter(|v| v.is_object()) {
            if let Some(id) = resp
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                response_id = Some(id.to_string());
            }
            if let Some(c) = resp.get("created_at").and_then(Value::as_i64) {
                created = Some(c);
            }
            if let Some(m) = resp
                .get("model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                resp_model = Some(m.to_string());
            }
            if let Some(s) = resp
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                status = Some(s.to_string());
            }
            if let Some(reason) = resp
                .get("incomplete_details")
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
            {
                incomplete_reason = Some(reason.to_string());
            }
            if let Some(u) = resp.get("usage").filter(|v| v.is_object()) {
                usage = Some(u.clone());
            }
        }

        match ev_type {
            "response.output_item.added" => {
                if let Some(item) = data.get("item") {
                    let itype = item.get("type").and_then(Value::as_str);
                    if itype == Some(responses_item::FUNCTION_CALL)
                        || itype == Some(responses_item::CUSTOM_TOOL_CALL)
                    {
                        let call_id = item
                            .get("call_id")
                            .filter(|v| truthy(Some(v)))
                            .map(js_string)
                            .unwrap_or_default();
                        let name = item
                            .get("name")
                            .filter(|v| truthy(Some(v)))
                            .map(js_string)
                            .unwrap_or_default();
                        let key = item
                            .get("id")
                            .filter(|v| truthy(Some(v)))
                            .or_else(|| data.get("item_id").filter(|v| truthy(Some(v))))
                            .map(js_string)
                            .unwrap_or_else(|| call_id.clone());
                        let pos = stream_tools.len();
                        stream_tools.push(ResponsesToolCallAcc {
                            call_id,
                            name,
                            arguments: String::new(),
                        });
                        if !key.is_empty() {
                            stream_tool_index.insert(key, pos);
                        }
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(Value::String(d)) = data.get("delta") {
                    text_deltas.push_str(d);
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(Value::String(d)) = data.get("delta") {
                    reasoning_deltas.push_str(d);
                }
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                if let Some(Value::String(d)) = data.get("delta") {
                    let pos = data
                        .get("item_id")
                        .and_then(Value::as_str)
                        .and_then(|k| stream_tool_index.get(k).copied())
                        .or_else(|| stream_tools.len().checked_sub(1));
                    if let Some(acc) = pos.and_then(|i| stream_tools.get_mut(i)) {
                        acc.arguments.push_str(d);
                    }
                }
            }
            "response.output_item.done" => {
                if let Some(item) = data.get("item") {
                    let idx = data
                        .get("output_index")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    done_items.insert(idx, item.clone());
                }
            }
            "response.completed" | "response.done" => {
                if status.is_none() {
                    status = Some(responses_status::COMPLETED.to_string());
                }
                if let Some(Value::Array(out)) = data.get("response").and_then(|r| r.get("output"))
                {
                    if !out.is_empty() {
                        completed_output = Some(out.clone());
                    }
                }
            }
            "response.incomplete" => {
                status = Some(responses_status::INCOMPLETE.to_string());
                if let Some(Value::Array(out)) = data.get("response").and_then(|r| r.get("output"))
                {
                    if !out.is_empty() {
                        completed_output = Some(out.clone());
                    }
                }
            }
            _ => {
                // Direct Response object (no wrapper event)
                if data.get("object").and_then(Value::as_str) == Some("response") {
                    if let Some(id) = data.get("id").and_then(Value::as_str) {
                        response_id = Some(id.to_string());
                    }
                    if let Some(c) = data.get("created_at").and_then(Value::as_i64) {
                        created = Some(c);
                    }
                    if let Some(m) = data.get("model").and_then(Value::as_str) {
                        resp_model = Some(m.to_string());
                    }
                    if let Some(s) = data.get("status").and_then(Value::as_str) {
                        status = Some(s.to_string());
                    }
                    if let Some(u) = data.get("usage").filter(|v| v.is_object()) {
                        usage = Some(u.clone());
                    }
                    if let Some(Value::Array(out)) = data.get("output") {
                        completed_output = Some(out.clone());
                    }
                }
            }
        }
    }

    let output_items: Vec<Value> = if !done_items.is_empty() {
        done_items.into_values().collect()
    } else {
        completed_output.unwrap_or_default()
    };

    let text_content = pick_assistant_text_from_output(&output_items)
        .filter(|s| !s.is_empty())
        .or((!text_deltas.is_empty()).then_some(text_deltas));

    let reasoning_content = {
        let from_output = extract_reasoning_from_output(&output_items);
        if !from_output.is_empty() {
            Some(from_output)
        } else if !reasoning_deltas.is_empty() {
            Some(reasoning_deltas)
        } else {
            None
        }
    };

    let ts = now_millis();
    let mut tool_calls: Vec<Value> = output_items
        .iter()
        .filter(|item| {
            let t = item.get("type").and_then(Value::as_str);
            t == Some(responses_item::FUNCTION_CALL) || t == Some(responses_item::CUSTOM_TOOL_CALL)
        })
        .enumerate()
        .map(|(idx, item)| {
            let name = item
                .get("name")
                .filter(|v| truthy(Some(v)))
                .map(js_string)
                .unwrap_or_default();
            let id = item
                .get("call_id")
                .filter(|v| truthy(Some(v)))
                .map(js_string)
                .unwrap_or_else(|| format!("call_{name}_{ts}_{idx}"));
            let is_custom =
                item.get("type").and_then(Value::as_str) == Some(responses_item::CUSTOM_TOOL_CALL);
            let args = if is_custom {
                match item.get("input") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => js_stringify(v),
                    None => String::new(),
                }
            } else {
                match item.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) if truthy(Some(v)) => js_stringify(v),
                    _ => "{}".to_string(),
                }
            };
            json!({
                "id": id,
                "type": "function",
                "function": {
                    "name": name,
                    "arguments": args
                }
            })
        })
        .collect();

    if tool_calls.is_empty() && !stream_tools.is_empty() {
        tool_calls = stream_tools
            .into_iter()
            .enumerate()
            .map(|(idx, acc)| {
                let id = if acc.call_id.is_empty() {
                    format!("call_{}_{ts}_{idx}", acc.name)
                } else {
                    acc.call_id
                };
                let args = if acc.arguments.is_empty() {
                    "{}".to_string()
                } else {
                    acc.arguments
                };
                json!({
                    "id": id,
                    "type": "function",
                    "function": {
                        "name": acc.name,
                        "arguments": args
                    }
                })
            })
            .collect();
    }

    let has_tool_calls = !tool_calls.is_empty();
    let mut message = Map::new();
    message.insert("role".into(), Value::String(role::ASSISTANT.into()));
    let content_val = match text_content {
        Some(t) if !t.is_empty() => Value::String(t),
        _ if has_tool_calls => Value::Null,
        _ => Value::String(String::new()),
    };
    message.insert("content".into(), content_val);
    if let Some(r) = reasoning_content {
        message.insert("reasoning_content".into(), Value::String(r));
    }
    if has_tool_calls {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }

    let finish_reason = if has_tool_calls {
        openai_finish::TOOL_CALLS.to_string()
    } else if status.as_deref() == Some(responses_status::INCOMPLETE) {
        match incomplete_reason.as_deref() {
            Some(responses_incomplete_reason::MAX_OUTPUT_TOKENS) => {
                openai_finish::LENGTH.to_string()
            }
            Some(responses_incomplete_reason::CONTENT_FILTER) => {
                openai_finish::CONTENT_FILTER.to_string()
            }
            _ => responses_status::INCOMPLETE.to_string(),
        }
    } else if matches!(status.as_deref(), Some("completed") | Some("done") | None) {
        openai_finish::STOP.to_string()
    } else {
        status.unwrap_or_else(|| openai_finish::STOP.to_string())
    };

    let model = resp_model
        .or_else(|| {
            if fallback_model.is_empty() {
                None
            } else {
                Some(fallback_model.to_string())
            }
        })
        .unwrap_or_else(|| MODEL_FALLBACK.to_string());

    let mut result = Map::new();
    result.insert(
        "id".into(),
        Value::String(response_id.unwrap_or_else(|| format!("chatcmpl-{ts}"))),
    );
    result.insert("object".into(), Value::String("chat.completion".into()));
    result.insert("created".into(), json!(created.unwrap_or_else(now_secs)));
    result.insert("model".into(), Value::String(model));
    result.insert(
        "choices".into(),
        json!([{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason
        }]),
    );
    if let Some(u) = usage {
        result.insert("usage".into(), responses_usage_to_openai_usage(&u));
    }

    Some(Value::Object(result))
}

fn fold_openai_chat_chunks(chunks: &[Value], fallback_model: &str) -> Option<Value> {
    let first = chunks.first()?;
    let mut content_parts: Vec<String> = Vec::new();
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut tool_call_map: BTreeMap<i64, ChatToolCallAcc> = BTreeMap::new();
    let mut finish_reason = openai_finish::STOP.to_string();
    let mut usage: Option<Value> = None;

    for chunk in chunks {
        let choice = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first());
        let empty = Value::Object(Map::new());
        let delta = choice.and_then(|c| c.get("delta")).unwrap_or(&empty);

        if let Some(Value::String(s)) = delta.get("content") {
            if !s.is_empty() {
                content_parts.push(s.clone());
            }
        }
        let reasoning_text = extract_reasoning_text(delta);
        if !reasoning_text.is_empty() {
            reasoning_parts.push(reasoning_text);
        }
        if let Some(fr) = choice
            .and_then(|c| c.get("finish_reason"))
            .filter(|v| truthy(Some(v)))
            .map(js_string)
        {
            finish_reason = fr;
        }
        if let Some(u) = chunk.get("usage").filter(|v| v.is_object()) {
            usage = Some(u.clone());
        }

        if let Some(Value::Array(tcs)) = delta.get("tool_calls") {
            for tc in tcs {
                let idx = tc.get("index").and_then(Value::as_i64).unwrap_or(0);
                let entry = tool_call_map.entry(idx).or_default();
                if let Some(id) = tc.get("id").filter(|v| truthy(Some(v))).map(js_string) {
                    entry.id = id;
                }
                if let Some(name) = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                {
                    entry.name.push_str(&name);
                }
                if let Some(args) = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                {
                    entry.arguments.push_str(&args);
                }
            }
        }
    }

    let joined_content = content_parts.concat();
    let mut message = Map::new();
    message.insert("role".into(), Value::String(role::ASSISTANT.into()));
    let content_val = if !joined_content.is_empty() {
        Value::String(joined_content)
    } else if !tool_call_map.is_empty() {
        Value::Null
    } else {
        Value::String(String::new())
    };
    message.insert("content".into(), content_val);
    if !reasoning_parts.is_empty() {
        message.insert(
            "reasoning_content".into(),
            Value::String(reasoning_parts.concat()),
        );
    }
    if !tool_call_map.is_empty() {
        let calls: Vec<Value> = tool_call_map
            .into_values()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.arguments
                    }
                })
            })
            .collect();
        message.insert("tool_calls".into(), Value::Array(calls));
    }

    let id = first
        .get("id")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String(format!("chatcmpl-{}", now_millis())));
    let created = first
        .get("created")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!(now_secs()));
    let model = first
        .get("model")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| {
            Value::String(if fallback_model.is_empty() {
                MODEL_FALLBACK.to_string()
            } else {
                fallback_model.to_string()
            })
        });

    let mut result = Map::new();
    result.insert("id".into(), id);
    result.insert("object".into(), Value::String("chat.completion".into()));
    result.insert("created".into(), created);
    result.insert("model".into(), model);
    result.insert(
        "choices".into(),
        json!([{
            "index": 0,
            "message": Value::Object(message),
            "finish_reason": finish_reason
        }]),
    );
    if let Some(u) = usage {
        result.insert("usage".into(), u);
    }

    Some(Value::Object(result))
}

/// `parseSSEToOpenAIResponse(sseText, model)`:
/// aggregate an OpenAI Chat Completions SSE stream or an OpenAI Responses API SSE
/// stream into a single OpenAI `chat.completion` object (or `{"error": ...}` when an
/// error frame was encountered). Returns `None` when nothing parseable was found.
pub fn parse_sse_to_openai_response(sse_text: &str, model: &str) -> Option<Value> {
    let mut frames: Vec<(Option<String>, Value)> = Vec::new();
    let mut current_event: Option<String> = None;
    let mut stream_error: Option<Value> = None;

    for line in sse_text.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_event = None;
            continue;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            let name = ev.trim();
            if !name.is_empty() {
                current_event = Some(name.to_string());
            }
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            current_event = None;
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
            current_event = None;
            continue;
        };

        let ev = current_event.take();
        let ev_type = ev
            .as_deref()
            .or_else(|| parsed.get("type").and_then(Value::as_str));

        if let Some(err) = parsed.get("error").filter(|v| truthy(Some(v))) {
            stream_error = Some(err.clone());
            continue;
        }
        if matches!(ev_type, Some("response.failed") | Some("error")) {
            let err = parsed
                .get("response")
                .and_then(|r| r.get("error"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({ "message": "Upstream SSE stream failed" }));
            stream_error = Some(err);
            continue;
        }

        frames.push((ev, parsed));
    }

    if let Some(err) = stream_error {
        return Some(json!({ "error": err }));
    }
    if frames.is_empty() {
        return None;
    }

    let is_responses = frames
        .iter()
        .any(|(ev, data)| is_responses_frame(ev.as_deref(), data));
    if is_responses {
        fold_responses_frames(&frames, model)
    } else {
        let chunks: Vec<Value> = frames.into_iter().map(|(_, v)| v).collect();
        fold_openai_chat_chunks(&chunks, model)
    }
}

/// Extract the native Responses API JSON object from a `response.completed` or
/// `response.incomplete` SSE stream verbatim (preserving `encrypted_content`,
/// annotations, native item IDs, and output ordering when client format is `OpenAiResponses`).
pub fn extract_native_responses_json(raw_sse: &str) -> Option<Value> {
    let mut current_event: Option<String> = None;
    let mut terminal_response: Option<Value> = None;
    let mut stream_error: Option<Value> = None;

    for raw_line in raw_sse.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with(':') {
            continue;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            current_event = Some(ev.trim().to_string());
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let payload = rest.trim();
        if payload.is_empty() || payload == "[DONE]" {
            current_event = None;
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(payload) else {
            current_event = None;
            continue;
        };
        let ev = current_event.take();
        let ev_type = ev
            .as_deref()
            .or_else(|| parsed.get("type").and_then(Value::as_str));

        if let Some(err) = parsed.get("error").filter(|v| truthy(Some(v))) {
            stream_error = Some(err.clone());
            continue;
        }
        if matches!(ev_type, Some("response.failed") | Some("error")) {
            let err = parsed
                .get("response")
                .and_then(|r| r.get("error"))
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| json!({ "message": "Upstream Responses stream failed" }));
            stream_error = Some(err);
            continue;
        }
        if matches!(
            ev_type,
            Some("response.completed") | Some("response.incomplete") | Some("response.done")
        ) {
            if let Some(resp_obj) = parsed.get("response").filter(|v| v.is_object()) {
                terminal_response = Some(resp_obj.clone());
            }
        }
    }

    if let Some(err) = stream_error {
        return Some(json!({ "error": err }));
    }
    terminal_response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_sse_text_reasoning_and_usage() {
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"created\":1700000000,\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\"plan \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning\":\"more\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello \"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
            "data: [DONE]\n\n"
        );
        let out = parse_sse_to_openai_response(sse, "fallback").unwrap();
        assert_eq!(out["id"], json!("chatcmpl-1"));
        assert_eq!(out["object"], json!("chat.completion"));
        assert_eq!(out["model"], json!("gpt-4o"));
        assert_eq!(
            out["choices"][0]["message"]["content"],
            json!("Hello world")
        );
        assert_eq!(
            out["choices"][0]["message"]["reasoning_content"],
            json!("plan more")
        );
        assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
        assert_eq!(out["usage"]["total_tokens"], json!(15));
    }

    #[test]
    fn openai_sse_tool_calls_sorted_by_index() {
        let sse = concat!(
            "data: {\"id\":\"chatcmpl-t\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_b\",\"function\":{\"name\":\"b\",\"arguments\":\"{\\\"x\\\":\"}},{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"a\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: {\"id\":\"chatcmpl-t\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":1,\"function\":{\"arguments\":\"2}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: [DONE]\n\n"
        );
        let out = parse_sse_to_openai_response(sse, "m").unwrap();
        assert_eq!(out["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        let calls = out["choices"][0]["message"]["tool_calls"]
            .as_array()
            .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["id"], json!("call_a"));
        assert_eq!(calls[1]["id"], json!("call_b"));
        assert_eq!(calls[1]["function"]["arguments"], json!("{\"x\":2}"));
    }

    #[test]
    fn openai_sse_error_prefers_error_over_partial_content() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "data: {\"error\":{\"status\":429,\"message\":\"Rate limited\"}}\n\n",
            "data: [DONE]\n\n"
        );
        let out = parse_sse_to_openai_response(sse, "m").unwrap();
        assert_eq!(out["error"]["status"], json!(429));
        assert_eq!(out["error"]["message"], json!("Rate limited"));
        assert!(out.get("choices").is_none());
    }

    #[test]
    fn responses_sse_output_items_text_reasoning_usage() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_123\",\"created_at\":1700000000,\"model\":\"gpt-5\"}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"summary\":[{\"type\":\"summary_text\",\"text\":\"step 1\"}]}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":1,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"\"}]}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":2,\"item\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"Final answer\"}]}}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"output_tokens\":25,\"total_tokens\":125,\"input_tokens_details\":{\"cached_tokens\":40},\"output_tokens_details\":{\"reasoning_tokens\":10}}}}\n\n"
        );
        let out = parse_sse_to_openai_response(sse, "fallback").unwrap();
        assert_eq!(out["id"], json!("resp_123"));
        assert_eq!(out["model"], json!("gpt-5"));
        assert_eq!(
            out["choices"][0]["message"]["content"],
            json!("Final answer")
        );
        assert_eq!(
            out["choices"][0]["message"]["reasoning_content"],
            json!("step 1")
        );
        assert_eq!(out["choices"][0]["finish_reason"], json!("stop"));
        assert_eq!(out["usage"]["prompt_tokens"], json!(100));
        assert_eq!(out["usage"]["completion_tokens"], json!(25));
        assert_eq!(out["usage"]["total_tokens"], json!(125));
        assert_eq!(
            out["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(40)
        );
        assert_eq!(
            out["usage"]["completion_tokens_details"]["reasoning_tokens"],
            json!(10)
        );
    }

    #[test]
    fn responses_sse_tool_calls_and_incomplete_and_failed() {
        let sse_tools = concat!(
            "event: response.created\n",
            "data: {\"response\":{\"id\":\"resp_t\",\"created_at\":1700000001}}\n\n",
            "event: response.output_item.done\n",
            "data: {\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"lookup\",\"arguments\":\"{\\\"q\\\":\\\"a\\\"}\"}}\n\n",
            "event: response.completed\n",
            "data: {\"response\":{\"usage\":{\"input_tokens\":12,\"output_tokens\":7}}}\n\n"
        );
        let out = parse_sse_to_openai_response(sse_tools, "codex-m").unwrap();
        assert_eq!(out["model"], json!("codex-m"));
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(out["choices"][0]["message"]["content"], Value::Null);
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["function"]["name"],
            json!("lookup")
        );

        let sse_incomplete = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"cut off\"}\n\n",
            "event: response.incomplete\n",
            "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
        );
        let inc = parse_sse_to_openai_response(sse_incomplete, "m").unwrap();
        assert_eq!(inc["choices"][0]["message"]["content"], json!("cut off"));
        assert_eq!(inc["choices"][0]["finish_reason"], json!("length"));

        let sse_failed = concat!(
            "event: response.failed\n",
            "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"status\":503,\"message\":\"Overloaded\"}}}\n\n"
        );
        let err = parse_sse_to_openai_response(sse_failed, "m").unwrap();
        assert_eq!(err["error"]["status"], json!(503));
        assert_eq!(err["error"]["message"], json!("Overloaded"));
    }

    #[test]
    fn responses_sse_streaming_deltas_and_anthropic_cache_folding() {
        let sse = concat!(
            "event: response.created\n",
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_d\",\"created_at\":1700000002,\"model\":\"codex-1\"}}\n\n",
            "event: response.reasoning_summary_text.delta\n",
            "data: {\"type\":\"response.reasoning_summary_text.delta\",\"delta\":\"thinking...\"}\n\n",
            "event: response.output_item.added\n",
            "data: {\"type\":\"response.output_item.added\",\"item\":{\"id\":\"fc_a\",\"type\":\"function_call\",\"call_id\":\"call_a\",\"name\":\"shell\"}}\n\n",
            "event: response.function_call_arguments.delta\n",
            "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_a\",\"delta\":\"{\\\"cmd\\\":\\\"ls\\\"}\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":500,\"cache_creation_input_tokens\":50,\"output_tokens\":20}}}\n\n"
        );
        let out = parse_sse_to_openai_response(sse, "fallback").unwrap();
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(
            out["choices"][0]["message"]["reasoning_content"],
            json!("thinking...")
        );
        assert_eq!(
            out["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"],
            json!("{\"cmd\":\"ls\"}")
        );
        // Anthropic-style cache counters folded into prompt_tokens: 100 + 500 + 50 = 650
        assert_eq!(out["usage"]["prompt_tokens"], json!(650));
        assert_eq!(out["usage"]["completion_tokens"], json!(20));
        assert_eq!(out["usage"]["total_tokens"], json!(670));
        assert_eq!(
            out["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(500)
        );
        assert_eq!(
            out["usage"]["prompt_tokens_details"]["cache_creation_tokens"],
            json!(50)
        );
    }

    #[test]
    fn empty_or_done_only_sse_returns_none() {
        assert!(parse_sse_to_openai_response("", "m").is_none());
        assert!(parse_sse_to_openai_response("data: [DONE]\n\n", "m").is_none());
        assert!(parse_sse_to_openai_response("data: {not json}\n\n", "m").is_none());
    }
}

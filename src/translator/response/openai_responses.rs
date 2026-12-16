//! Streaming response translators openai <-> openai-responses
//! (reference: `open-sse/translator/response/openai-responses.js`).
//!
//! OWNER: translator agent "responses".

use crate::formats::Format;
use crate::translator::concerns::reasoning::{extract_reasoning_text, reasoning_delta};
use crate::translator::concerns::tool_call::fallback_tool_call_id;
use crate::translator::concerns::usage::{build_usage, UsageArgs};
use crate::translator::concerns::{build_chunk, js_string, js_stringify, truthy};
use crate::translator::schema::{
    openai_block, openai_finish, responses_item, role, MODEL_FALLBACK,
};
use crate::translator::StreamState;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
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

/// Responses-API streaming state (JS `initState(FORMATS.OPENAI_RESPONSES)` fields
/// plus the lazy fields set by `openaiResponsesToOpenAIResponse`).
#[derive(Debug, Clone, Default)]
pub struct ResponsesState {
    // ---- OpenAI Chat → Responses (client = openai-responses) ----
    pub seq: i64,
    pub response_id: String,
    pub created: i64,
    pub started: bool,
    pub msg_text_buf: BTreeMap<i64, String>,
    pub msg_item_added: BTreeMap<i64, bool>,
    pub msg_content_added: BTreeMap<i64, bool>,
    pub msg_item_done: BTreeMap<i64, bool>,
    pub reasoning_id: String,
    pub reasoning_index: i64,
    pub reasoning_buf: String,
    pub reasoning_part_added: bool,
    pub reasoning_done: bool,
    pub in_thinking: bool,
    pub func_args_buf: BTreeMap<i64, String>,
    pub func_names: BTreeMap<i64, String>,
    pub func_call_ids: BTreeMap<i64, String>,
    pub func_item_added: BTreeMap<i64, bool>,
    pub func_args_done: BTreeMap<i64, bool>,
    pub func_item_done: BTreeMap<i64, bool>,
    /// Responses-shaped usage for `response.completed` (kept separate from `StreamState::usage`).
    pub responses_usage: Option<Value>,
    /// `finish_reason` arrived before usage; `response.completed` waits for the usage trailer.
    pub completion_pending: bool,
    pub completed_sent: bool,
    /// Completed output items keyed by `output_index` for `response.completed.response.output`.
    pub completed_output_items: BTreeMap<i64, Value>,

    // ---- Responses → OpenAI Chat (upstream = openai-responses) ----
    pub r2o_started: bool,
    pub chat_id: Option<String>,
    pub r2o_created: Option<i64>,
    pub tool_call_index: i64,
    pub current_tool_call_id: Option<String>,
    pub resp_tool_chat_index: HashMap<String, i64>,
    pub resp_tool_args_emitted: HashSet<i64>,
    pub error: Option<Value>,
}

impl ResponsesState {
    /// Fresh state for a Responses-format client (`resp_<now>` id, created timestamp).
    pub fn new() -> Self {
        Self {
            response_id: format!("resp_{}", now_millis()),
            created: now_secs(),
            reasoning_index: -1,
            ..Self::default()
        }
    }
}

/// JS `Number.isInteger(v)` over a JSON value.
fn as_js_integer(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_number()?;
    if let Some(i) = n.as_i64() {
        return Some(i);
    }
    if let Some(u) = n.as_u64() {
        return i64::try_from(u).ok();
    }
    let f = n.as_f64()?;
    if f.is_finite() && f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
        Some(f as i64)
    } else {
        None
    }
}

/// Upstream Chat Completions usage → Responses API usage shape (`toResponsesUsage`).
fn to_responses_usage(usage: Option<&Value>) -> Option<Value> {
    let obj = usage?.as_object()?;
    let input_tokens = as_js_integer(obj.get("input_tokens"))
        .or_else(|| as_js_integer(obj.get("prompt_tokens")))?;
    let output_tokens = as_js_integer(obj.get("output_tokens"))
        .or_else(|| as_js_integer(obj.get("completion_tokens")))?;

    if input_tokens + output_tokens <= 0 {
        return None;
    }

    let mut out = Map::new();
    out.insert("input_tokens".into(), json!(input_tokens));
    out.insert("output_tokens".into(), json!(output_tokens));
    out.insert("total_tokens".into(), json!(input_tokens + output_tokens));

    let cached_tokens = as_js_integer(
        obj.get("input_tokens_details")
            .and_then(|d| d.get("cached_tokens")),
    )
    .or_else(|| {
        as_js_integer(
            obj.get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens")),
        )
    });
    let reasoning_tokens = as_js_integer(
        obj.get("output_tokens_details")
            .and_then(|d| d.get("reasoning_tokens")),
    )
    .or_else(|| {
        as_js_integer(
            obj.get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens")),
        )
    });

    if let Some(c) = cached_tokens {
        out.insert("input_tokens_details".into(), json!({ "cached_tokens": c }));
    }
    if let Some(r) = reasoning_tokens {
        out.insert(
            "output_tokens_details".into(),
            json!({ "reasoning_tokens": r }),
        );
    }

    Some(Value::Object(out))
}

fn emit_event(state: &mut StreamState, events: &mut Vec<Value>, event_type: &str, mut data: Value) {
    state.responses.seq += 1;
    if let Some(obj) = data.as_object_mut() {
        obj.insert("sequence_number".into(), json!(state.responses.seq));
    }
    events.push(json!({
        "event": event_type,
        "data": data,
    }));
}

fn ensure_response_meta(state: &mut StreamState) {
    if state.responses.response_id.is_empty() {
        state.responses.response_id = format!("resp_{}", now_millis());
    }
    if state.responses.created == 0 {
        state.responses.created = now_secs();
    }
}

fn record_completed_output_item(state: &mut StreamState, output_index: i64, item: Value) {
    state
        .responses
        .completed_output_items
        .insert(output_index, item);
}

fn collect_completed_output_items(state: &StreamState) -> Vec<Value> {
    state
        .responses
        .completed_output_items
        .values()
        .cloned()
        .collect()
}

fn start_reasoning(state: &mut StreamState, events: &mut Vec<Value>, idx: i64) {
    if state.responses.reasoning_id.is_empty() {
        let reasoning_id = format!("rs_{}_{idx}", state.responses.response_id);
        state.responses.reasoning_id = reasoning_id.clone();
        state.responses.reasoning_index = idx;

        emit_event(
            state,
            events,
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": idx,
                "item": { "id": reasoning_id, "type": responses_item::REASONING, "summary": [] }
            }),
        );

        emit_event(
            state,
            events,
            "response.reasoning_summary_part.added",
            json!({
                "type": "response.reasoning_summary_part.added",
                "item_id": state.responses.reasoning_id,
                "output_index": idx,
                "summary_index": 0,
                "part": { "type": responses_item::SUMMARY_TEXT, "text": "" }
            }),
        );
        state.responses.reasoning_part_added = true;
    }
}

fn emit_reasoning_delta(state: &mut StreamState, events: &mut Vec<Value>, text: &str) {
    if text.is_empty() {
        return;
    }
    state.responses.reasoning_buf.push_str(text);
    let item_id = state.responses.reasoning_id.clone();
    let output_index = state.responses.reasoning_index;
    emit_event(
        state,
        events,
        "response.reasoning_summary_text.delta",
        json!({
            "type": "response.reasoning_summary_text.delta",
            "item_id": item_id,
            "output_index": output_index,
            "summary_index": 0,
            "delta": text
        }),
    );
}

fn close_reasoning(state: &mut StreamState, events: &mut Vec<Value>) {
    if !state.responses.reasoning_id.is_empty() && !state.responses.reasoning_done {
        state.responses.reasoning_done = true;
        let item_id = state.responses.reasoning_id.clone();
        let output_index = state.responses.reasoning_index;
        let text = state.responses.reasoning_buf.clone();

        emit_event(
            state,
            events,
            "response.reasoning_summary_text.done",
            json!({
                "type": "response.reasoning_summary_text.done",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "text": text
            }),
        );

        emit_event(
            state,
            events,
            "response.reasoning_summary_part.done",
            json!({
                "type": "response.reasoning_summary_part.done",
                "item_id": item_id,
                "output_index": output_index,
                "summary_index": 0,
                "part": { "type": responses_item::SUMMARY_TEXT, "text": text }
            }),
        );

        let item = json!({
            "id": item_id,
            "type": responses_item::REASONING,
            "summary": [{ "type": responses_item::SUMMARY_TEXT, "text": text }]
        });

        emit_event(
            state,
            events,
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": output_index,
                "item": item
            }),
        );

        record_completed_output_item(state, output_index, item);
    }
}

fn emit_text_content(state: &mut StreamState, events: &mut Vec<Value>, idx: i64, content: &str) {
    let msg_id = format!("msg_{}_{idx}", state.responses.response_id);

    if !state
        .responses
        .msg_item_added
        .get(&idx)
        .copied()
        .unwrap_or(false)
    {
        state.responses.msg_item_added.insert(idx, true);
        emit_event(
            state,
            events,
            "response.output_item.added",
            json!({
                "type": "response.output_item.added",
                "output_index": idx,
                "item": { "id": msg_id, "type": responses_item::MESSAGE, "content": [], "role": role::ASSISTANT }
            }),
        );
    }

    if !state
        .responses
        .msg_content_added
        .get(&idx)
        .copied()
        .unwrap_or(false)
    {
        state.responses.msg_content_added.insert(idx, true);
        emit_event(
            state,
            events,
            "response.content_part.added",
            json!({
                "type": "response.content_part.added",
                "item_id": msg_id,
                "output_index": idx,
                "content_index": 0,
                "part": { "type": responses_item::OUTPUT_TEXT, "annotations": [], "logprobs": [], "text": "" }
            }),
        );
    }

    emit_event(
        state,
        events,
        "response.output_text.delta",
        json!({
            "type": "response.output_text.delta",
            "item_id": msg_id,
            "output_index": idx,
            "content_index": 0,
            "delta": content,
            "logprobs": []
        }),
    );

    state
        .responses
        .msg_text_buf
        .entry(idx)
        .or_default()
        .push_str(content);
}

fn close_message(state: &mut StreamState, events: &mut Vec<Value>, idx: i64) {
    let added = state
        .responses
        .msg_item_added
        .get(&idx)
        .copied()
        .unwrap_or(false);
    let done = state
        .responses
        .msg_item_done
        .get(&idx)
        .copied()
        .unwrap_or(false);
    if added && !done {
        state.responses.msg_item_done.insert(idx, true);
        let full_text = state
            .responses
            .msg_text_buf
            .get(&idx)
            .cloned()
            .unwrap_or_default();
        let msg_id = format!("msg_{}_{idx}", state.responses.response_id);

        emit_event(
            state,
            events,
            "response.output_text.done",
            json!({
                "type": "response.output_text.done",
                "item_id": msg_id,
                "output_index": idx,
                "content_index": 0,
                "text": full_text,
                "logprobs": []
            }),
        );

        emit_event(
            state,
            events,
            "response.content_part.done",
            json!({
                "type": "response.content_part.done",
                "item_id": msg_id,
                "output_index": idx,
                "content_index": 0,
                "part": { "type": responses_item::OUTPUT_TEXT, "annotations": [], "logprobs": [], "text": full_text }
            }),
        );

        let item = json!({
            "id": msg_id,
            "type": responses_item::MESSAGE,
            "content": [{ "type": responses_item::OUTPUT_TEXT, "annotations": [], "logprobs": [], "text": full_text }],
            "role": role::ASSISTANT
        });

        emit_event(
            state,
            events,
            "response.output_item.done",
            json!({
                "type": "response.output_item.done",
                "output_index": idx,
                "item": item
            }),
        );

        record_completed_output_item(state, idx, item);
    }
}

fn is_custom_tool(state: &StreamState, name: Option<&str>) -> bool {
    name.is_some_and(|n| !n.is_empty() && state.custom_tool_names.contains(n))
}

fn extract_custom_tool_input(arguments_text: &str) -> String {
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(arguments_text) {
        if let Some(Value::String(input)) = parsed.get("input") {
            return input.clone();
        }
    }
    arguments_text.to_string()
}

fn build_tool_call_item(custom: bool, call_id: &str, name: &str, payload: &str) -> Value {
    let mut item = Map::new();
    item.insert(
        "id".into(),
        Value::String(format!("{}_{call_id}", if custom { "ctc" } else { "fc" })),
    );
    item.insert(
        "type".into(),
        Value::String(
            if custom {
                responses_item::CUSTOM_TOOL_CALL
            } else {
                responses_item::FUNCTION_CALL
            }
            .into(),
        ),
    );
    if custom {
        item.insert("input".into(), Value::String(payload.to_string()));
    } else {
        item.insert("arguments".into(), Value::String(payload.to_string()));
    }
    item.insert("call_id".into(), Value::String(call_id.to_string()));
    item.insert("name".into(), Value::String(name.to_string()));
    Value::Object(item)
}

fn emit_tool_call(state: &mut StreamState, events: &mut Vec<Value>, tc: &Value) {
    let tc_idx = tc.get("index").and_then(Value::as_i64).unwrap_or(0);
    let new_call_id = tc
        .get("id")
        .filter(|v| truthy(Some(v)))
        .map(js_string)
        .filter(|s| !s.is_empty());
    let func_name = tc
        .get("function")
        .and_then(|f| f.get("name"))
        .filter(|v| truthy(Some(v)))
        .map(js_string)
        .filter(|s| !s.is_empty());

    if let Some(name) = func_name {
        state.responses.func_names.insert(tc_idx, name);
    }
    if let Some(ref cid) = new_call_id {
        state.responses.func_call_ids.insert(tc_idx, cid.clone());
    }

    let call_id = state.responses.func_call_ids.get(&tc_idx).cloned();
    let stored_name = state.responses.func_names.get(&tc_idx).cloned();
    let already_added = state
        .responses
        .func_item_added
        .get(&tc_idx)
        .copied()
        .unwrap_or(false);

    if !already_added {
        if let (Some(cid), Some(name)) = (&call_id, &stored_name) {
            state.responses.func_item_added.insert(tc_idx, true);
            let custom = is_custom_tool(state, Some(name.as_str()));
            let item = build_tool_call_item(custom, cid, name, "");
            emit_event(
                state,
                events,
                "response.output_item.added",
                json!({
                    "type": "response.output_item.added",
                    "output_index": tc_idx,
                    "item": item
                }),
            );
        }
    }

    state.responses.func_args_buf.entry(tc_idx).or_default();

    if let Some(args_val) = tc
        .get("function")
        .and_then(|f| f.get("arguments"))
        .filter(|v| truthy(Some(v)))
    {
        let args_str = match args_val {
            Value::String(s) => s.clone(),
            other => js_string(other),
        };
        let ref_call_id = state
            .responses
            .func_call_ids
            .get(&tc_idx)
            .cloned()
            .or(new_call_id);
        let item_added = state
            .responses
            .func_item_added
            .get(&tc_idx)
            .copied()
            .unwrap_or(false);
        let custom = is_custom_tool(
            state,
            state.responses.func_names.get(&tc_idx).map(String::as_str),
        );
        if item_added && !custom {
            if let Some(ref_cid) = ref_call_id {
                emit_event(
                    state,
                    events,
                    "response.function_call_arguments.delta",
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": format!("fc_{ref_cid}"),
                        "output_index": tc_idx,
                        "delta": args_str
                    }),
                );
            }
        }
        state
            .responses
            .func_args_buf
            .entry(tc_idx)
            .or_default()
            .push_str(&args_str);
    }
}

fn close_tool_call(state: &mut StreamState, events: &mut Vec<Value>, idx: i64) {
    let Some(call_id) = state.responses.func_call_ids.get(&idx).cloned() else {
        return;
    };
    if call_id.is_empty()
        || state
            .responses
            .func_item_done
            .get(&idx)
            .copied()
            .unwrap_or(false)
    {
        return;
    }

    let args = state
        .responses
        .func_args_buf
        .get(&idx)
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or_else(|| "{}".to_string());
    let name = state
        .responses
        .func_names
        .get(&idx)
        .cloned()
        .unwrap_or_default();
    let custom = is_custom_tool(
        state,
        if name.is_empty() {
            None
        } else {
            Some(name.as_str())
        },
    );

    let item = if custom {
        let input = extract_custom_tool_input(&args);
        emit_event(
            state,
            events,
            "response.custom_tool_call_input.delta",
            json!({
                "type": "response.custom_tool_call_input.delta",
                "item_id": format!("ctc_{call_id}"),
                "output_index": idx,
                "delta": input
            }),
        );
        emit_event(
            state,
            events,
            "response.custom_tool_call_input.done",
            json!({
                "type": "response.custom_tool_call_input.done",
                "item_id": format!("ctc_{call_id}"),
                "output_index": idx,
                "input": input
            }),
        );
        build_tool_call_item(true, &call_id, &name, &input)
    } else {
        emit_event(
            state,
            events,
            "response.function_call_arguments.done",
            json!({
                "type": "response.function_call_arguments.done",
                "item_id": format!("fc_{call_id}"),
                "output_index": idx,
                "arguments": args
            }),
        );
        build_tool_call_item(false, &call_id, &name, &args)
    };

    emit_event(
        state,
        events,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "output_index": idx,
            "item": item
        }),
    );

    record_completed_output_item(state, idx, item);
    state.responses.func_item_done.insert(idx, true);
    state.responses.func_args_done.insert(idx, true);
}

fn send_completed(state: &mut StreamState, events: &mut Vec<Value>) {
    if state.responses.completed_sent {
        return;
    }
    ensure_response_meta(state);
    state.responses.completed_sent = true;

    let mut resp = Map::new();
    resp.insert(
        "id".into(),
        Value::String(state.responses.response_id.clone()),
    );
    resp.insert("object".into(), Value::String("response".into()));
    resp.insert("created_at".into(), json!(state.responses.created));
    resp.insert("status".into(), Value::String("completed".into()));
    resp.insert("background".into(), Value::Bool(false));
    resp.insert("error".into(), Value::Null);
    resp.insert(
        "output".into(),
        Value::Array(collect_completed_output_items(state)),
    );
    if let Some(usage) = state.responses.responses_usage.clone() {
        resp.insert("usage".into(), usage);
    }

    emit_event(
        state,
        events,
        "response.completed",
        json!({
            "type": "response.completed",
            "response": Value::Object(resp)
        }),
    );
}

fn flush_events(state: &mut StreamState) -> Vec<Value> {
    if state.responses.completed_sent {
        return Vec::new();
    }
    let mut events = Vec::new();

    let msg_indices: Vec<i64> = state.responses.msg_item_added.keys().copied().collect();
    for i in msg_indices {
        close_message(state, &mut events, i);
    }
    close_reasoning(state, &mut events);
    let fc_indices: Vec<i64> = state.responses.func_call_ids.keys().copied().collect();
    for i in fc_indices {
        close_tool_call(state, &mut events, i);
    }
    send_completed(state, &mut events);

    events
}

/// `openaiToOpenAIResponsesResponse(chunk, state)`:
/// translate OpenAI Chat Completions stream chunks into Responses API `{ event, data }` events.
pub fn openai_to_openai_responses_response(
    chunk: Option<Value>,
    state: &mut StreamState,
) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return flush_events(state);
    };

    // Capture usage before the choices guard: OpenAI may send it in a trailer
    // whose choices array is empty.
    if let Some(ru) = to_responses_usage(chunk.get("usage")) {
        state.responses.responses_usage = Some(ru);
    }

    let choices = chunk.get("choices").and_then(Value::as_array);
    let Some(choice) = choices.and_then(|arr| arr.first()) else {
        return if state.responses.completion_pending && state.responses.responses_usage.is_some() {
            flush_events(state)
        } else {
            Vec::new()
        };
    };

    let mut events = Vec::new();
    let idx = choice.get("index").and_then(Value::as_i64).unwrap_or(0);
    let empty_delta = Value::Object(Map::new());
    let delta = choice.get("delta").unwrap_or(&empty_delta);

    // Emit initial events
    if !state.responses.started {
        state.responses.started = true;
        ensure_response_meta(state);
        if let Some(id_val) = chunk.get("id").filter(|v| truthy(Some(v))) {
            state.responses.response_id = format!("resp_{}", js_string(id_val));
        }

        let resp_id = state.responses.response_id.clone();
        let created = state.responses.created;

        emit_event(
            state,
            &mut events,
            "response.created",
            json!({
                "type": "response.created",
                "response": {
                    "id": resp_id,
                    "object": "response",
                    "created_at": created,
                    "status": "in_progress",
                    "background": false,
                    "error": null,
                    "output": []
                }
            }),
        );

        emit_event(
            state,
            &mut events,
            "response.in_progress",
            json!({
                "type": "response.in_progress",
                "response": {
                    "id": resp_id,
                    "object": "response",
                    "created_at": created,
                    "status": "in_progress"
                }
            }),
        );
    }

    // Handle reasoning across vendor shapes (reasoning_content / reasoning / reasoning_details)
    let reasoning_text = extract_reasoning_text(delta);
    if !reasoning_text.is_empty() {
        start_reasoning(state, &mut events, idx);
        emit_reasoning_delta(state, &mut events, &reasoning_text);
    }

    // Handle text content (including inline <think>...</think> tags)
    if let Some(Value::String(raw_content)) = delta.get("content") {
        if !raw_content.is_empty() {
            let mut content = raw_content.clone();

            if content.contains("<think>") {
                state.responses.in_thinking = true;
                content = content.replacen("<think>", "", 1);
                start_reasoning(state, &mut events, idx);
            }

            if let Some((think_part, text_part)) = content.split_once("</think>") {
                if !think_part.is_empty() {
                    emit_reasoning_delta(state, &mut events, think_part);
                }
                close_reasoning(state, &mut events);
                state.responses.in_thinking = false;
                content = text_part.to_string();
            }

            if state.responses.in_thinking && !content.is_empty() {
                emit_reasoning_delta(state, &mut events, &content);
                return events;
            }

            if !content.is_empty() {
                close_reasoning(state, &mut events);
                emit_text_content(state, &mut events, idx, &content);
            }
        }
    }

    // Handle tool_calls (empty array is truthy in JS; require a non-empty call list)
    if let Some(Value::Array(tool_calls)) = delta.get("tool_calls") {
        if !tool_calls.is_empty() {
            close_reasoning(state, &mut events);
            close_message(state, &mut events, idx);
            for tc in tool_calls {
                emit_tool_call(state, &mut events, tc);
            }
        }
    }

    // Handle finish_reason
    if truthy(choice.get("finish_reason")) {
        let msg_indices: Vec<i64> = state.responses.msg_item_added.keys().copied().collect();
        for i in msg_indices {
            close_message(state, &mut events, i);
        }
        close_reasoning(state, &mut events);
        let fc_indices: Vec<i64> = state.responses.func_call_ids.keys().copied().collect();
        for i in fc_indices {
            close_tool_call(state, &mut events, i);
        }

        let flush_reaches_us = state.target_format == Some(Format::OpenAi);
        if state.responses.responses_usage.is_some() || !flush_reaches_us {
            send_completed(state, &mut events);
        } else {
            state.responses.completion_pending = true;
        }
    }

    events
}

fn compute_finish_reason(state: &StreamState) -> &'static str {
    if state.responses.tool_call_index > 0 || state.responses.current_tool_call_id.is_some() {
        openai_finish::TOOL_CALLS
    } else {
        openai_finish::STOP
    }
}

fn as_nonzero_i64(v: Option<&Value>) -> Option<i64> {
    let f = v?.as_f64()?;
    if f != 0.0 && f.is_finite() {
        Some(f as i64)
    } else {
        None
    }
}

/// `openaiResponsesToOpenAIResponse(chunk, state)`:
/// translate OpenAI Responses API events into OpenAI Chat Completions chunks.
pub fn openai_responses_to_openai_response(
    chunk: Option<Value>,
    state: &mut StreamState,
) -> Vec<Value> {
    let model_val = Value::String(
        state
            .model
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(MODEL_FALLBACK)
            .to_string(),
    );

    let Some(chunk) = chunk else {
        // Flush: send final chunk with finish_reason
        if state.finish_reason_sent || !state.responses.r2o_started {
            return Vec::new();
        }
        let finish_reason = compute_finish_reason(state);
        state.finish_reason_sent = true;
        state.finish_reason = Some(finish_reason.to_string());

        let id = Value::String(
            state
                .responses
                .chat_id
                .clone()
                .unwrap_or_else(|| format!("chatcmpl-{}", now_millis())),
        );
        let created = json!(state.responses.r2o_created.unwrap_or_else(now_secs));
        let mut final_chunk =
            build_chunk(&id, &created, &model_val, json!({}), Some(finish_reason));
        if let Some(usage) = state.usage.as_ref().filter(|u| u.is_object()) {
            if let Some(obj) = final_chunk.as_object_mut() {
                obj.insert("usage".into(), usage.clone());
            }
        }
        return vec![final_chunk];
    };

    let event_type = chunk
        .get("type")
        .filter(|v| truthy(Some(v)))
        .or_else(|| chunk.get("event").filter(|v| truthy(Some(v))))
        .and_then(Value::as_str);
    let data = chunk
        .get("data")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&chunk);

    if !state.responses.r2o_started {
        state.responses.r2o_started = true;
        state.responses.chat_id = Some(format!("chatcmpl-{}", now_millis()));
        state.responses.r2o_created = Some(now_secs());
        state.responses.tool_call_index = 0;
        state.responses.current_tool_call_id = None;
    }

    let id = Value::String(
        state
            .responses
            .chat_id
            .clone()
            .unwrap_or_else(|| format!("chatcmpl-{}", now_millis())),
    );
    let created = json!(state.responses.r2o_created.unwrap_or_else(now_secs));

    match event_type {
        Some("response.output_text.delta") => {
            let Some(delta) = data.get("delta").filter(|v| truthy(Some(v))) else {
                return Vec::new();
            };
            vec![build_chunk(
                &id,
                &created,
                &model_val,
                json!({ "content": delta }),
                None,
            )]
        }
        Some("response.output_text.done") => Vec::new(),
        Some("response.output_item.added") => {
            let Some(item) = data.get("item") else {
                return Vec::new();
            };
            let item_type = item.get("type").and_then(Value::as_str);
            if item_type != Some(responses_item::FUNCTION_CALL)
                && item_type != Some(responses_item::CUSTOM_TOOL_CALL)
            {
                return Vec::new();
            }

            let call_id = item
                .get("call_id")
                .filter(|v| truthy(Some(v)))
                .map(js_string)
                .unwrap_or_else(|| fallback_tool_call_id(None));
            state.responses.current_tool_call_id = Some(call_id.clone());

            let key = item
                .get("id")
                .filter(|v| truthy(Some(v)))
                .or_else(|| data.get("item_id").filter(|v| truthy(Some(v))))
                .map(js_string)
                .or_else(|| Some(call_id.clone()));

            let idx = if let Some(ref k) = key {
                if let Some(&existing) = state.responses.resp_tool_chat_index.get(k) {
                    existing
                } else {
                    let next = state.responses.tool_call_index;
                    state.responses.tool_call_index += 1;
                    state.responses.resp_tool_chat_index.insert(k.clone(), next);
                    next
                }
            } else {
                let next = state.responses.tool_call_index;
                state.responses.tool_call_index += 1;
                next
            };

            let name = item
                .get("name")
                .filter(|v| truthy(Some(v)))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));

            vec![build_chunk(
                &id,
                &created,
                &model_val,
                json!({
                    "tool_calls": [{
                        "index": idx,
                        "id": call_id,
                        "type": openai_block::FUNCTION,
                        "function": { "name": name, "arguments": "" }
                    }]
                }),
                None,
            )]
        }
        Some("response.function_call_arguments.delta")
        | Some("response.custom_tool_call_input.delta") => {
            let Some(args_delta) = data.get("delta").filter(|v| truthy(Some(v))) else {
                return Vec::new();
            };
            let known = data
                .get("item_id")
                .and_then(Value::as_str)
                .and_then(|k| state.responses.resp_tool_chat_index.get(k).copied());
            let fallback_idx = (if state.responses.tool_call_index != 0 {
                state.responses.tool_call_index
            } else {
                1
            } - 1)
                .max(0);
            let idx = known.unwrap_or(fallback_idx);
            state.responses.resp_tool_args_emitted.insert(idx);

            vec![build_chunk(
                &id,
                &created,
                &model_val,
                json!({
                    "tool_calls": [{ "index": idx, "function": { "arguments": args_delta } }]
                }),
                None,
            )]
        }
        Some("response.output_item.done") => {
            let item = data.get("item");
            let item_type = item.and_then(|i| i.get("type")).and_then(Value::as_str);
            if item_type != Some(responses_item::FUNCTION_CALL)
                && item_type != Some(responses_item::CUSTOM_TOOL_CALL)
            {
                return Vec::new();
            }
            let key = item
                .and_then(|i| i.get("id"))
                .filter(|v| truthy(Some(v)))
                .or_else(|| data.get("item_id").filter(|v| truthy(Some(v))))
                .map(js_string);
            let known = key
                .as_deref()
                .and_then(|k| state.responses.resp_tool_chat_index.get(k).copied());
            let fallback_idx = (if state.responses.tool_call_index != 0 {
                state.responses.tool_call_index
            } else {
                1
            } - 1)
                .max(0);
            let idx = known.unwrap_or(fallback_idx);

            if let Some(full_args) = item
                .and_then(|i| i.get("arguments"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if state.responses.resp_tool_args_emitted.insert(idx) {
                    return vec![build_chunk(
                        &id,
                        &created,
                        &model_val,
                        json!({
                            "tool_calls": [{ "index": idx, "function": { "arguments": full_args } }]
                        }),
                        None,
                    )];
                }
            }
            Vec::new()
        }
        Some("response.completed") | Some("response.done") => {
            if let Some(ru) = data
                .get("response")
                .and_then(|r| r.get("usage"))
                .filter(|u| u.is_object())
            {
                let input_tokens = as_nonzero_i64(ru.get("input_tokens"))
                    .or_else(|| as_nonzero_i64(ru.get("prompt_tokens")))
                    .unwrap_or(0);
                let output_tokens = as_nonzero_i64(ru.get("output_tokens"))
                    .or_else(|| as_nonzero_i64(ru.get("completion_tokens")))
                    .unwrap_or(0);
                let cache_read_tokens = as_nonzero_i64(
                    ru.get("input_tokens_details")
                        .and_then(|d| d.get("cached_tokens")),
                )
                .or_else(|| as_nonzero_i64(ru.get("cache_read_input_tokens")))
                .unwrap_or(0);

                state.usage = Some(build_usage(UsageArgs {
                    prompt_tokens: input_tokens,
                    completion_tokens: output_tokens,
                    total_tokens: input_tokens + output_tokens,
                    cached_tokens: cache_read_tokens,
                    cache_creation_tokens: 0,
                    reasoning_tokens: 0,
                }));
            }

            if !state.finish_reason_sent {
                let finish_reason = compute_finish_reason(state);
                state.finish_reason_sent = true;
                state.finish_reason = Some(finish_reason.to_string());

                let mut final_chunk =
                    build_chunk(&id, &created, &model_val, json!({}), Some(finish_reason));
                if let Some(usage) = state.usage.as_ref().filter(|u| u.is_object()) {
                    if let Some(obj) = final_chunk.as_object_mut() {
                        obj.insert("usage".into(), usage.clone());
                    }
                }
                return vec![final_chunk];
            }
            Vec::new()
        }
        Some("error") | Some("response.failed") => {
            if state.finish_reason_sent {
                return Vec::new();
            }
            let error = data
                .get("error")
                .filter(|v| truthy(Some(v)))
                .or_else(|| {
                    data.get("response")
                        .and_then(|r| r.get("error"))
                        .filter(|v| truthy(Some(v)))
                })
                .cloned();
            if let Some(err) = error {
                state.responses.error = Some(err.clone());
                state.finish_reason_sent = true;
                let msg = err
                    .get("message")
                    .filter(|v| truthy(Some(v)))
                    .map(js_string)
                    .unwrap_or_else(|| js_stringify(&err));
                return vec![build_chunk(
                    &id,
                    &created,
                    &model_val,
                    json!({ "content": format!("[Error] {msg}") }),
                    Some(openai_finish::STOP),
                )];
            }
            Vec::new()
        }
        Some("response.reasoning_summary_text.delta") => {
            let Some(delta_val) = data.get("delta").filter(|v| truthy(Some(v))) else {
                return Vec::new();
            };
            let text = match delta_val {
                Value::String(s) => s.clone(),
                other => js_string(other),
            };
            vec![build_chunk(
                &id,
                &created,
                &model_val,
                reasoning_delta(&text, false),
                None,
            )]
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_to_responses_defers_completion_for_usage_trailer() {
        let mut state = StreamState::new(Format::OpenAiResponses);
        state.target_format = Some(Format::OpenAi);

        let e1 = openai_to_openai_responses_response(
            Some(json!({
                "id": "chatcmpl-1",
                "choices": [{ "index": 0, "delta": { "role": "assistant", "content": "Hi" }, "finish_reason": null }]
            })),
            &mut state,
        );
        assert_eq!(e1[0]["event"], json!("response.created"));
        assert_eq!(e1[1]["event"], json!("response.in_progress"));
        assert_eq!(e1[4]["event"], json!("response.output_text.delta"));

        let e2 = openai_to_openai_responses_response(
            Some(json!({
                "id": "chatcmpl-1",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
            })),
            &mut state,
        );
        assert!(!e2.iter().any(|e| e["event"] == "response.completed"));
        assert!(state.responses.completion_pending);

        let e3 = openai_to_openai_responses_response(
            Some(json!({
                "id": "chatcmpl-1",
                "choices": [],
                "usage": {
                    "prompt_tokens": 300,
                    "completion_tokens": 20,
                    "total_tokens": 999,
                    "prompt_tokens_details": { "cached_tokens": 100 },
                    "completion_tokens_details": { "reasoning_tokens": 5 }
                }
            })),
            &mut state,
        );
        assert_eq!(e3.len(), 1);
        assert_eq!(e3[0]["event"], json!("response.completed"));
        assert_eq!(
            e3[0]["data"]["response"]["usage"],
            json!({
                "input_tokens": 300,
                "output_tokens": 20,
                "total_tokens": 320,
                "input_tokens_details": { "cached_tokens": 100 },
                "output_tokens_details": { "reasoning_tokens": 5 }
            })
        );
        assert_eq!(
            e3[0]["data"]["response"]["output"][0]["content"][0]["text"],
            json!("Hi")
        );
    }

    #[test]
    fn responses_to_openai_parallel_tool_calls_keep_indices() {
        let mut state = StreamState::new(Format::OpenAi);
        state.model = Some("gpt-5".into());

        let events = vec![
            json!({ "type": "response.output_item.added", "item": { "id": "fc_0", "type": "function_call", "call_id": "call_0", "name": "read", "arguments": "" } }),
            json!({ "type": "response.output_item.added", "item": { "id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "" } }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"p\":\"b\"}" }),
            json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_0", "delta": "{\"p\":\"a\"}" }),
            json!({ "type": "response.output_item.done", "item": { "id": "fc_0", "type": "function_call", "call_id": "call_0", "name": "read" } }),
            json!({ "type": "response.output_item.done", "item": { "id": "fc_1", "type": "function_call", "call_id": "call_1", "name": "read" } }),
            json!({ "type": "response.completed", "response": { "usage": { "input_tokens": 10, "output_tokens": 4 } } }),
        ];

        let mut chunks = Vec::new();
        for ev in events {
            chunks.extend(openai_responses_to_openai_response(Some(ev), &mut state));
        }
        assert_eq!(
            chunks[0]["choices"][0]["delta"]["tool_calls"][0]["index"],
            json!(0)
        );
        assert_eq!(
            chunks[1]["choices"][0]["delta"]["tool_calls"][0]["index"],
            json!(1)
        );
        assert_eq!(
            chunks[2]["choices"][0]["delta"]["tool_calls"][0]["index"],
            json!(1)
        );
        assert_eq!(
            chunks[3]["choices"][0]["delta"]["tool_calls"][0]["index"],
            json!(0)
        );
        let last = chunks.last().unwrap();
        assert_eq!(last["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(last["usage"]["total_tokens"], json!(14));
    }
}

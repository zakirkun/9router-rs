//! Streaming response translator (reference: `open-sse/translator/response/claude-to-openai.js`).
//!
//! OWNER: translator agent "claude".

use crate::translator::concerns::finish_reason::to_openai_finish;
use crate::translator::concerns::reasoning::reasoning_delta;
use crate::translator::concerns::usage::to_openai_usage;
use crate::translator::concerns::{build_chunk, js_number_string, truthy};
use crate::translator::schema::{claude_block, openai_block, openai_finish, role};
use crate::translator::StreamState;
use serde_json::{json, Map, Value};

/// Private per-stream state of this translator.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub tool_call_index: i64,
    pub server_tool_block_index: Option<i64>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

fn create_chunk(state: &StreamState, delta: Value, finish_reason: Option<&str>) -> Value {
    let id = Value::String(format!(
        "chatcmpl-{}",
        state.message_id.as_deref().unwrap_or("null")
    ));
    let created = json!(now_secs());
    let model = match &state.model {
        Some(m) => Value::String(m.clone()),
        None => Value::Null,
    };
    build_chunk(&id, &created, &model, delta, finish_reason)
}

fn chunk_index_key(chunk: &Value) -> String {
    match chunk.get("index") {
        Some(Value::Number(n)) => js_number_string(n),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => "undefined".to_string(),
    }
}

fn chunk_index_i64(chunk: &Value) -> Option<i64> {
    chunk.get("index").and_then(Value::as_i64)
}

fn opt_num_i64(obj: &Value, key: &str) -> Option<i64> {
    obj.get(key).and_then(Value::as_f64).map(|f| f as i64)
}

pub fn claude_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return Vec::new();
    };
    if !chunk.is_object() {
        return Vec::new();
    }

    let mut results: Vec<Value> = Vec::new();
    let event = chunk.get("type").and_then(Value::as_str).unwrap_or("");

    match event {
        "message_start" => {
            let msg = chunk.get("message");
            let msg_id = msg
                .and_then(|m| m.get("id"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("msg_{}", now_ms()));
            state.message_id = Some(msg_id);
            state.model = msg
                .and_then(|m| m.get("model"))
                .and_then(Value::as_str)
                .map(str::to_string);
            state.claude_to_openai.tool_call_index = 0;

            if let Some(start_usage) = msg.and_then(|m| m.get("usage")).filter(|u| u.is_object()) {
                let input_tokens = opt_num_i64(start_usage, "input_tokens").unwrap_or(0);
                let cache_read = opt_num_i64(start_usage, "cache_read_input_tokens").unwrap_or(0);
                let cache_creation =
                    opt_num_i64(start_usage, "cache_creation_input_tokens").unwrap_or(0);
                let prompt_tokens = input_tokens + cache_read + cache_creation;
                let mut u = Map::new();
                u.insert("prompt_tokens".into(), json!(prompt_tokens));
                u.insert("completion_tokens".into(), json!(0));
                u.insert("total_tokens".into(), json!(prompt_tokens));
                u.insert("input_tokens".into(), json!(input_tokens));
                u.insert("output_tokens".into(), json!(0));
                if cache_read > 0 {
                    u.insert("cache_read_input_tokens".into(), json!(cache_read));
                }
                if cache_creation > 0 {
                    u.insert("cache_creation_input_tokens".into(), json!(cache_creation));
                }
                state.usage = Some(Value::Object(u));
            }

            results.push(create_chunk(
                state,
                json!({ "role": role::ASSISTANT }),
                None,
            ));
        }

        "content_block_start" => {
            if let Some(block) = chunk.get("content_block") {
                match block.get("type").and_then(Value::as_str) {
                    Some(claude_block::SERVER_TOOL_USE) => {
                        state.claude_to_openai.server_tool_block_index = chunk_index_i64(&chunk);
                    }
                    Some(claude_block::TEXT) => {
                        state.text_block_started = true;
                    }
                    Some(claude_block::TOOL_USE) => {
                        let tool_call_index = state.claude_to_openai.tool_call_index;
                        state.claude_to_openai.tool_call_index += 1;

                        let raw_name = block.get("name").and_then(Value::as_str).unwrap_or("");
                        let tool_name = state
                            .tool_name_map
                            .as_ref()
                            .and_then(|m| m.get(raw_name))
                            .map(String::as_str)
                            .unwrap_or(raw_name);

                        let mut func = Map::new();
                        func.insert("name".into(), Value::String(tool_name.to_string()));
                        func.insert("arguments".into(), Value::String(String::new()));

                        let mut tc = Map::new();
                        tc.insert("index".into(), json!(tool_call_index));
                        if let Some(id) = block.get("id") {
                            tc.insert("id".into(), id.clone());
                        }
                        tc.insert("type".into(), json!(openai_block::FUNCTION));
                        tc.insert("function".into(), Value::Object(func));
                        let tc_val = Value::Object(tc);

                        state
                            .tool_calls
                            .insert(chunk_index_key(&chunk), tc_val.clone());
                        results.push(create_chunk(state, json!({ "tool_calls": [tc_val] }), None));
                    }
                    _ => {}
                }
            }
        }

        "content_block_delta" => {
            if state.claude_to_openai.server_tool_block_index.is_some()
                && chunk_index_i64(&chunk) == state.claude_to_openai.server_tool_block_index
            {
                return results;
            }
            if let Some(delta) = chunk.get("delta") {
                match delta.get("type").and_then(Value::as_str) {
                    Some("text_delta") => {
                        if let Some(text) = delta.get("text").filter(|v| truthy(Some(v))) {
                            results.push(create_chunk(state, json!({ "content": text }), None));
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(thinking) = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            results.push(create_chunk(
                                state,
                                reasoning_delta(thinking, false),
                                None,
                            ));
                        }
                    }
                    Some("input_json_delta") => {
                        if let Some(partial) = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let key = chunk_index_key(&chunk);
                            let tc_info = state.tool_calls.get_mut(&key).map(|tc| {
                                if let Some(args) = tc
                                    .get("function")
                                    .and_then(|f| f.get("arguments"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                {
                                    if let Some(fobj) =
                                        tc.get_mut("function").and_then(Value::as_object_mut)
                                    {
                                        fobj.insert(
                                            "arguments".into(),
                                            Value::String(format!("{args}{partial}")),
                                        );
                                    }
                                }
                                (
                                    tc.get("index").cloned().unwrap_or(Value::Null),
                                    tc.get("id").cloned(),
                                )
                            });
                            if let Some((idx_val, id_opt)) = tc_info {
                                let mut tc_delta = Map::new();
                                tc_delta.insert("index".into(), idx_val);
                                if let Some(id_val) = id_opt {
                                    tc_delta.insert("id".into(), id_val);
                                }
                                tc_delta.insert("function".into(), json!({ "arguments": partial }));
                                results.push(create_chunk(
                                    state,
                                    json!({ "tool_calls": [Value::Object(tc_delta)] }),
                                    None,
                                ));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        "content_block_stop" => {
            if state.claude_to_openai.server_tool_block_index.is_some()
                && chunk_index_i64(&chunk) == state.claude_to_openai.server_tool_block_index
            {
                state.claude_to_openai.server_tool_block_index = Some(-1);
                return results;
            }
            let key = chunk_index_key(&chunk);
            let empty_tc_info = state.tool_calls.get_mut(&key).and_then(|tc| {
                let is_empty = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                    == Some("");
                if !is_empty {
                    return None;
                }
                if let Some(fobj) = tc.get_mut("function").and_then(Value::as_object_mut) {
                    fobj.insert("arguments".into(), Value::String("{}".to_string()));
                }
                Some((
                    tc.get("index").cloned().unwrap_or(Value::Null),
                    tc.get("id").cloned(),
                ))
            });
            if let Some((idx_val, id_opt)) = empty_tc_info {
                let mut tc_delta = Map::new();
                tc_delta.insert("index".into(), idx_val);
                if let Some(id_val) = id_opt {
                    tc_delta.insert("id".into(), id_val);
                }
                tc_delta.insert("function".into(), json!({ "arguments": "{}" }));
                results.push(create_chunk(
                    state,
                    json!({ "tool_calls": [Value::Object(tc_delta)] }),
                    None,
                ));
            }
            state.text_block_started = false;
            state.thinking_block_started = false;
        }

        "message_delta" => {
            if let Some(delta_usage) = chunk.get("usage").filter(|u| u.is_object()) {
                let prev = state.usage.as_ref();
                let prev_num = |k: &str| prev.and_then(|p| opt_num_i64(p, k)).unwrap_or(0);
                let input_tokens = opt_num_i64(delta_usage, "input_tokens")
                    .unwrap_or_else(|| prev_num("input_tokens"));
                let output_tokens = opt_num_i64(delta_usage, "output_tokens").unwrap_or(0);
                let cache_read = opt_num_i64(delta_usage, "cache_read_input_tokens")
                    .unwrap_or_else(|| prev_num("cache_read_input_tokens"));
                let cache_creation = opt_num_i64(delta_usage, "cache_creation_input_tokens")
                    .unwrap_or_else(|| prev_num("cache_creation_input_tokens"));
                let prompt_tokens = input_tokens + cache_read + cache_creation;

                let mut u = Map::new();
                u.insert("prompt_tokens".into(), json!(prompt_tokens));
                u.insert("completion_tokens".into(), json!(output_tokens));
                u.insert("total_tokens".into(), json!(prompt_tokens + output_tokens));
                u.insert("input_tokens".into(), json!(input_tokens));
                u.insert("output_tokens".into(), json!(output_tokens));
                if cache_read > 0 {
                    u.insert("cache_read_input_tokens".into(), json!(cache_read));
                }
                if cache_creation > 0 {
                    u.insert("cache_creation_input_tokens".into(), json!(cache_creation));
                }
                state.usage = Some(Value::Object(u));
            }

            if let Some(stop_reason) = chunk
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let mapped = to_openai_finish(Some(stop_reason), "claude");
                state.finish_reason = Some(mapped.clone());

                if stop_reason == "refusal" {
                    if let Some(explanation) = chunk
                        .get("delta")
                        .and_then(|d| d.get("stop_details"))
                        .and_then(|sd| sd.get("explanation"))
                        .filter(|v| truthy(Some(v)))
                    {
                        results.push(create_chunk(state, json!({ "content": explanation }), None));
                    }
                }

                let mut final_chunk = create_chunk(state, json!({}), Some(&mapped));
                if let Some(ref st_usage) = state.usage {
                    let mut raw = Map::new();
                    raw.insert(
                        "input_tokens".into(),
                        json!(opt_num_i64(st_usage, "input_tokens").unwrap_or(0)),
                    );
                    raw.insert(
                        "output_tokens".into(),
                        json!(opt_num_i64(st_usage, "output_tokens").unwrap_or(0)),
                    );
                    if let Some(cr) = st_usage.get("cache_read_input_tokens") {
                        raw.insert("cache_read_input_tokens".into(), cr.clone());
                    }
                    if let Some(cc) = st_usage.get("cache_creation_input_tokens") {
                        raw.insert("cache_creation_input_tokens".into(), cc.clone());
                    }
                    if let Some(oai_usage) = to_openai_usage(&Value::Object(raw), "claude") {
                        if let Some(fc_obj) = final_chunk.as_object_mut() {
                            fc_obj.insert("usage".into(), oai_usage);
                        }
                    }
                }
                results.push(final_chunk);
                state.finish_reason_sent = true;
            }
        }

        "message_stop" => {
            if !state.finish_reason_sent {
                let finish_reason = state.finish_reason.clone().unwrap_or_else(|| {
                    if !state.tool_calls.is_empty() {
                        openai_finish::TOOL_CALLS.to_string()
                    } else {
                        openai_finish::STOP.to_string()
                    }
                });
                let mut final_chunk = create_chunk(state, json!({}), Some(&finish_reason));
                if let Some(ref st_usage) = state.usage {
                    if st_usage.is_object() {
                        let input_tokens = opt_num_i64(st_usage, "input_tokens").unwrap_or(0);
                        let output_tokens = opt_num_i64(st_usage, "output_tokens").unwrap_or(0);
                        if let Some(fc_obj) = final_chunk.as_object_mut() {
                            fc_obj.insert(
                                "usage".into(),
                                json!({
                                    "prompt_tokens": input_tokens,
                                    "completion_tokens": output_tokens,
                                    "total_tokens": input_tokens + output_tokens
                                }),
                            );
                        }
                    }
                }
                results.push(final_chunk);
                state.finish_reason_sent = true;
            }
        }

        _ => {}
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;
    use indexmap::IndexMap;

    #[test]
    fn streams_thinking_tool_call_and_refusal() {
        let mut state = StreamState::new(Format::OpenAi);
        let mut map = IndexMap::new();
        map.insert("my_tool_ide".into(), "my_tool".into());
        state.tool_name_map = Some(map);

        let r0 = claude_to_openai_response(
            Some(json!({
                "type": "message_start",
                "message": {
                    "id": "msg_123",
                    "model": "claude-sonnet-4",
                    "usage": { "input_tokens": 10, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 2 }
                }
            })),
            &mut state,
        );
        assert_eq!(r0[0]["choices"][0]["delta"]["role"], json!("assistant"));

        let r1 = claude_to_openai_response(
            Some(json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "hmm" }
            })),
            &mut state,
        );
        assert_eq!(
            r1[0]["choices"][0]["delta"]["reasoning_content"],
            json!("hmm")
        );

        // Tool with no args -> closed with "{}" on content_block_stop
        let r2 = claude_to_openai_response(
            Some(json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": { "type": "tool_use", "id": "toolu_1", "name": "my_tool_ide", "input": {} }
            })),
            &mut state,
        );
        assert_eq!(
            r2[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            json!("my_tool")
        );

        let r3 = claude_to_openai_response(
            Some(json!({ "type": "content_block_stop", "index": 1 })),
            &mut state,
        );
        assert_eq!(
            r3[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            json!("{}")
        );

        // message_delta with refusal explanation and usage preserving cache
        let r4 = claude_to_openai_response(
            Some(json!({
                "type": "message_delta",
                "delta": { "stop_reason": "refusal", "stop_details": { "explanation": "Cannot comply." } },
                "usage": { "output_tokens": 7 }
            })),
            &mut state,
        );
        assert_eq!(r4.len(), 2);
        assert_eq!(
            r4[0]["choices"][0]["delta"]["content"],
            json!("Cannot comply.")
        );
        assert_eq!(
            r4[1]["choices"][0]["finish_reason"],
            json!("content_filter")
        );
        assert_eq!(r4[1]["usage"]["prompt_tokens"], json!(16));
        assert_eq!(
            r4[1]["usage"]["prompt_tokens_details"]["cached_tokens"],
            json!(4)
        );
        assert_eq!(
            r4[1]["usage"]["prompt_tokens_details"]["cache_creation_tokens"],
            json!(2)
        );
    }
}

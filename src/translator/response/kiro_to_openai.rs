//! Kiro / AWS CodeWhisperer → OpenAI (and direct Kiro → Claude) streaming response translator
//! (reference: `open-sse/translator/response/kiro-to-openai.js`,
//! `open-sse/translator/response/kiro-to-claude.js`).

use crate::translator::StreamState;
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct State {
    pub response_id: Option<String>,
    pub created: i64,
    pub chunk_index: usize,
    pub tool_index: usize,
    pub tool_index_by_id: HashMap<String, usize>,
    pub had_tool_use: bool,
    // Direct kiro -> claude state
    pub claude_message_start_sent: bool,
    pub claude_next_block_index: i64,
    pub claude_thinking_block_index: i64,
    pub claude_text_block_index: i64,
    pub claude_text_block_closed: bool,
    pub claude_tools: IndexMap<usize, (String, String, i64)>,
    pub claude_tool_arg_buffers: HashMap<usize, String>,
}

fn ensure_meta(state: &mut StreamState) -> (String, i64, String) {
    if state.kiro_to_openai.response_id.is_none() {
        let now = chrono::Utc::now();
        state.kiro_to_openai.response_id = Some(format!("chatcmpl-{}", now.timestamp_millis()));
        state.kiro_to_openai.created = now.timestamp();
    }
    (
        state
            .kiro_to_openai
            .response_id
            .clone()
            .unwrap_or_else(|| "chatcmpl-kiro".to_string()),
        state.kiro_to_openai.created,
        state.model.clone().unwrap_or_else(|| "kiro".to_string()),
    )
}

fn build_chunk(
    id: &str,
    created: i64,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
        }]
    })
}

fn restore_name(state: &StreamState, raw: &str) -> String {
    state
        .tool_name_map
        .as_ref()
        .and_then(|m| m.get(raw))
        .cloned()
        .unwrap_or_else(|| raw.to_string())
}

/// Translate one Kiro / CodeWhisperer event into zero or more OpenAI SSE chunks.
pub fn kiro_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(data) = chunk else {
        return Vec::new();
    };

    // Already OpenAI chunk (from executor transform): restore sanitized tool names
    if data.get("object").and_then(Value::as_str) == Some("chat.completion.chunk")
        && data.get("choices").is_some()
    {
        let mut out = data;
        if let Some(map) = state.tool_name_map.as_ref().filter(|m| !m.is_empty()) {
            if let Some(choices) = out.get_mut("choices").and_then(Value::as_array_mut) {
                for choice in choices {
                    if let Some(tcs) = choice
                        .get_mut("delta")
                        .and_then(|d| d.get_mut("tool_calls"))
                        .and_then(Value::as_array_mut)
                    {
                        for tc in tcs {
                            if let Some(func) =
                                tc.get_mut("function").and_then(Value::as_object_mut)
                            {
                                if let Some(name) = func.get("name").and_then(Value::as_str) {
                                    if let Some(orig) = map.get(name) {
                                        func.insert("name".into(), json!(orig));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        return vec![out];
    }

    let (id, created, model) = ensure_meta(state);
    let event_type = data
        .get("_eventType")
        .or_else(|| data.get("event"))
        .and_then(Value::as_str)
        .unwrap_or("");

    // assistantResponseEvent
    if event_type == "assistantResponseEvent" || data.get("assistantResponseEvent").is_some() {
        let content = data
            .get("assistantResponseEvent")
            .and_then(|e| e.get("content"))
            .or_else(|| data.get("content"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if content.is_empty() {
            return Vec::new();
        }
        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert("content".into(), json!(content));
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // reasoningContentEvent
    if event_type == "reasoningContentEvent" || data.get("reasoningContentEvent").is_some() {
        let rc = data.get("reasoningContentEvent").unwrap_or(&data);
        let text = rc
            .as_str()
            .or_else(|| rc.get("text").and_then(Value::as_str))
            .or_else(|| rc.get("content").and_then(Value::as_str))
            .or_else(|| data.get("content").and_then(Value::as_str))
            .unwrap_or("");
        if text.is_empty() {
            return Vec::new();
        }
        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert("reasoning_content".into(), json!(text));
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // toolUseEvent: correlate streaming partial fragments by `toolUseId` so multi-chunk tool
    // arguments append onto the same OpenAI `tool_calls[].index` instead of minting new calls.
    if event_type == "toolUseEvent" || data.get("toolUseEvent").is_some() {
        state.kiro_to_openai.had_tool_use = true;
        let tu = data.get("toolUseEvent").unwrap_or(&data);
        let raw_tcid = tu
            .get("toolUseId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());

        let existing_idx =
            raw_tcid.and_then(|tid| state.kiro_to_openai.tool_index_by_id.get(tid).copied());
        let args_fragment = match tu.get("input") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        };

        if let Some(idx) = existing_idx {
            // Subsequent partial fragment for an already-started tool call
            let Some(frag) = args_fragment.filter(|s| !s.is_empty()) else {
                // `stop: true` or empty continuation event — nothing to emit
                return Vec::new();
            };
            let delta = json!({
                "tool_calls": [{
                    "index": idx,
                    "function": { "arguments": frag }
                }]
            });
            state.kiro_to_openai.chunk_index += 1;
            return vec![build_chunk(&id, created, &model, delta, None)];
        }

        // First fragment for this tool call
        let idx = state.kiro_to_openai.tool_index;
        state.kiro_to_openai.tool_index += 1;
        let tcid = raw_tcid
            .map(str::to_string)
            .unwrap_or_else(|| format!("call_kiro_{idx}"));
        state
            .kiro_to_openai
            .tool_index_by_id
            .insert(tcid.clone(), idx);

        let raw_name = tu.get("name").and_then(Value::as_str).unwrap_or("");
        let name = restore_name(state, raw_name);
        let initial_args = args_fragment.unwrap_or_default();

        let mut delta = Map::new();
        if state.kiro_to_openai.chunk_index == 0 {
            delta.insert("role".into(), json!("assistant"));
        }
        delta.insert(
            "tool_calls".into(),
            json!([{
                "index": idx,
                "id": tcid,
                "type": "function",
                "function": { "name": name, "arguments": initial_args }
            }]),
        );
        state.kiro_to_openai.chunk_index += 1;
        return vec![build_chunk(
            &id,
            created,
            &model,
            Value::Object(delta),
            None,
        )];
    }

    // usageEvent
    if event_type == "usageEvent" || data.get("usageEvent").is_some() {
        let u = data.get("usageEvent").unwrap_or(&data);
        if let Some(usage) = crate::translator::concerns::usage::to_openai_usage(u, "kiro") {
            state.usage = Some(usage);
        } else {
            let prompt = u
                .get("inputTokens")
                .or_else(|| u.get("prompt_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let comp = u
                .get("outputTokens")
                .or_else(|| u.get("completion_tokens"))
                .and_then(Value::as_i64)
                .unwrap_or(0);
            state.usage = Some(json!({
                "prompt_tokens": prompt,
                "completion_tokens": comp,
                "total_tokens": prompt + comp,
            }));
        }
        return Vec::new();
    }

    // messageStopEvent / done
    if event_type == "messageStopEvent"
        || event_type == "done"
        || data.get("messageStopEvent").is_some()
    {
        let fr = if state.kiro_to_openai.had_tool_use {
            "tool_calls"
        } else {
            "stop"
        };
        state.finish_reason = Some(fr.to_string());
        let mut final_chunk = build_chunk(&id, created, &model, json!({}), Some(fr));
        if let Some(u) = state.usage.as_ref() {
            if let Some(obj) = final_chunk.as_object_mut() {
                obj.insert("usage".into(), u.clone());
            }
        }
        return vec![final_chunk];
    }

    Vec::new()
}

fn stop_kiro_claude_thinking(state: &mut StreamState, results: &mut Vec<Value>) {
    if !state.thinking_block_started {
        return;
    }
    results.push(json!({
        "type": "content_block_stop",
        "index": state.kiro_to_openai.claude_thinking_block_index,
    }));
    state.thinking_block_started = false;
}

fn stop_kiro_claude_text(state: &mut StreamState, results: &mut Vec<Value>) {
    if !state.text_block_started || state.kiro_to_openai.claude_text_block_closed {
        return;
    }
    state.kiro_to_openai.claude_text_block_closed = true;
    results.push(json!({
        "type": "content_block_stop",
        "index": state.kiro_to_openai.claude_text_block_index,
    }));
    state.text_block_started = false;
}

fn convert_kiro_claude_finish_reason(reason: &str) -> &'static str {
    match reason {
        "stop" => "end_turn",
        "length" => "max_tokens",
        "tool_calls" => "tool_use",
        _ => "end_turn",
    }
}

fn translate_openai_chunk_to_claude(data: &Value, state: &mut StreamState) -> Vec<Value> {
    let Some(choice) = data
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    else {
        return Vec::new();
    };
    let mut results = Vec::new();
    let delta = choice.get("delta");

    // Preserve usage including cache_read/cache_creation tokens (`kiro-to-claude.js:78-95`)
    if let Some(usage) = data.get("usage").filter(|u| u.is_object()) {
        let prompt_tokens = usage
            .get("prompt_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let output_tokens = usage
            .get("completion_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let mut u = Map::new();
        u.insert("input_tokens".into(), json!(prompt_tokens));
        u.insert("output_tokens".into(), json!(output_tokens));
        let cache_read = usage
            .get("cache_read_input_tokens")
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
            })
            .and_then(Value::as_i64);
        let cache_create = usage
            .get("cache_creation_input_tokens")
            .or_else(|| {
                usage
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cache_creation_tokens"))
            })
            .and_then(Value::as_i64);
        if let Some(cr) = cache_read {
            u.insert("cache_read_input_tokens".into(), json!(cr));
        }
        if let Some(cc) = cache_create {
            u.insert("cache_creation_input_tokens".into(), json!(cc));
        }
        state.usage = Some(Value::Object(u));
    }

    // First chunk -> emit message_start
    if !state.kiro_to_openai.claude_message_start_sent {
        state.kiro_to_openai.claude_message_start_sent = true;
        let msg_id = data
            .get("id")
            .and_then(Value::as_str)
            .map(|s| s.replacen("chatcmpl-", "", 1))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("msg_{}", chrono::Utc::now().timestamp_millis()));
        let model = data
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| state.model.clone())
            .unwrap_or_else(|| "kiro".to_string());
        state.message_id = Some(msg_id.clone());
        state.model = Some(model.clone());
        state.kiro_to_openai.claude_next_block_index = 0;
        results.push(json!({
            "type": "message_start",
            "message": {
                "id": msg_id,
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [],
                "stop_reason": Value::Null,
                "stop_sequence": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 },
            }
        }));
    }

    // Reasoning / thinking delta
    if let Some(reasoning) = delta
        .and_then(|d| d.get("reasoning_content").or_else(|| d.get("reasoning")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stop_kiro_claude_text(state, &mut results);
        if !state.thinking_block_started {
            let idx = state.kiro_to_openai.claude_next_block_index;
            state.kiro_to_openai.claude_next_block_index += 1;
            state.kiro_to_openai.claude_thinking_block_index = idx;
            state.thinking_block_started = true;
            results.push(json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": { "type": "thinking", "thinking": "" }
            }));
        }
        results.push(json!({
            "type": "content_block_delta",
            "index": state.kiro_to_openai.claude_thinking_block_index,
            "delta": { "type": "thinking_delta", "thinking": reasoning }
        }));
    }

    // Text delta
    if let Some(text) = delta
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stop_kiro_claude_thinking(state, &mut results);
        if !state.text_block_started {
            let idx = state.kiro_to_openai.claude_next_block_index;
            state.kiro_to_openai.claude_next_block_index += 1;
            state.kiro_to_openai.claude_text_block_index = idx;
            state.text_block_started = true;
            state.kiro_to_openai.claude_text_block_closed = false;
            results.push(json!({
                "type": "content_block_start",
                "index": idx,
                "content_block": { "type": "text", "text": "" }
            }));
        }
        results.push(json!({
            "type": "content_block_delta",
            "index": state.kiro_to_openai.claude_text_block_index,
            "delta": { "type": "text_delta", "text": text }
        }));
    }

    // Tool calls (stream `content_block_start` on first id, buffer `partial_json` per index)
    if let Some(tcs) = delta
        .and_then(|d| d.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for tc in tcs {
            let idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            if let Some(tcid) = tc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                stop_kiro_claude_thinking(state, &mut results);
                stop_kiro_claude_text(state, &mut results);
                let block_idx = state.kiro_to_openai.claude_next_block_index;
                state.kiro_to_openai.claude_next_block_index += 1;
                let raw_name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let name = restore_name(state, raw_name);
                state
                    .kiro_to_openai
                    .claude_tools
                    .insert(idx, (tcid.to_string(), name.clone(), block_idx));
                results.push(json!({
                    "type": "content_block_start",
                    "index": block_idx,
                    "content_block": {
                        "type": "tool_use",
                        "id": tcid,
                        "name": name,
                        "input": {}
                    }
                }));
            }
            if let Some(args) = tc
                .get("function")
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                if state.kiro_to_openai.claude_tools.contains_key(&idx) {
                    state
                        .kiro_to_openai
                        .claude_tool_arg_buffers
                        .entry(idx)
                        .or_default()
                        .push_str(args);
                }
            }
        }
    }

    // Finish: close open thinking/text blocks, emit buffered `input_json_delta` + `content_block_stop`,
    // then `message_delta` + `message_stop`.
    if let Some(fr) = choice
        .get("finish_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        stop_kiro_claude_thinking(state, &mut results);
        stop_kiro_claude_text(state, &mut results);

        let tools: Vec<(usize, i64)> = state
            .kiro_to_openai
            .claude_tools
            .iter()
            .map(|(&idx, (_, _, block_idx))| (idx, *block_idx))
            .collect();
        for (idx, block_idx) in tools {
            if let Some(buffered) = state
                .kiro_to_openai
                .claude_tool_arg_buffers
                .get(&idx)
                .filter(|s| !s.is_empty())
            {
                results.push(json!({
                    "type": "content_block_delta",
                    "index": block_idx,
                    "delta": { "type": "input_json_delta", "partial_json": buffered }
                }));
            }
            results.push(json!({
                "type": "content_block_stop",
                "index": block_idx
            }));
        }

        state.finish_reason = Some(fr.to_string());
        let final_usage = state
            .usage
            .clone()
            .unwrap_or_else(|| json!({ "input_tokens": 0, "output_tokens": 0 }));
        results.push(json!({
            "type": "message_delta",
            "delta": { "stop_reason": convert_kiro_claude_finish_reason(fr) },
            "usage": final_usage,
        }));
        results.push(json!({ "type": "message_stop" }));
    }

    results
}

/// Direct `kiro -> claude` route (`open-sse/translator/response/kiro-to-claude.js`).
pub fn kiro_to_claude_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let openai_chunks = kiro_to_openai_response(chunk, state);
    let mut out = Vec::new();
    for c in openai_chunks {
        out.extend(translate_openai_chunk_to_claude(&c, state));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;

    #[test]
    fn correlates_streaming_tool_use_fragments_by_tool_use_id() {
        let mut state = StreamState::new(Format::OpenAi);
        let c1 = kiro_to_openai_response(
            Some(json!({
                "_eventType": "toolUseEvent",
                "toolUseId": "toolu_abc",
                "name": "read_file",
                "input": "{\"path\":"
            })),
            &mut state,
        );
        let c2 = kiro_to_openai_response(
            Some(json!({
                "_eventType": "toolUseEvent",
                "toolUseId": "toolu_abc",
                "input": "\"foo.rs\"}"
            })),
            &mut state,
        );
        let c3 = kiro_to_openai_response(
            Some(json!({
                "_eventType": "toolUseEvent",
                "toolUseId": "toolu_abc",
                "stop": true
            })),
            &mut state,
        );
        let c4 = kiro_to_openai_response(
            Some(json!({
                "_eventType": "toolUseEvent",
                "toolUseId": "toolu_def",
                "name": "write_file",
                "input": "{\"path\":\"bar.rs\"}"
            })),
            &mut state,
        );

        assert_eq!(c1.len(), 1);
        assert_eq!(c1[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert_eq!(
            c1[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "toolu_abc"
        );

        // Second chunk for SAME toolUseId must reuse index 0 and omit id/name
        assert_eq!(c2.len(), 1);
        assert_eq!(c2[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 0);
        assert!(c2[0]["choices"][0]["delta"]["tool_calls"][0]
            .get("id")
            .is_none());
        assert_eq!(
            c2[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["arguments"],
            "\"foo.rs\"}"
        );

        // Stop marker chunk emits nothing
        assert!(c3.is_empty());

        // Different toolUseId gets index 1
        assert_eq!(c4.len(), 1);
        assert_eq!(c4[0]["choices"][0]["delta"]["tool_calls"][0]["index"], 1);
        assert_eq!(
            c4[0]["choices"][0]["delta"]["tool_calls"][0]["id"],
            "toolu_def"
        );
    }

    #[test]
    fn kiro_to_claude_emits_thinking_and_buffered_tool_partial_json() {
        let mut state = StreamState::new(Format::Claude);
        let ev1 = kiro_to_claude_response(
            Some(json!({"_eventType": "reasoningContentEvent", "text": "let me think"})),
            &mut state,
        );
        assert!(ev1.iter().any(|e| e["type"] == "message_start"));
        assert!(ev1
            .iter()
            .any(|e| e["type"] == "content_block_delta" && e["delta"]["type"] == "thinking_delta"));

        let ev2 = kiro_to_claude_response(
            Some(
                json!({"_eventType": "toolUseEvent", "toolUseId": "t1", "name": "read", "input": "{\"p\":"}),
            ),
            &mut state,
        );
        assert!(ev2.iter().any(
            |e| e["type"] == "content_block_start" && e["content_block"]["type"] == "tool_use"
        ));

        let _ = kiro_to_claude_response(
            Some(json!({"_eventType": "toolUseEvent", "toolUseId": "t1", "input": "\"x\"}"})),
            &mut state,
        );
        let fin =
            kiro_to_claude_response(Some(json!({"_eventType": "messageStopEvent"})), &mut state);
        assert!(fin.iter().any(|e| {
            e["type"] == "content_block_delta"
                && e["delta"]["type"] == "input_json_delta"
                && e["delta"]["partial_json"] == "{\"p\":\"x\"}"
        }));
        assert!(fin
            .iter()
            .any(|e| e["type"] == "message_delta" && e["delta"]["stop_reason"] == "tool_use"));
    }
}

//! Streaming response translator (reference: `open-sse/translator/response/gemini-to-openai.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::concerns::finish_reason::to_openai_finish;
use crate::translator::concerns::usage::to_openai_usage;
use crate::translator::concerns::{build_chunk, encode_data_uri, js_string, js_stringify, truthy};
use crate::translator::formats::gemini::store_gemini_thought_signature;
use crate::translator::schema::{openai_block, openai_finish, role, DEFAULT_IMAGE_MIME};
use crate::translator::StreamState;
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

/// Private per-stream state of this translator.
#[derive(Debug, Clone, Default)]
pub struct State {
    pub function_index: i64,
    pub gemini_tool_call_count: i64,
    pub pending_thought_signature: Option<String>,
}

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

fn chunk_meta(state: &StreamState) -> (Value, Value, Value) {
    let id = Value::String(format!(
        "chatcmpl-{}",
        state.message_id.as_deref().unwrap_or("")
    ));
    let created = json!(now_secs());
    let model = state
        .model
        .as_deref()
        .map(|m| Value::String(m.to_string()))
        .unwrap_or(Value::Null);
    (id, created, model)
}

fn emit_function_call(
    function_call: &Value,
    state: &mut StreamState,
    signature: Option<&str>,
) -> Value {
    let raw_name = function_call
        .get("name")
        .filter(|v| truthy(Some(v)))
        .map(js_string)
        .unwrap_or_default();
    let fc_name = state
        .tool_name_map
        .as_ref()
        .and_then(|m| m.get(&raw_name))
        .filter(|s| !s.is_empty())
        .cloned()
        .unwrap_or(raw_name);
    let fc_args = function_call
        .get("args")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let tool_call_index = state.gemini_to_openai.function_index;
    state.gemini_to_openai.function_index += 1;

    let call_id = function_call
        .get("id")
        .filter(|v| truthy(Some(v)))
        .map(js_string)
        .unwrap_or_else(|| format!("{fc_name}-{}-{tool_call_index}", now_millis()));

    if let Some(sig) = signature.filter(|s| !s.is_empty()) {
        store_gemini_thought_signature(
            &call_id,
            sig,
            state.session_id.as_deref(),
            state.model.as_deref(),
        );
    }

    let tool_call = json!({
        "id": call_id,
        "index": tool_call_index,
        "type": openai_block::FUNCTION,
        "function": {
            "name": fc_name,
            "arguments": js_stringify(&fc_args)
        }
    });

    state.gemini_to_openai.gemini_tool_call_count += 1;
    let (id, created, model) = chunk_meta(state);
    build_chunk(
        &id,
        &created,
        &model,
        json!({ "tool_calls": [tool_call] }),
        None,
    )
}

/// Convert Gemini / Gemini-CLI / Antigravity / Vertex response chunk to OpenAI SSE chunks.
pub fn gemini_to_openai_response(chunk: Option<Value>, state: &mut StreamState) -> Vec<Value> {
    let Some(chunk) = chunk else {
        return Vec::new();
    };

    let response = chunk
        .get("response")
        .filter(|v| truthy(Some(v)))
        .unwrap_or(&chunk);
    let Some(candidate) = response
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .filter(|c| truthy(Some(c)))
    else {
        return Vec::new();
    };

    let mut results: Vec<Value> = Vec::new();
    let content = candidate.get("content");

    if state.message_id.as_deref().unwrap_or("").is_empty() {
        let msg_id = response
            .get("responseId")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .unwrap_or_else(|| format!("msg_{}", now_millis()));
        state.message_id = Some(msg_id);
        let resolved_model = response
            .get("modelVersion")
            .filter(|v| truthy(Some(v)))
            .map(js_string)
            .or_else(|| state.model.clone().filter(|m| !m.is_empty()))
            .unwrap_or_else(|| "gemini".to_string());
        state.model = Some(resolved_model);
        state.gemini_to_openai.function_index = 0;
        state.gemini_to_openai.gemini_tool_call_count = 0;

        let (id, created, model) = chunk_meta(state);
        results.push(build_chunk(
            &id,
            &created,
            &model,
            json!({ "role": role::ASSISTANT }),
            None,
        ));
    }

    if let Some(Value::Array(parts)) = content.and_then(|c| c.get("parts")) {
        for part in parts {
            let thought_sig = part
                .get("thoughtSignature")
                .filter(|v| truthy(Some(v)))
                .or_else(|| part.get("thought_signature").filter(|v| truthy(Some(v))));

            if let Some(Value::String(sig)) = thought_sig {
                state.gemini_to_openai.pending_thought_signature = Some(sig.clone());
            }
            let is_thought = part.get("thought") == Some(&Value::Bool(true));

            if let Some(sig_val) = thought_sig {
                let has_text_content = part.get("text").is_some_and(|t| t.as_str() != Some(""));
                let has_function_call = truthy(part.get("functionCall"));

                if !has_text_content && !has_function_call {
                    continue;
                }

                if has_text_content {
                    if let Some(text) = part.get("text") {
                        let (id, created, model) = chunk_meta(state);
                        let delta = if is_thought {
                            json!({ "reasoning_content": text })
                        } else {
                            json!({ "content": text })
                        };
                        results.push(build_chunk(&id, &created, &model, delta, None));
                    }
                }

                if has_function_call {
                    if let Some(fc) = part.get("functionCall") {
                        results.push(emit_function_call(fc, state, sig_val.as_str()));
                        state.gemini_to_openai.pending_thought_signature = None;
                    }
                }
                continue;
            }

            if let Some(text) = part.get("text") {
                if text.as_str() != Some("") {
                    let (id, created, model) = chunk_meta(state);
                    let delta = if is_thought {
                        json!({ "reasoning_content": text })
                    } else {
                        json!({ "content": text })
                    };
                    results.push(build_chunk(&id, &created, &model, delta, None));
                }
            }

            if let Some(fc) = part.get("functionCall").filter(|v| truthy(Some(v))) {
                let sig = state.gemini_to_openai.pending_thought_signature.take();
                results.push(emit_function_call(fc, state, sig.as_deref()));
            }

            let inline_data = part
                .get("inlineData")
                .filter(|v| truthy(Some(v)))
                .or_else(|| part.get("inline_data").filter(|v| truthy(Some(v))));
            if let Some(data) = inline_data
                .and_then(|i| i.get("data"))
                .filter(|v| truthy(Some(v)))
            {
                let mime = inline_data
                    .and_then(|i| {
                        i.get("mimeType")
                            .filter(|v| truthy(Some(v)))
                            .or_else(|| i.get("mime_type").filter(|v| truthy(Some(v))))
                    })
                    .map(js_string)
                    .unwrap_or_else(|| DEFAULT_IMAGE_MIME.to_string());
                let (id, created, model) = chunk_meta(state);
                results.push(build_chunk(
                    &id,
                    &created,
                    &model,
                    json!({
                        "images": [{
                            "type": openai_block::IMAGE_URL,
                            "image_url": { "url": encode_data_uri(&mime, &js_string(data)) }
                        }]
                    }),
                    None,
                ));
            }
        }
    }

    let usage_meta = response
        .get("usageMetadata")
        .filter(|v| truthy(Some(v)))
        .or_else(|| chunk.get("usageMetadata").filter(|v| truthy(Some(v))));
    if let Some(gemini_usage) = usage_meta.and_then(|m| to_openai_usage(m, "gemini")) {
        state.usage = Some(gemini_usage);
    }

    if let Some(fr_val) = candidate.get("finishReason").filter(|v| truthy(Some(v))) {
        let mut finish_reason = to_openai_finish(Some(&js_string(fr_val)), "gemini");
        if finish_reason == openai_finish::STOP && state.gemini_to_openai.gemini_tool_call_count > 0
        {
            finish_reason = openai_finish::TOOL_CALLS.to_string();
        }

        let (id, created, model) = chunk_meta(state);
        let mut final_chunk = build_chunk(&id, &created, &model, json!({}), Some(&finish_reason));
        if let Some(ref usage) = state.usage {
            if let Some(obj) = final_chunk.as_object_mut() {
                obj.insert("usage".into(), usage.clone());
            }
        }
        results.push(final_chunk);
        state.finish_reason = Some(finish_reason);
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formats::Format;
    use crate::translator::formats::gemini::get_gemini_thought_signature_sync;

    #[test]
    fn emits_thoughts_tool_calls_and_stores_family_signature() {
        let mut state = StreamState::new(Format::OpenAi);
        state.model = Some("claude-opus-4-6-thinking".to_string());
        let call_id = "unit_test_resp_sig_call_1";
        let out = gemini_to_openai_response(
            Some(json!({
                "response": {
                    "responseId": "r42",
                    "candidates": [{
                        "content": {
                            "role": "model",
                            "parts": [
                                { "thought": true, "text": "Let me check" },
                                { "thoughtSignature": "SIG_CLAUDE_TEST" },
                                { "functionCall": { "id": call_id, "name": "ls", "args": { "dir": "." } } }
                            ]
                        },
                        "finishReason": "STOP"
                    }]
                }
            })),
            &mut state,
        );
        assert_eq!(out.len(), 4);
        assert_eq!(
            out[0]["choices"][0]["delta"],
            json!({ "role": "assistant" })
        );
        assert_eq!(
            out[1]["choices"][0]["delta"],
            json!({ "reasoning_content": "Let me check" })
        );
        assert_eq!(
            out[2]["choices"][0]["delta"]["tool_calls"][0]["id"],
            json!(call_id)
        );
        assert_eq!(out[3]["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(
            get_gemini_thought_signature_sync(call_id, None, Some("claude-opus-4-6-thinking")),
            Some("SIG_CLAUDE_TEST".to_string())
        );
        assert_eq!(
            get_gemini_thought_signature_sync(call_id, None, Some("gemini-3.8-flash")),
            None
        );
    }
}

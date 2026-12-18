//! Translation orchestration (reference: `translateRequest` / `translateResponse`
//! in `open-sse/translator/index.js`).

use crate::formats::Format;
use crate::registry;
use crate::translator::concerns::{thinking, tool_call};
use crate::translator::formats::{claude as claude_fmt, openai as openai_fmt};
use crate::translator::schema::{gemini_role, role};
use crate::translator::{
    request_translator, response_translator, StreamState, TranslateError, TranslateRequestArgs,
    TranslatedRequest,
};
use serde_json::Value;

/// Strip explicit content types (opt-in via `strip[]` in the model registry).
fn strip_content_types(body: &mut Value, strip_list: &[String]) {
    if strip_list.is_empty() {
        return;
    }
    let strip_image = strip_list.iter().any(|s| s == "image");
    let strip_audio = strip_list.iter().any(|s| s == "audio");
    let Some(Value::Array(messages)) = body.get_mut("messages") else {
        return;
    };
    for msg in messages.iter_mut() {
        let Some(Value::Array(content)) = msg.get_mut("content") else {
            continue;
        };
        content.retain(|part| {
            let t = part.get("type").and_then(Value::as_str).unwrap_or("");
            let is_image = t == "image_url" || t == "image";
            let is_audio = t == "audio_url" || t == "input_audio";
            !((is_image && strip_image) || (is_audio && strip_audio))
        });
        if content.is_empty() {
            if let Some(obj) = msg.as_object_mut() {
                obj.insert("content".into(), Value::String(String::new()));
            }
        }
    }
}

/// `isLastMessageFromUser(body)` (services/provider.js).
fn is_last_message_from_user(body: &Value) -> bool {
    let list = body
        .get("messages")
        .filter(|v| crate::translator::concerns::truthy(Some(v)))
        .or_else(|| body.get("contents"));
    match list.and_then(Value::as_array) {
        None => true,
        Some(items) if items.is_empty() => true,
        Some(items) => {
            items
                .last()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some(role::USER)
        }
    }
}

/// `normalizeThinkingConfig(body)`: drop `thinking` unless the turn ends on user/tool.
fn normalize_thinking_config(body: &mut Value) {
    let last_role = body
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|m| m.last())
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .map(str::to_string);
    if !is_last_message_from_user(body) && last_role.as_deref() != Some(role::TOOL) {
        if let Some(obj) = body.as_object_mut() {
            obj.remove("thinking");
        }
    }
}

/// `detectClientLastRole(body)`.
fn detect_client_last_role(body: &Value) -> Option<String> {
    if let Some(Value::Array(messages)) = body.get("messages") {
        return messages
            .last()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            .map(str::to_string);
    }
    let items = match (body.get("contents"), body.get("input")) {
        (Some(Value::Array(c)), _) => c,
        (_, Some(Value::Array(i))) => i,
        _ => return None,
    };
    let r = items
        .last()
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str);
    if r == Some(role::ASSISTANT) || r == Some(gemini_role::MODEL) {
        Some(role::ASSISTANT.to_string())
    } else {
        None
    }
}

/// `translateRequest(...)`.
pub fn translate_request(
    body: Value,
    args: TranslateRequestArgs<'_>,
) -> Result<TranslatedRequest, TranslateError> {
    let TranslateRequestArgs {
        source,
        target,
        model,
        stream,
        strip_list,
        mut ctx,
    } = args;
    let mut result = body;
    let client_last_role = detect_client_last_role(&result);

    strip_content_types(&mut result, strip_list);
    normalize_thinking_config(&mut result);
    tool_call::ensure_tool_call_ids(&mut result);
    if target != Format::Kiro {
        tool_call::fix_missing_tool_responses(&mut result);
    }

    let thinking_intent = thinking::capture_thinking(&result);
    let client_session_id = crate::translator::formats::session::capture_session_id(
        &result,
        ctx.credentials.as_deref(),
        ctx.connection_id,
        target,
    );
    if let Some(creds) = ctx.credentials.as_deref_mut() {
        creds.client_session_id = client_session_id.clone();
    }

    let provider = ctx.provider.map(str::to_string);
    ctx.preserve_cache_control = target == Format::OpenAi
        && provider
            .as_deref()
            .and_then(registry::transport)
            .and_then(|t| t.quirks.get("preserveCacheControl"))
            .is_some_and(|v| crate::translator::concerns::truthy(Some(v)));

    if source != target {
        if let Some(direct) = request_translator(source, target) {
            result = direct(model, result, stream, &mut ctx)?;
        } else {
            if source != Format::OpenAi {
                if let Some(to_openai) = request_translator(source, Format::OpenAi) {
                    result = to_openai(model, result, stream, &mut ctx)?;
                }
            }
            if target != Format::OpenAi {
                if let Some(from_openai) = request_translator(Format::OpenAi, target) {
                    // The second hop does not receive translationOptions in JS.
                    let saved = ctx.preserve_cache_control;
                    ctx.preserve_cache_control = false;
                    result = from_openai(model, result, stream, &mut ctx)?;
                    ctx.preserve_cache_control = saved;
                }
            }
        }
    }

    let kiro_mapped =
        target == Format::Kiro && (source == Format::OpenAi || source == Format::Claude);
    if !kiro_mapped {
        thinking::apply_thinking(
            target,
            model,
            &mut result,
            provider.as_deref(),
            thinking_intent.as_ref(),
        );
    }

    if target == Format::OpenAi {
        result = openai_fmt::filter_to_openai_format(result, ctx.preserve_cache_control);
    }

    if target == Format::Claude {
        let api_key = ctx.token().map(str::to_string);
        let raw_headers = ctx
            .credentials
            .as_deref()
            .map(|c| c.raw_headers.clone())
            .unwrap_or_default();
        result = claude_fmt::prepare_claude_request(
            result,
            provider.as_deref(),
            api_key.as_deref(),
            ctx.connection_id,
            &raw_headers,
            client_session_id.as_deref(),
        );
        if let Some(Value::Array(messages)) = result.get_mut("messages") {
            let taken = std::mem::take(messages);
            *messages = claude_fmt::ensure_trailing_user_turn(taken, client_last_role.as_deref());
        }
    }

    let cloak = provider
        .as_deref()
        .and_then(registry::transport)
        .and_then(|t| t.quirks.get("cloakToolsOnOAuth"))
        .is_some_and(|v| crate::translator::concerns::truthy(Some(v)));
    if cloak && ctx.token().is_some_and(|t| t.contains("sk-ant-oat")) {
        let (cloaked, map) = claude_fmt::cloak_claude_tools(result);
        result = cloaked;
        if let Some(map) = map.filter(|m| !m.is_empty()) {
            ctx.tool_name_map = Some(map);
        }
    }

    Ok(TranslatedRequest {
        body: result,
        tool_name_map: ctx.tool_name_map,
        custom_tool_names: ctx.custom_tool_names,
    })
}

/// `translateResponse(targetFormat, sourceFormat, chunk, state)`.
pub fn translate_response(
    target: Format,
    source: Format,
    chunk: Option<Value>,
    state: &mut StreamState,
) -> Vec<Value> {
    if source == target {
        let Some(mut chunk) = chunk else {
            return vec![Value::Null];
        };
        if chunk.is_object() {
            tool_call::ensure_stream_tool_call_ids(&mut chunk, &mut state.stream_tool_call_ids);
        }
        let mut decloaked = claude_fmt::decloak_stream_chunk(chunk, state.tool_name_map.as_ref());
        if let Some(map) = state.tool_name_map.as_ref() {
            crate::translator::concerns::web_tools::restore_tool_names_map(&mut decloaked, map);
        }
        return vec![decloaked];
    }

    if let Some(direct) = response_translator(target, source) {
        let mut direct_results = direct(chunk, state);
        if let Some(map) = state.tool_name_map.as_ref() {
            for item in &mut direct_results {
                crate::translator::concerns::web_tools::restore_tool_names_map(item, map);
            }
        }
        return direct_results;
    }

    let mut results: Vec<Option<Value>> = vec![chunk];
    if target != Format::OpenAi {
        if let Some(to_openai) = response_translator(target, Format::OpenAi) {
            let input = results.pop().flatten();
            results = to_openai(input, state).into_iter().map(Some).collect();
        }
    }

    let mut final_results: Vec<Value> = if source != Format::OpenAi {
        if let Some(from_openai) = response_translator(Format::OpenAi, source) {
            let mut out = Vec::new();
            for r in results {
                out.extend(from_openai(r, state));
            }
            out
        } else {
            results
                .into_iter()
                .map(|v| v.unwrap_or(Value::Null))
                .collect()
        }
    } else {
        results
            .into_iter()
            .map(|v| v.unwrap_or(Value::Null))
            .collect()
    };

    if let Some(map) = state.tool_name_map.as_ref() {
        for item in &mut final_results {
            crate::translator::concerns::web_tools::restore_tool_names_map(item, map);
        }
    }
    final_results
}

#[cfg(test)]
mod tests {
    use super::*;
    use indexmap::IndexMap;
    use serde_json::json;

    #[test]
    fn translate_response_restores_tool_names_across_passthrough_and_translated_modes() {
        let mut map = IndexMap::new();
        map.insert("read_client".to_string(), "Read".to_string());
        map.insert("run_command".to_string(), "terminal_exec".to_string());

        // Same-format passthrough (OpenAi -> OpenAi)
        let mut state = StreamState::new(Format::OpenAi);
        state.tool_name_map = Some(map.clone());
        let chunk = json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_1",
                        "type": "function",
                        "function": { "name": "read_client", "arguments": "{}" }
                    }]
                }
            }]
        });
        let out = translate_response(Format::OpenAi, Format::OpenAi, Some(chunk), &mut state);
        assert_eq!(
            out[0]["choices"][0]["delta"]["tool_calls"][0]["function"]["name"],
            json!("Read")
        );

        // Cross-format (OpenAi -> Claude)
        let mut state2 = StreamState::new(Format::OpenAi);
        state2.tool_name_map = Some(map);
        let chunk2 = json!({
            "id": "chatcmpl-2",
            "model": "test",
            "choices": [{
                "index": 0,
                "delta": {
                    "tool_calls": [{
                        "index": 0,
                        "id": "call_2",
                        "type": "function",
                        "function": { "name": "run_command", "arguments": "{\"cmd\":\"ls\"}" }
                    }]
                }
            }]
        });
        let out2 = translate_response(Format::OpenAi, Format::Claude, Some(chunk2), &mut state2);
        let serialized = serde_json::to_string(&out2).unwrap();
        assert!(
            serialized.contains("terminal_exec") && !serialized.contains("run_command"),
            "expected restored tool name in translated Claude events: {serialized}"
        );
    }
}

//! Non-streaming response translation
//! (reference: `translateNonStreamingResponse` in `open-sse/handlers/chatCore/nonStreamingHandler.js`).

use crate::formats::Format;
use crate::translator::concerns::{claude_message, js_stringify, truthy};
use crate::translator::response::ollama_to_openai;
use crate::translator::schema::{responses_item, role};
use serde_json::{json, Map, Value};
use std::sync::LazyLock;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn extract_custom_tool_input(arguments: Option<&Value>) -> String {
    let text = match arguments {
        Some(Value::String(s)) => s.clone(),
        Some(v) if truthy(Some(v)) => js_stringify(v),
        _ => "{}".to_string(),
    };
    if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(&text) {
        if let Some(Value::String(input)) = parsed.get("input") {
            return input.clone();
        }
    }
    text
}

/// `openAICompletionToResponses(responseBody, customToolNames)`.
fn openai_completion_to_responses(body: Value, custom_tool_names: Option<&[String]>) -> Value {
    let Some(choice) = body
        .get("choices")
        .and_then(|c| c.get(0))
        .cloned()
        .filter(truthy_ref)
    else {
        return body;
    };
    let message = choice.get("message").cloned().unwrap_or_else(|| json!({}));
    let mut output = Vec::new();

    let reasoning = message
        .get("reasoning_content")
        .filter(|v| truthy(Some(v)))
        .or_else(|| message.get("reasoning"));
    if let Some(Value::String(r)) = reasoning {
        if !r.is_empty() {
            output.push(json!({
                "type": responses_item::REASONING,
                "summary": [{ "type": responses_item::SUMMARY_TEXT, "text": r }],
            }));
        }
    }

    if let Some(Value::String(text)) = message.get("content") {
        if !text.is_empty() {
            output.push(json!({
                "type": responses_item::MESSAGE,
                "role": role::ASSISTANT,
                "content": [{ "type": responses_item::OUTPUT_TEXT, "text": text, "annotations": [] }],
            }));
        }
    }

    if let Some(Value::Array(calls)) = message.get("tool_calls") {
        for tc in calls {
            let func = tc.get("function").cloned().unwrap_or_else(|| json!({}));
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            let id = tc.get("id").and_then(Value::as_str).unwrap_or("");
            let custom = custom_tool_names.is_some_and(|names| names.iter().any(|n| n == name));
            let mut item = Map::new();
            item.insert(
                "type".into(),
                json!(if custom {
                    responses_item::CUSTOM_TOOL_CALL
                } else {
                    responses_item::FUNCTION_CALL
                }),
            );
            item.insert(
                "id".into(),
                json!(format!("{}_{}", if custom { "ctc" } else { "fc" }, id)),
            );
            item.insert("call_id".into(), json!(id));
            item.insert("name".into(), json!(name));
            if custom {
                item.insert(
                    "input".into(),
                    json!(extract_custom_tool_input(func.get("arguments"))),
                );
            } else {
                let args = match func.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) if truthy(Some(v)) => js_stringify(v),
                    _ => "{}".into(),
                };
                item.insert("arguments".into(), json!(args));
            }
            output.push(Value::Object(item));
        }
    }

    let usage = body.get("usage").cloned().unwrap_or_else(|| json!({}));
    let finish = choice.get("finish_reason").and_then(Value::as_str);
    let status = match finish {
        Some("tool_calls") | Some("stop") => "completed".to_string(),
        Some(f) if !f.is_empty() => f.to_string(),
        _ => "completed".to_string(),
    };
    let num = |k: &str| usage.get(k).and_then(Value::as_f64).filter(|f| *f != 0.0);
    let input_tokens = num("prompt_tokens")
        .or_else(|| num("input_tokens"))
        .unwrap_or(0.0);
    let output_tokens = num("completion_tokens")
        .or_else(|| num("output_tokens"))
        .unwrap_or(0.0);
    let total = num("total_tokens").unwrap_or_else(|| {
        num("prompt_tokens").unwrap_or(0.0) + num("completion_tokens").unwrap_or(0.0)
    });

    let raw_id = match body.get("id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => crate::translator::concerns::js_string(v),
    };
    let mut id = format!("resp_{raw_id}");
    if let Some(rest) = id.strip_prefix("resp_chatcmpl-") {
        id = format!("resp_{rest}");
    }
    let created = body
        .get("created")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!(now_ms() / 1000));
    let model = body
        .get("model")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!("unknown"));

    json!({
        "id": id,
        "object": "response",
        "created_at": created,
        "model": model,
        "status": status,
        "background": false,
        "error": null,
        "output": output,
        "usage": {
            "input_tokens": as_num(input_tokens),
            "output_tokens": as_num(output_tokens),
            "total_tokens": as_num(total),
        },
    })
}

fn truthy_ref(v: &Value) -> bool {
    truthy(Some(v))
}

/// Render an f64 token count as a JSON integer when integral.
fn as_num(f: f64) -> Value {
    if f.fract() == 0.0 && f.abs() < 9.0e15 {
        json!(f as i64)
    } else {
        json!(f)
    }
}

static JSON_FENCE_START: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)^\s*```\s*json\s*\n?").ok());
static JSON_FENCE_END: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(?i)\n?\s*```\s*$").ok());

fn strip_json_fences(raw: &str) -> String {
    let mut s = raw.to_string();
    if let Some(re) = JSON_FENCE_START.as_ref() {
        s = re.replace(&s, "").into_owned();
    }
    if let Some(re) = JSON_FENCE_END.as_ref() {
        s = re.replace(&s, "").into_owned();
    }
    s
}

fn gemini_to_openai_body(body: Value) -> Value {
    let response = if truthy(body.get("response")) {
        body["response"].clone()
    } else {
        body.clone()
    };
    let Some(candidate) = response
        .get("candidates")
        .and_then(|c| c.get(0))
        .filter(|c| truthy(Some(c)))
        .cloned()
    else {
        return body;
    };
    let usage = response
        .get("usageMetadata")
        .filter(|v| truthy(Some(v)))
        .or_else(|| body.get("usageMetadata"))
        .cloned();
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    let ts = now_ms();
    if let Some(Value::Array(parts)) = candidate.get("content").and_then(|c| c.get("parts")) {
        for part in parts {
            let is_thought = part.get("thought") == Some(&Value::Bool(true));
            if is_thought && truthy(part.get("text")) {
                reasoning.push_str(part["text"].as_str().unwrap_or_default());
            } else if let Some(t) = part.get("text") {
                match t {
                    Value::String(s) => text.push_str(s),
                    Value::Null => text.push_str("null"),
                    other => text.push_str(&crate::translator::concerns::js_string(other)),
                }
            }
            if let Some(fc) = part.get("functionCall").filter(|v| truthy(Some(v))) {
                let name = fc
                    .get("name")
                    .map(crate::translator::concerns::js_string)
                    .unwrap_or_default();
                let args = fc
                    .get("args")
                    .filter(|v| truthy(Some(v)))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                tool_calls.push(json!({
                    "id": format!("call_{}_{}_{}", name, ts, tool_calls.len()),
                    "type": "function",
                    "function": { "name": fc.get("name").cloned().unwrap_or(Value::Null), "arguments": js_stringify(&args) },
                }));
            }
            let inline = part
                .get("inlineData")
                .filter(|v| truthy(Some(v)))
                .or_else(|| part.get("inline_data"));
            if let Some(data) = inline
                .and_then(|i| i.get("data"))
                .and_then(Value::as_str)
                .filter(|d| !d.is_empty())
            {
                let inline = inline.cloned().unwrap_or_default();
                let mime = inline
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| inline.get("mime_type").and_then(Value::as_str))
                    .unwrap_or("image/png");
                text.push_str(&format!("\n![image](data:{mime};base64,{data})\n"));
            }
        }
    }
    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if !text.is_empty() {
        message.insert("content".into(), json!(text));
    }
    if !reasoning.is_empty() {
        message.insert("reasoning_content".into(), json!(reasoning));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls.clone()));
    }
    if !message.contains_key("content") && !message.contains_key("tool_calls") {
        message.insert("content".into(), json!(""));
    }
    let mut finish = candidate
        .get("finishReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("stop")
        .to_lowercase();
    if finish == "stop" && !tool_calls.is_empty() {
        finish = "tool_calls".into();
    }
    let id = match response.get("responseId").filter(|v| truthy(Some(v))) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => crate::translator::concerns::js_string(v),
        None => ts.to_string(),
    };
    let created = response
        .get("createTime")
        .and_then(Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .map(|d| d.timestamp())
        .unwrap_or(ts / 1000);
    let model = response
        .get("modelVersion")
        .filter(|v| truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| json!("gemini"));
    let mut result = Map::new();
    result.insert("id".into(), json!(format!("chatcmpl-{id}")));
    result.insert("object".into(), json!("chat.completion"));
    result.insert("created".into(), json!(created));
    result.insert("model".into(), model);
    result.insert(
        "choices".into(),
        json!([{ "index": 0, "message": message, "finish_reason": finish }]),
    );
    if let Some(u) = usage.filter(|u| truthy(Some(u))) {
        let n = |k: &str| {
            u.get(k)
                .and_then(Value::as_f64)
                .filter(|f| *f != 0.0)
                .unwrap_or(0.0)
        };
        let mut usage_obj = Map::new();
        usage_obj.insert(
            "prompt_tokens".into(),
            as_num(n("promptTokenCount") + n("thoughtsTokenCount")),
        );
        usage_obj.insert(
            "completion_tokens".into(),
            as_num(n("candidatesTokenCount")),
        );
        usage_obj.insert("total_tokens".into(), as_num(n("totalTokenCount")));
        if n("thoughtsTokenCount") > 0.0 {
            usage_obj.insert(
                "completion_tokens_details".into(),
                json!({ "reasoning_tokens": as_num(n("thoughtsTokenCount")) }),
            );
        }
        result.insert("usage".into(), Value::Object(usage_obj));
    }
    Value::Object(result)
}

fn claude_to_openai_body(body: Value) -> Value {
    if body.get("choices").is_some_and(|v| truthy(Some(v)))
        || (truthy(body.get("content")) && !body.get("content").is_some_and(Value::is_array))
    {
        return body;
    }
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    if let Some(Value::Array(blocks)) = body.get("content") {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    let raw = match block.get("text") {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Null) | None => String::new(),
                        Some(other) => crate::translator::concerns::js_string(other),
                    };
                    text.push_str(&strip_json_fences(&raw));
                }
                Some("thinking") => {
                    if let Some(Value::String(t)) = block.get("thinking") {
                        thinking.push_str(t);
                    }
                }
                Some("tool_use") => {
                    let input = block
                        .get("input")
                        .filter(|v| truthy(Some(v)))
                        .cloned()
                        .unwrap_or_else(|| json!({}));
                    tool_calls.push(json!({
                        "id": block.get("id").cloned().unwrap_or(Value::Null),
                        "type": "function",
                        "function": { "name": block.get("name").cloned().unwrap_or(Value::Null), "arguments": js_stringify(&input) },
                    }));
                }
                _ => {}
            }
        }
    }
    let mut message = Map::new();
    message.insert("role".into(), json!("assistant"));
    if !text.is_empty() {
        message.insert("content".into(), json!(text));
    }
    if !thinking.is_empty() {
        message.insert("reasoning_content".into(), json!(thinking));
    }
    if !tool_calls.is_empty() {
        message.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    if !message.contains_key("content") && !message.contains_key("tool_calls") {
        message.insert("content".into(), json!(""));
    }
    let mut finish = body
        .get("stop_reason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("stop")
        .to_string();
    if finish == "end_turn" {
        finish = "stop".into();
    }
    if finish == "tool_use" {
        finish = "tool_calls".into();
    }
    let id = match body.get("id").filter(|v| truthy(Some(v))) {
        Some(Value::String(s)) => s.clone(),
        Some(v) => crate::translator::concerns::js_string(v),
        None => now_ms().to_string(),
    };
    let mut result = Map::new();
    result.insert("id".into(), json!(format!("chatcmpl-{id}")));
    result.insert("object".into(), json!("chat.completion"));
    result.insert("created".into(), json!(now_ms() / 1000));
    result.insert(
        "model".into(),
        body.get("model")
            .filter(|v| truthy(Some(v)))
            .cloned()
            .unwrap_or_else(|| json!("claude")),
    );
    result.insert(
        "choices".into(),
        json!([{ "index": 0, "message": message, "finish_reason": finish }]),
    );
    if let Some(u) = body.get("usage").filter(|u| truthy(Some(u))) {
        let n = |k: &str| {
            u.get(k)
                .and_then(Value::as_f64)
                .filter(|f| *f != 0.0)
                .unwrap_or(0.0)
        };
        result.insert(
            "usage".into(),
            json!({
                "prompt_tokens": as_num(n("input_tokens")),
                "completion_tokens": as_num(n("output_tokens")),
                "total_tokens": as_num(n("input_tokens") + n("output_tokens")),
            }),
        );
    }
    Value::Object(result)
}

/// `translateNonStreamingResponse(responseBody, targetFormat, sourceFormat, customToolNames)`.
pub fn translate_non_streaming_response(
    body: Value,
    target: Format,
    source: Format,
    custom_tool_names: Option<&[String]>,
) -> Value {
    if target == source {
        return body;
    }
    if target == Format::OpenAi && source == Format::OpenAiResponses {
        return openai_completion_to_responses(body, custom_tool_names);
    }
    if target == Format::OpenAi && source == Format::Claude {
        return claude_message::openai_completion_to_claude_message(body);
    }
    if target == Format::OpenAi {
        return body;
    }
    if matches!(
        target,
        Format::Gemini | Format::Antigravity | Format::GeminiCli | Format::Vertex
    ) {
        return gemini_to_openai_body(body);
    }
    if target == Format::Claude {
        return claude_to_openai_body(body);
    }
    if target == Format::Ollama {
        return ollama_to_openai::ollama_body_to_openai(body);
    }
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_body() {
        let out = translate_non_streaming_response(
            json!({"id":"msg_1","model":"c","content":[{"type":"text","text":"```json\n{\"a\":1}\n```"},{"type":"tool_use","id":"t1","name":"f","input":{"x":1}}],"stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":2}}),
            Format::Claude,
            Format::OpenAi,
            None,
        );
        assert_eq!(out["id"], json!("chatcmpl-msg_1"));
        assert_eq!(out["choices"][0]["message"]["content"], json!("{\"a\":1}"));
        assert_eq!(out["choices"][0]["finish_reason"], json!("tool_calls"));
        assert_eq!(out["usage"]["total_tokens"], json!(5));
    }

    #[test]
    fn responses_body() {
        let out = translate_non_streaming_response(
            json!({"id":"chatcmpl-abc","created":5,"model":"m","choices":[{"message":{"content":"hi","tool_calls":[{"id":"c1","function":{"name":"f","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":1,"completion_tokens":2}}),
            Format::OpenAi,
            Format::OpenAiResponses,
            None,
        );
        assert_eq!(out["id"], json!("resp_abc"));
        assert_eq!(out["status"], json!("completed"));
        assert_eq!(out["output"][1]["type"], json!("function_call"));
        assert_eq!(out["usage"]["total_tokens"], json!(3));
    }

    #[test]
    fn same_format_passthrough() {
        let b = json!({"x":1});
        assert_eq!(
            translate_non_streaming_response(b.clone(), Format::Claude, Format::Claude, None),
            b
        );
    }
}

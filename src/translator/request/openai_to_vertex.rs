//! Request translator (reference: `open-sse/translator/request/openai-to-vertex.js`).
//!
//! OWNER: translator agent "gemini".

use crate::translator::request::openai_to_gemini::openai_to_gemini_request;
use crate::translator::{RequestCtx, TranslateError};
use serde_json::Value;

/// Vertex rejects call ids. The signed turn is matched after removing them.
fn post_process_for_vertex(mut body: Value) -> Value {
    let Some(Value::Array(turns)) = body.get_mut("contents") else {
        return body;
    };

    for turn in turns.iter_mut() {
        let Some(Value::Array(parts)) = turn.get_mut("parts") else {
            continue;
        };
        for part in parts.iter_mut() {
            let Some(part_obj) = part.as_object_mut() else {
                continue;
            };
            if let Some(Value::Object(fc)) = part_obj.get_mut("functionCall") {
                fc.shift_remove("id");
            }
            if let Some(Value::Object(fr)) = part_obj.get_mut("functionResponse") {
                fr.shift_remove("id");
            }
        }
    }

    body
}

/// Convert OpenAI request to Vertex AI (Gemini) format.
pub fn openai_to_vertex_request(
    model: &str,
    body: Value,
    stream: bool,
    ctx: &mut RequestCtx<'_>,
) -> Result<Value, TranslateError> {
    let gemini = openai_to_gemini_request(model, body, stream, ctx)?;
    Ok(post_process_for_vertex(gemini))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn strips_call_and_response_ids_without_fabricating_signatures() {
        let mut ctx = RequestCtx::new(Some("vertex"));
        let out = openai_to_vertex_request(
            "gemini-2.5-pro",
            json!({
                "messages": [
                    { "role": "user", "content": "hi" },
                    {
                        "role": "assistant",
                        "reasoning_content": "thinking...",
                        "tool_calls": [{
                            "id": "call_1",
                            "type": "function",
                            "function": { "name": "lookup", "arguments": "{\"q\":\"a\"}" }
                        }]
                    },
                    { "role": "tool", "tool_call_id": "call_1", "content": "{\"ok\":true}" },
                    { "role": "user", "content": "next" }
                ]
            }),
            true,
            &mut ctx,
        )
        .unwrap();

        let model_parts = out["contents"][1]["parts"].as_array().unwrap();
        for part in model_parts {
            assert!(part.get("thoughtSignature").is_none());
        }
        assert!(model_parts[0]["functionCall"].get("id").is_none());

        let tool_parts = out["contents"][2]["parts"].as_array().unwrap();
        assert!(tool_parts[0]["functionResponse"].get("id").is_none());
    }
}

//! Cursor → OpenAI streaming response translator
//! (reference: `open-sse/translator/response/cursor-to-openai.js`).

use crate::translator::StreamState;
use serde_json::Value;

/// Cursor executor yields OpenAI-compatible chunks; pass through cleanly.
pub fn cursor_to_openai_response(chunk: Option<Value>, _state: &mut StreamState) -> Vec<Value> {
    match chunk {
        Some(v) if !v.is_null() => vec![v],
        _ => Vec::new(),
    }
}

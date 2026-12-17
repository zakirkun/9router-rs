//! Streaming response translators (reference: `open-sse/translator/response/*`).

pub mod claude_to_openai;
pub mod commandcode_to_openai;
pub mod cursor_to_openai;
pub mod gemini_to_openai;
pub mod kiro_to_openai;
pub mod ollama_to_openai;
pub mod openai_responses;
pub mod openai_to_antigravity;
pub mod openai_to_claude;

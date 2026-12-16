//! Request handlers: chat entry, core orchestration, non-streaming translation,
//! models listing, token counting, embeddings and Gemini native adapter.

pub mod bypass;
pub mod chat;
pub mod chat_core;
pub mod count_tokens;
pub mod embeddings;
pub mod gemini_native;
pub mod media;
pub mod models;
pub mod non_stream;
pub mod sse_to_json;

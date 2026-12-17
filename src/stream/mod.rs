//! Streaming SSE parsing, transformation and stall-guarded piping
//! (reference: `open-sse/utils/{stream,streamHelpers,streamHandler,sseConstants,responsesStreamHelpers}.js`).

pub mod ollama;
pub mod pipe;
pub mod sse;
pub mod transform;

pub use ollama::transform_response_to_ollama;
pub use pipe::pipe_sse_response;
pub use sse::{format_sse, parse_sse_line, SSE_DONE};
pub use transform::{SseTransformer, StreamMode, StreamSummary, StreamTransformConfig};

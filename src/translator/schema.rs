//! Shared translator constants (reference: `open-sse/translator/schema/*`).

pub mod role {
    pub const USER: &str = "user";
    pub const ASSISTANT: &str = "assistant";
    pub const TOOL: &str = "tool";
    pub const SYSTEM: &str = "system";
    pub const DEVELOPER: &str = "developer";
}

pub mod gemini_role {
    pub const USER: &str = "user";
    pub const MODEL: &str = "model";
}

pub mod openai_block {
    pub const TEXT: &str = "text";
    pub const IMAGE_URL: &str = "image_url";
    pub const IMAGE: &str = "image";
    pub const INPUT_AUDIO: &str = "input_audio";
    pub const AUDIO_URL: &str = "audio_url";
    pub const FILE: &str = "file";
    pub const FUNCTION: &str = "function";
}

pub mod claude_block {
    pub const TEXT: &str = "text";
    pub const IMAGE: &str = "image";
    pub const DOCUMENT: &str = "document";
    pub const TOOL_USE: &str = "tool_use";
    pub const TOOL_RESULT: &str = "tool_result";
    pub const TOOL_REFERENCE: &str = "tool_reference";
    pub const CONTAINER_UPLOAD: &str = "container_upload";
    pub const THINKING: &str = "thinking";
    pub const REDACTED_THINKING: &str = "redacted_thinking";
    pub const SERVER_TOOL_USE: &str = "server_tool_use";
    pub const WEB_SEARCH_TOOL_RESULT: &str = "web_search_tool_result";
}

pub mod responses_item {
    pub const MESSAGE: &str = "message";
    pub const FUNCTION_CALL: &str = "function_call";
    pub const FUNCTION_CALL_OUTPUT: &str = "function_call_output";
    pub const CUSTOM_TOOL_CALL: &str = "custom_tool_call";
    pub const CUSTOM_TOOL_CALL_OUTPUT: &str = "custom_tool_call_output";
    pub const ADDITIONAL_TOOLS: &str = "additional_tools";
    pub const REASONING: &str = "reasoning";
    pub const OUTPUT_TEXT: &str = "output_text";
    pub const INPUT_TEXT: &str = "input_text";
    pub const INPUT_IMAGE: &str = "input_image";
    pub const SUMMARY_TEXT: &str = "summary_text";
}

/// Valid OpenAI content block types (used by `filterToOpenAIFormat`).
pub const VALID_OPENAI_CONTENT_TYPES: &[&str] = &[
    "text",
    "image_url",
    "image",
    "input_audio",
    "audio_url",
    "file",
];
/// Valid OpenAI message-level types.
pub const VALID_OPENAI_MESSAGE_TYPES: &[&str] =
    &["text", "image_url", "image", "tool_calls", "tool_result"];

pub mod openai_finish {
    pub const STOP: &str = "stop";
    pub const LENGTH: &str = "length";
    pub const TOOL_CALLS: &str = "tool_calls";
    pub const CONTENT_FILTER: &str = "content_filter";
}

pub mod claude_stop {
    pub const END_TURN: &str = "end_turn";
    pub const MAX_TOKENS: &str = "max_tokens";
    pub const TOOL_USE: &str = "tool_use";
    pub const STOP_SEQUENCE: &str = "stop_sequence";
    pub const REFUSAL: &str = "refusal";
}

pub mod responses_status {
    pub const COMPLETED: &str = "completed";
    pub const INCOMPLETE: &str = "incomplete";
    pub const FAILED: &str = "failed";
}

pub mod responses_incomplete_reason {
    pub const MAX_OUTPUT_TOKENS: &str = "max_output_tokens";
    pub const CONTENT_FILTER: &str = "content_filter";
}

pub mod gemini_finish {
    pub const STOP: &str = "STOP";
    pub const MAX_TOKENS: &str = "MAX_TOKENS";
    pub const SAFETY: &str = "SAFETY";
    pub const RECITATION: &str = "RECITATION";
    pub const BLOCKLIST: &str = "BLOCKLIST";
    pub const PROHIBITED_CONTENT: &str = "PROHIBITED_CONTENT";
    pub const MALFORMED_FUNCTION_CALL: &str = "MALFORMED_FUNCTION_CALL";
    pub const UNEXPECTED_TOOL_CALL: &str = "UNEXPECTED_TOOL_CALL";
    pub const OTHER: &str = "OTHER";
}

/// Fallback model id when an upstream chunk omits one.
pub const MODEL_FALLBACK: &str = "unknown";
/// Default image mime when a base64 blob carries none.
pub const DEFAULT_IMAGE_MIME: &str = "image/png";

/// Default token limits (`open-sse/config/runtimeConfig.js`).
pub const DEFAULT_MAX_TOKENS: i64 = 64000;
pub const DEFAULT_MIN_TOKENS: i64 = 32000;

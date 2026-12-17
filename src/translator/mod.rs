//! Request/response format translation
//! (reference: `open-sse/translator/index.js` and its registered translators).
//!
//! Translation pivots through OpenAI as the intermediate format. A translator
//! registered on the exact `source:target` pair runs as a direct route.

pub mod concerns;
pub mod formats;
pub mod pipeline;
pub mod request;
pub mod response;
pub mod schema;
pub mod state;

use crate::formats::Format;
use crate::types::Credentials;
use indexmap::IndexMap;
use serde_json::Value;

pub use state::StreamState;

/// Errors raised while translating a request.
#[derive(Debug, thiserror::Error)]
pub enum TranslateError {
    /// Reference `AntigravityInlineDataError` → HTTP 400.
    #[error("{0}")]
    InlineData(String),
    /// Any other request the translator cannot express in the target format → HTTP 400.
    #[error("{0}")]
    Invalid(String),
}

/// Per-request translation context (the JS `credentials`, `provider`, ... arguments).
pub struct RequestCtx<'a> {
    pub provider: Option<&'a str>,
    pub credentials: Option<&'a mut Credentials>,
    pub connection_id: Option<&'a str>,
    pub client_tool: Option<&'a str>,
    /// `translationOptions.preserveCacheControl`.
    pub preserve_cache_control: bool,
    /// Output: tool-name cloaking map (JS `body._toolNameMap`), restored on responses.
    pub tool_name_map: Option<IndexMap<String, String>>,
    /// Output: custom (freeform) tool names (JS `body._customToolNames`).
    pub custom_tool_names: Vec<String>,
}

impl<'a> RequestCtx<'a> {
    pub fn new(provider: Option<&'a str>) -> Self {
        Self {
            provider,
            credentials: None,
            connection_id: None,
            client_tool: None,
            preserve_cache_control: false,
            tool_name_map: None,
            custom_tool_names: Vec::new(),
        }
    }

    /// `credentials?.accessToken || credentials?.apiKey`.
    pub fn token(&self) -> Option<&str> {
        self.credentials.as_deref().and_then(Credentials::token)
    }
}

/// A request translator: `(model, body, stream, ctx) -> body`.
pub type RequestFn = fn(&str, Value, bool, &mut RequestCtx<'_>) -> Result<Value, TranslateError>;

/// A streaming response translator: `(chunk | None at flush, state) -> chunks`.
pub type ResponseFn = fn(Option<Value>, &mut StreamState) -> Vec<Value>;

/// Registered request translators (`register(from, to, reqFn, null)` calls).
pub fn request_translator(from: Format, to: Format) -> Option<RequestFn> {
    use Format::*;
    let f: RequestFn = match (from, to) {
        (Claude, OpenAi) => request::claude_to_openai::claude_to_openai_request,
        (OpenAi, Claude) => request::openai_to_claude::openai_to_claude_request,
        (Gemini, OpenAi) | (GeminiCli, OpenAi) => {
            request::gemini_to_openai::gemini_to_openai_request
        }
        (OpenAi, Gemini) => request::openai_to_gemini::openai_to_gemini_request,
        (OpenAi, GeminiCli) => request::openai_to_gemini::openai_to_gemini_cli_request,
        (OpenAi, Antigravity) => request::openai_to_gemini::openai_to_antigravity_request,
        (OpenAi, Vertex) => request::openai_to_vertex::openai_to_vertex_request,
        (Antigravity, OpenAi) => request::antigravity_to_openai::antigravity_to_openai_request,
        (OpenAiResponses, OpenAi) => request::openai_responses::openai_responses_to_openai_request,
        (OpenAi, OpenAiResponses) => request::openai_responses::openai_to_openai_responses_request,
        (OpenAi, Ollama) => request::openai_to_ollama::openai_to_ollama_request,
        (OpenAi, Kiro) => request::openai_to_kiro::openai_to_kiro_request,
        (Claude, Kiro) => request::openai_to_kiro::claude_to_kiro_request,
        (OpenAi, Cursor) => request::openai_to_cursor::openai_to_cursor_request,
        (OpenAi, CommandCode) => request::openai_to_commandcode::openai_to_commandcode_request,
        _ => return None,
    };
    Some(f)
}

/// Registered streaming response translators.
pub fn response_translator(from: Format, to: Format) -> Option<ResponseFn> {
    use Format::*;
    let f: ResponseFn = match (from, to) {
        (Claude, OpenAi) => response::claude_to_openai::claude_to_openai_response,
        (OpenAi, Claude) => response::openai_to_claude::openai_to_claude_response,
        (Gemini, OpenAi) | (GeminiCli, OpenAi) | (Antigravity, OpenAi) | (Vertex, OpenAi) => {
            response::gemini_to_openai::gemini_to_openai_response
        }
        (OpenAi, Antigravity) => response::openai_to_antigravity::openai_to_antigravity_response,
        (OpenAi, OpenAiResponses) => {
            response::openai_responses::openai_to_openai_responses_response
        }
        (OpenAiResponses, OpenAi) => {
            response::openai_responses::openai_responses_to_openai_response
        }
        (Ollama, OpenAi) => response::ollama_to_openai::ollama_to_openai_response,
        (Kiro, OpenAi) => response::kiro_to_openai::kiro_to_openai_response,
        (Kiro, Claude) => response::kiro_to_openai::kiro_to_claude_response,
        (Cursor, OpenAi) => response::cursor_to_openai::cursor_to_openai_response,
        (CommandCode, OpenAi) => response::commandcode_to_openai::commandcode_to_openai_response,
        _ => return None,
    };
    Some(f)
}

/// Arguments of [`translate_request`] beyond the body.
pub struct TranslateRequestArgs<'a> {
    pub source: Format,
    pub target: Format,
    pub model: &'a str,
    pub stream: bool,
    pub strip_list: &'a [String],
    pub ctx: RequestCtx<'a>,
}

/// Result of [`translate_request`].
pub struct TranslatedRequest {
    pub body: Value,
    pub tool_name_map: Option<IndexMap<String, String>>,
    pub custom_tool_names: Vec<String>,
}

/// `translateRequest(source, target, model, body, stream, credentials, provider, ...)`.
pub fn translate_request(
    body: Value,
    args: TranslateRequestArgs<'_>,
) -> Result<TranslatedRequest, TranslateError> {
    pipeline::translate_request(body, args)
}

/// `translateResponse(targetFormat, sourceFormat, chunk, state)`.
///
/// `chunk == None` is the end-of-stream flush call.
pub fn translate_response(
    target: Format,
    source: Format,
    chunk: Option<Value>,
    state: &mut StreamState,
) -> Vec<Value> {
    pipeline::translate_response(target, source, chunk, state)
}

//! Streaming translation state (reference: `initState()` in `open-sse/translator/index.js`).
//!
//! The JS pipeline threads ONE mutable state object through every response
//! translator hop of a stream (e.g. `claude→openai` then `openai→responses`).
//! Fields that the JS translators share through that object live directly on
//! [`StreamState`] with the same semantics; fields private to a single
//! translator live in that translator's own sub-state struct.

use crate::formats::Format;
use indexmap::{IndexMap, IndexSet};
use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::translator::response::{
    claude_to_openai, commandcode_to_openai, gemini_to_openai, kiro_to_openai, ollama_to_openai,
    openai_responses, openai_to_antigravity, openai_to_claude,
};

/// Mutable per-stream translation state.
#[derive(Debug)]
pub struct StreamState {
    // ---- base fields from initState() ----
    pub message_id: Option<String>,
    pub model: Option<String>,
    pub text_block_started: bool,
    pub thinking_block_started: bool,
    pub in_thinking_block: bool,
    pub current_block_index: Option<i64>,
    /// JS `Map` keyed by tool-call index (stringified); values are translator-specific objects.
    pub tool_calls: IndexMap<String, Value>,
    /// Tool-call ids already emitted to the client, keyed by tool-call index.
    pub stream_tool_call_ids: HashMap<String, String>,
    pub finish_reason: Option<String>,
    pub finish_reason_sent: bool,
    /// Usage in whatever shape the last translator stored (logged/merged by the stream layer).
    pub usage: Option<Value>,
    pub content_block_index: i64,

    // ---- context injected by utils/stream.js ----
    pub provider: Option<String>,
    pub tool_name_map: Option<IndexMap<String, String>>,
    pub custom_tool_names: IndexSet<String>,
    pub session_id: Option<String>,
    /// Upstream format of this stream (`targetFormat`); `None` = unknown.
    pub target_format: Option<Format>,

    // ---- per-translator private state ----
    pub claude_to_openai: claude_to_openai::State,
    pub openai_to_claude: openai_to_claude::State,
    pub gemini_to_openai: gemini_to_openai::State,
    pub openai_to_antigravity: openai_to_antigravity::State,
    pub ollama_to_openai: ollama_to_openai::State,
    pub kiro_to_openai: kiro_to_openai::State,
    pub commandcode_to_openai: commandcode_to_openai::State,
    /// Responses-API fields (present in JS only when the client format is openai-responses).
    pub responses: openai_responses::ResponsesState,

    /// Escape hatch for ad-hoc fields a JS translator sets on the shared state
    /// object and another hop reads. Prefer typed fields.
    pub extra: Map<String, Value>,
}

impl StreamState {
    /// `initState(sourceFormat)`.
    pub fn new(source_format: Format) -> Self {
        Self {
            message_id: None,
            model: None,
            text_block_started: false,
            thinking_block_started: false,
            in_thinking_block: false,
            current_block_index: None,
            tool_calls: IndexMap::new(),
            stream_tool_call_ids: HashMap::new(),
            finish_reason: None,
            finish_reason_sent: false,
            usage: None,
            content_block_index: -1,
            provider: None,
            tool_name_map: None,
            custom_tool_names: IndexSet::new(),
            session_id: None,
            target_format: None,
            claude_to_openai: Default::default(),
            openai_to_claude: Default::default(),
            gemini_to_openai: Default::default(),
            openai_to_antigravity: Default::default(),
            ollama_to_openai: Default::default(),
            kiro_to_openai: Default::default(),
            commandcode_to_openai: Default::default(),
            responses: if source_format == Format::OpenAiResponses {
                openai_responses::ResponsesState::new()
            } else {
                openai_responses::ResponsesState::default()
            },
            extra: Map::new(),
        }
    }
}
